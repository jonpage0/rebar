//! Tree-sitter syntactic fallback for `lsp impact` when no LSP server is available (Tier 2 heuristic).
//!
//! Walks workspace files respecting `.gitignore`, parses compatible source files with
//! `ast-grep-language` (`SupportLang`), finds syntactic call sites and references to a target
//! symbol while ignoring comments and string literals, extracts enclosing caller names, separates
//! production from test occurrences, and discloses all scan bounds and skipped files honestly.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use ast_grep_core::{Doc, Language, Node};
use ast_grep_language::{LanguageExt, SupportLang};
use ignore::WalkBuilder;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::lsp::is_test_path;
use crate::types::{RebarError, RebarResult};

/// Maximum individual file size (512 KiB) parsed during syntactic impact fallback.
pub const MAX_FILE_BYTES: u64 = 512 * 1024;

/// Maximum number of candidate source files scanned during syntactic impact fallback.
pub const MAX_FILES_SCANNED: usize = 2_000;

/// Directories always excluded even in repositories without a `.gitignore`.
const SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    ".git",
    "dist",
    "build",
    "__pycache__",
    ".venv",
    "venv",
    "vendor",
];

/// A single syntactic call or reference found by the Tier 2 tree-sitter fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TreeSitterImpactMatch {
    pub rel_path: String,
    pub line: u32,
    pub column: u32,
    pub is_call: bool,
    pub caller_name: Option<String>,
    pub snippet: String,
    pub is_test: bool,
}

impl TreeSitterImpactMatch {
    /// Short classification label for display and structured payloads.
    pub fn kind_label(&self) -> &'static str {
        if self.is_call {
            "call"
        } else {
            "ref"
        }
    }
}

/// Complete report from a Tier 2 tree-sitter syntactic impact scan, including explicit disclosure
/// counters for skipped files and enforced scan caps.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TreeSitterImpactReport {
    pub matches: Vec<TreeSitterImpactMatch>,
    pub files_scanned: usize,
    pub files_skipped_oversized: usize,
    pub files_skipped_unparsed: usize,
    pub hit_file_cap: bool,
    pub hit_match_cap: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LangCompatFamily {
    Rust,
    JsTs,
    Python,
    Go,
    CCpp,
    Java,
    CSharp,
    Ruby,
    Kotlin,
    Swift,
    Php,
    Exact(SupportLang),
}

fn infer_support_lang(path: &Path) -> Option<SupportLang> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let explicit = match ext.as_str() {
        "rs" => Some(SupportLang::Rust),
        "ts" | "mts" | "cts" => Some(SupportLang::TypeScript),
        "tsx" => Some(SupportLang::Tsx),
        "js" | "jsx" | "mjs" | "cjs" => Some(SupportLang::JavaScript),
        "py" | "pyi" => Some(SupportLang::Python),
        "go" => Some(SupportLang::Go),
        "c" => Some(SupportLang::C),
        "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Some(SupportLang::Cpp),
        "java" => Some(SupportLang::Java),
        "cs" => Some(SupportLang::CSharp),
        "rb" => Some(SupportLang::Ruby),
        "kt" | "kts" => Some(SupportLang::Kotlin),
        "swift" => Some(SupportLang::Swift),
        "php" => Some(SupportLang::Php),
        _ => None,
    };
    explicit.or_else(|| <SupportLang as Language>::from_path(path))
}

fn compat_family(lang: SupportLang) -> LangCompatFamily {
    match lang {
        SupportLang::Rust => LangCompatFamily::Rust,
        SupportLang::TypeScript | SupportLang::Tsx | SupportLang::JavaScript => {
            LangCompatFamily::JsTs
        }
        SupportLang::Python => LangCompatFamily::Python,
        SupportLang::Go => LangCompatFamily::Go,
        SupportLang::C | SupportLang::Cpp => LangCompatFamily::CCpp,
        SupportLang::Java => LangCompatFamily::Java,
        SupportLang::CSharp => LangCompatFamily::CSharp,
        SupportLang::Ruby => LangCompatFamily::Ruby,
        SupportLang::Kotlin => LangCompatFamily::Kotlin,
        SupportLang::Swift => LangCompatFamily::Swift,
        SupportLang::Php => LangCompatFamily::Php,
        other => LangCompatFamily::Exact(other),
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_or_normalize(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path))
}

fn format_rel_path(path: &Path, norm_cwd: &Path) -> String {
    let norm_path = canonicalize_or_normalize(path);
    if let Ok(rel) = norm_path.strip_prefix(norm_cwd) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    if let Ok(rel) = path.strip_prefix(norm_cwd) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    path.to_string_lossy().replace('\\', "/")
}

struct LineIndex<'a> {
    source: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    fn new(source: &'a str) -> Self {
        let mut line_starts = vec![0usize];
        for (idx, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            source,
            line_starts,
        }
    }

    fn line_col_1based(&self, byte_offset: usize) -> (u32, u32) {
        let mut clamped = byte_offset.min(self.source.len());
        let line_idx = self
            .line_starts
            .partition_point(|&start| start <= clamped)
            .saturating_sub(1);
        let line_start = self.line_starts[line_idx];
        while clamped > line_start && !self.source.is_char_boundary(clamped) {
            clamped -= 1;
        }
        let col = self.source[line_start..clamped].chars().count();
        (
            (line_idx.saturating_add(1)) as u32,
            (col.saturating_add(1)) as u32,
        )
    }

    fn trimmed_line(&self, line_1based: u32) -> String {
        let idx = line_1based.saturating_sub(1) as usize;
        let Some(&start) = self.line_starts.get(idx) else {
            return String::new();
        };
        let end = self
            .line_starts
            .get(idx + 1)
            .copied()
            .unwrap_or(self.source.len());
        self.source[start..end]
            .trim_end_matches('\n')
            .trim_end_matches('\r')
            .trim()
            .to_string()
    }
}

fn is_identifier_leaf_kind(kind: &str) -> bool {
    matches!(
        kind,
        "identifier"
            | "field_identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
            | "shorthand_field_identifier"
            | "type_identifier"
            | "namespace_identifier"
            | "simple_identifier"
            | "constant"
            | "name"
            | "method_name"
    )
}

fn is_comment_or_string_kind(kind: &str) -> bool {
    matches!(
        kind,
        "comment"
            | "line_comment"
            | "block_comment"
            | "doc_comment"
            | "string"
            | "string_literal"
            | "raw_string_literal"
            | "string_content"
            | "string_fragment"
            | "interpreted_string_literal"
            | "char_literal"
            | "character_literal"
    )
}

fn first_named_child<'a, D: Doc>(node: &Node<'a, D>) -> Option<Node<'a, D>> {
    node.children().find(Node::is_named)
}

fn last_named_child<'a, D: Doc>(node: &Node<'a, D>) -> Option<Node<'a, D>> {
    node.children().filter(Node::is_named).last()
}

/// Classify whether an identifier occurrence is the callee of a syntactic call/invocation expression.
fn is_call_site<D: Doc>(ident_node: &Node<'_, D>) -> bool {
    let mut cur = ident_node.clone();

    for _ in 0..8 {
        let Some(parent) = cur.parent() else {
            return false;
        };
        let pkind = parent.kind();
        let cur_range = cur.range();

        match pkind.as_ref() {
            // Direct call nodes with a single callee field (`function`, `method`, `name`, `constructor`, `macro`).
            "call_expression" | "invocation_expression" | "function_call_expression" => {
                if let Some(callee) = parent.field("function") {
                    return callee.range() == cur_range;
                }
                return first_named_child(&parent).is_some_and(|n| n.range() == cur_range);
            }
            "call" => {
                if let Some(callee) = parent.field("function").or_else(|| parent.field("method")) {
                    return callee.range() == cur_range;
                }
                return first_named_child(&parent).is_some_and(|n| n.range() == cur_range);
            }
            "method_invocation" | "member_call_expression" | "scoped_call_expression" => {
                if let Some(name) = parent.field("name") {
                    return name.range() == cur_range;
                }
                return false;
            }
            "new_expression" | "object_creation_expression" => {
                if let Some(ctor) = parent
                    .field("constructor")
                    .or_else(|| parent.field("type"))
                    .or_else(|| parent.field("name"))
                {
                    return ctor.range() == cur_range;
                }
                return first_named_child(&parent).is_some_and(|n| n.range() == cur_range);
            }
            "macro_invocation" => {
                if let Some(mac) = parent.field("macro") {
                    return mac.range() == cur_range;
                }
                return first_named_child(&parent).is_some_and(|n| n.range() == cur_range);
            }

            // Member/path access wrappers: `cur` must be the selected member (never the receiver).
            "field_expression" | "selector_expression" => {
                let is_selected = parent
                    .field("field")
                    .or_else(|| last_named_child(&parent))
                    .is_some_and(|n| n.range() == cur_range);
                if is_selected {
                    cur = parent;
                    continue;
                }
                return false;
            }
            "member_expression" => {
                let is_selected = parent
                    .field("property")
                    .or_else(|| last_named_child(&parent))
                    .is_some_and(|n| n.range() == cur_range);
                if is_selected {
                    cur = parent;
                    continue;
                }
                return false;
            }
            "attribute" => {
                let is_selected = parent
                    .field("attribute")
                    .or_else(|| last_named_child(&parent))
                    .is_some_and(|n| n.range() == cur_range);
                if is_selected {
                    cur = parent;
                    continue;
                }
                return false;
            }
            "scoped_identifier" | "qualified_identifier" | "member_access_expression" => {
                let is_selected = parent
                    .field("name")
                    .or_else(|| last_named_child(&parent))
                    .is_some_and(|n| n.range() == cur_range);
                if is_selected {
                    cur = parent;
                    continue;
                }
                return false;
            }
            "navigation_suffix" => {
                cur = parent;
                continue;
            }
            "navigation_expression" => {
                let is_selected = parent
                    .field("suffix")
                    .or_else(|| last_named_child(&parent))
                    .is_some_and(|n| n.range() == cur_range);
                if is_selected {
                    cur = parent;
                    continue;
                }
                return false;
            }

            // Generic / turbofish / parenthesized wrappers around a callee.
            "generic_function" => {
                let is_callee = parent
                    .field("function")
                    .or_else(|| first_named_child(&parent))
                    .is_some_and(|n| n.range() == cur_range);
                if is_callee {
                    cur = parent;
                    continue;
                }
                return false;
            }
            "instantiation_expression" => {
                let is_callee = parent
                    .field("expression")
                    .or_else(|| first_named_child(&parent))
                    .is_some_and(|n| n.range() == cur_range);
                if is_callee {
                    cur = parent;
                    continue;
                }
                return false;
            }
            "generic_name" => {
                if first_named_child(&parent).is_some_and(|n| n.range() == cur_range) {
                    cur = parent;
                    continue;
                }
                return false;
            }
            "parenthesized_expression" => {
                cur = parent;
                continue;
            }

            // Calls inside Rust macro invocations (e.g. `assert_eq!(foo(4), 8)`):
            // tree-sitter parses macro arguments as a flat `token_tree`, where a call
            // identifier is immediately followed by a `token_tree` starting with `(`.
            "token_tree" => {
                if let Some(next_sib) = cur.next() {
                    if next_sib.kind().as_ref() == "token_tree"
                        && next_sib.text().trim_start().starts_with('(')
                    {
                        return true;
                    }
                }
                return false;
            }

            _ => return false,
        }
    }

    false
}

/// Extract the name identifier from a C/C++ declarator tree (e.g. `int *foo(int x)` -> `"foo"`).
fn extract_c_declarator_name<D: Doc>(node: &Node<'_, D>) -> Option<String> {
    let mut cur = node.clone();
    for _ in 0..8 {
        let kind = cur.kind();
        if matches!(
            kind.as_ref(),
            "identifier" | "field_identifier" | "qualified_identifier" | "destructor_name"
        ) {
            let text = cur.text().trim().to_string();
            return (!text.is_empty()).then_some(text);
        }
        if let Some(inner) = cur.field("declarator") {
            cur = inner;
            continue;
        }
        if let Some(name) = cur.field("name") {
            cur = name;
            continue;
        }
        break;
    }
    None
}

fn extract_node_name<D: Doc>(node: &Node<'_, D>) -> Option<String> {
    if let Some(name_node) = node.field("name") {
        let text = name_node.text().trim().to_string();
        if !text.is_empty() {
            return Some(text);
        }
    }
    if let Some(decl_node) = node.field("declarator") {
        if let Some(name) = extract_c_declarator_name(&decl_node) {
            return Some(name);
        }
    }
    if node.kind().as_ref() == "impl_item" {
        if let Some(ty_node) = node.field("type") {
            let text = ty_node.text().trim().to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    for child in node.children() {
        if !child.is_named() {
            continue;
        }
        if is_identifier_leaf_kind(child.kind().as_ref()) {
            let text = child.text().trim().to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// Check preceding sibling attributes in Rust for `#[cfg(test)]`, `#[test]`, or `#[*::test]`.
fn has_rust_test_attribute<D: Doc>(item: &Node<'_, D>, check_cfg_test: bool) -> bool {
    let mut prev = item.prev();
    while let Some(sib) = prev {
        if !sib.is_named() {
            prev = sib.prev();
            continue;
        }
        let kind = sib.kind();
        if matches!(kind.as_ref(), "line_comment" | "block_comment" | "comment") {
            prev = sib.prev();
            continue;
        }
        if kind.as_ref() == "attribute_item" {
            let compact: String = sib.text().chars().filter(|c| !c.is_whitespace()).collect();
            if check_cfg_test
                && (compact.contains("cfg(test)")
                    || compact.contains("cfg(all(test")
                    || compact.contains("cfg(any(test"))
            {
                return true;
            }
            if !check_cfg_test
                && (compact == "#[test]"
                    || compact.starts_with("#[test(")
                    || compact.contains("::test]")
                    || compact.contains("::test(")
                    || compact.starts_with("#[rstest"))
            {
                return true;
            }
            prev = sib.prev();
            continue;
        }
        break;
    }
    false
}

/// Walk AST ancestors to determine enclosing caller name and Rust inline test context (`#[cfg(test)]` / `mod tests`).
fn inspect_ancestors<D: Doc>(ident_node: &Node<'_, D>, is_rust: bool) -> (Option<String>, bool) {
    let mut enclosing_fn: Option<String> = None;
    let mut enclosing_container: Option<String> = None;
    let mut in_test_context = false;

    let mut cursor = ident_node.parent();
    while let Some(anc) = cursor {
        let kind = anc.kind();
        match kind.as_ref() {
            "function_item"
            | "function_signature_item"
            | "function_declaration"
            | "function_definition"
            | "method_definition"
            | "method_declaration"
            | "constructor_declaration"
            | "method"
            | "singleton_method"
            | "generator_function_declaration" => {
                if enclosing_fn.is_none() {
                    enclosing_fn = extract_node_name(&anc);
                }
                if is_rust
                    && kind.as_ref() == "function_item"
                    && has_rust_test_attribute(&anc, false)
                {
                    in_test_context = true;
                }
            }
            "arrow_function" | "function_expression" | "function" => {
                if enclosing_fn.is_none() {
                    if let Some(parent) = anc.parent() {
                        if matches!(
                            parent.kind().as_ref(),
                            "variable_declarator"
                                | "pair"
                                | "public_field_definition"
                                | "property_definition"
                        ) {
                            enclosing_fn = parent
                                .field("name")
                                .or_else(|| parent.field("key"))
                                .map(|n| n.text().trim().to_string())
                                .filter(|s| !s.is_empty());
                        }
                    }
                }
            }
            "mod_item" => {
                let mod_name = extract_node_name(&anc);
                if is_rust
                    && (matches!(mod_name.as_deref(), Some("tests" | "test"))
                        || has_rust_test_attribute(&anc, true))
                {
                    in_test_context = true;
                }
                if enclosing_container.is_none() {
                    enclosing_container = mod_name;
                }
            }
            "class_declaration"
            | "class_definition"
            | "class_specifier"
            | "class"
            | "struct_item"
            | "struct_specifier"
            | "struct_declaration"
            | "enum_item"
            | "trait_item"
            | "interface_declaration"
            | "impl_item"
            | "module"
            | "object_declaration" => {
                if enclosing_container.is_none() {
                    enclosing_container = extract_node_name(&anc);
                }
            }
            _ => {}
        }
        cursor = anc.parent();
    }

    (enclosing_fn.or(enclosing_container), in_test_context)
}

fn execute_treesitter_impact(
    cwd: &Path,
    target_file: &Path,
    target_line: u32,
    symbol: &str,
    max_matches: usize,
    cancel: &CancellationToken,
) -> RebarResult<TreeSitterImpactReport> {
    if cancel.is_cancelled() {
        return Err(RebarError::Cancelled(
            "tree-sitter impact fallback cancelled.".to_string(),
        ));
    }
    let symbol = symbol.trim();
    if symbol.is_empty() {
        return Err(RebarError::InvalidInput(
            "symbol must be non-empty for syntactic impact fallback.".to_string(),
        ));
    }

    let target_lang = infer_support_lang(target_file).ok_or_else(|| {
        RebarError::Unavailable(format!(
            "No tree-sitter parser available for '{}'.",
            target_file.display()
        ))
    })?;
    let target_family = compat_family(target_lang);
    let norm_cwd = canonicalize_or_normalize(cwd);
    let target_rel = format_rel_path(target_file, &norm_cwd);

    if max_matches == 0 {
        return Ok(TreeSitterImpactReport::default());
    }

    // Collect up to a bounded multiple before sorting so production callers are never crowded out
    // by alphabetically earlier test files before the final `(is_test, rel_path, line, col)` sort.
    let internal_match_cap = max_matches.saturating_mul(4).clamp(max_matches, 4_000);

    let mut builder = WalkBuilder::new(&norm_cwd);
    builder
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true)
        .require_git(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                if let Some(name) = entry.file_name().to_str() {
                    if SKIP_DIRS.contains(&name) {
                        return false;
                    }
                }
            }
            true
        });

    let mut report = TreeSitterImpactReport::default();
    let mut raw_matches: Vec<TreeSitterImpactMatch> = Vec::new();
    let mut seen_files: HashSet<PathBuf> = HashSet::new();

    for entry_res in builder.build() {
        if cancel.is_cancelled() {
            return Err(RebarError::Cancelled(
                "tree-sitter impact fallback cancelled.".to_string(),
            ));
        }

        let Ok(entry) = entry_res else {
            continue;
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }

        let abs_path = entry.into_path();
        let Some(file_lang) = infer_support_lang(&abs_path) else {
            continue;
        };
        if compat_family(file_lang) != target_family {
            continue;
        }

        let dedup_key = canonicalize_or_normalize(&abs_path);
        if !seen_files.insert(dedup_key) {
            continue;
        }

        let Ok(meta) = fs::metadata(&abs_path) else {
            report.files_skipped_unparsed += 1;
            continue;
        };
        if meta.len() > MAX_FILE_BYTES {
            report.files_skipped_oversized += 1;
            continue;
        }

        if report.files_scanned >= MAX_FILES_SCANNED {
            report.hit_file_cap = true;
            break;
        }

        let source = match fs::read_to_string(&abs_path) {
            Ok(text) => text,
            Err(_) => {
                report.files_skipped_unparsed += 1;
                continue;
            }
        };

        report.files_scanned += 1;

        // Fast substring pre-filter before running tree-sitter parse.
        if !source.contains(symbol) {
            continue;
        }

        let rel_path = format_rel_path(&abs_path, &norm_cwd);
        let file_is_test = is_test_path(&rel_path);
        let is_rust = file_lang == SupportLang::Rust;
        let ast = file_lang.ast_grep(&source);
        let root = ast.root();
        let line_index = LineIndex::new(&source);

        for node in root.dfs() {
            if !node.is_named() {
                continue;
            }
            let kind = node.kind();
            if is_comment_or_string_kind(kind.as_ref()) || !is_identifier_leaf_kind(kind.as_ref()) {
                continue;
            }
            if node.children().next().is_some() {
                continue;
            }
            if node.text().as_ref() != symbol {
                continue;
            }
            if let Some(parent) = node.parent() {
                if is_comment_or_string_kind(parent.kind().as_ref()) {
                    continue;
                }
            }

            let (line, column) = line_index.line_col_1based(node.range().start);
            if rel_path == target_rel && line == target_line {
                continue;
            }

            let is_call = is_call_site(&node);
            let (caller_name, in_test_block) = inspect_ancestors(&node, is_rust);
            let snippet = line_index.trimmed_line(line);

            raw_matches.push(TreeSitterImpactMatch {
                rel_path: rel_path.clone(),
                line,
                column,
                is_call,
                caller_name,
                snippet,
                is_test: file_is_test || in_test_block,
            });

            if raw_matches.len() >= internal_match_cap {
                report.hit_match_cap = true;
                break;
            }
        }

        if report.hit_match_cap {
            break;
        }
    }

    // Sort deterministically: production files before test files, then path, line, column.
    // Prefer `is_call == true` first if identical coordinates ever appear before deduplication.
    raw_matches.sort_by(|a, b| {
        a.is_test
            .cmp(&b.is_test)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.column.cmp(&b.column))
            .then_with(|| b.is_call.cmp(&a.is_call))
    });

    let mut deduped: Vec<TreeSitterImpactMatch> = Vec::with_capacity(raw_matches.len());
    for item in raw_matches {
        if let Some(prev) = deduped.last() {
            if prev.rel_path == item.rel_path
                && prev.line == item.line
                && prev.column == item.column
            {
                continue;
            }
        }
        deduped.push(item);
    }

    if deduped.len() > max_matches {
        deduped.truncate(max_matches);
        report.hit_match_cap = true;
    }

    report.matches = deduped;
    Ok(report)
}

/// Run a bounded Tier 2 tree-sitter syntactic impact scan across compatible files in `cwd`.
///
/// # Errors
/// Returns [`RebarError::Cancelled`] if cancelled, [`RebarError::InvalidInput`] if `symbol` is
/// empty, or [`RebarError::Unavailable`] if `target_file` has no supported tree-sitter grammar.
pub async fn run_treesitter_impact(
    cwd: &Path,
    target_file: &Path,
    target_line: u32,
    symbol: &str,
    max_matches: usize,
    cancel: &CancellationToken,
) -> RebarResult<TreeSitterImpactReport> {
    if cancel.is_cancelled() {
        return Err(RebarError::Cancelled(
            "tree-sitter impact fallback cancelled.".to_string(),
        ));
    }

    let cwd = cwd.to_path_buf();
    let target_file = target_file.to_path_buf();
    let symbol = symbol.to_string();
    let cancel = cancel.clone();

    tokio::task::spawn_blocking(move || {
        execute_treesitter_impact(
            &cwd,
            &target_file,
            target_line,
            &symbol,
            max_matches,
            &cancel,
        )
    })
    .await
    .map_err(|err| RebarError::Internal(format!("tree-sitter impact worker failed: {err}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rust_fallback_finds_calls_and_refs_skips_comments_strings_def_and_separates_tests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();

        let target_file = root.join("src/math.rs");
        fs::write(
            &target_file,
            [
                "pub fn compute_total(x: i32) -> i32 {",
                "    // compute_total(999) in comment must be ignored",
                "    let label = \"compute_total(888) in string must be ignored\";",
                "    let _ = label;",
                "    x * 2",
                "}",
                "",
                "#[cfg(test)]",
                "mod tests {",
                "    #[test]",
                "    fn checks_inline_test() {",
                "        assert_eq!(super::compute_total(4), 8);",
                "    }",
                "}",
                "",
            ]
            .join("\n"),
        )
        .unwrap();

        fs::write(
            root.join("src/service.rs"),
            [
                "use crate::math::compute_total;",
                "",
                "pub fn run_job(n: i32) -> i32 {",
                "    let fp = compute_total;",
                "    let _ = fp;",
                "    compute_total(n)",
                "}",
                "",
            ]
            .join("\n"),
        )
        .unwrap();

        fs::write(
            root.join("tests/integration.rs"),
            [
                "fn verify_total() {",
                "    let _ = compute_total(10);",
                "}",
                "",
            ]
            .join("\n"),
        )
        .unwrap();

        // Files under `target/` must be ignored even without `.gitignore`.
        fs::write(
            root.join("target/generated.rs"),
            "fn g() { compute_total(1); }\n",
        )
        .unwrap();

        // Oversized file (> 512 KiB) must be skipped and disclosed.
        let mut oversized = String::from("fn huge() { compute_total(1); }\n");
        oversized.push_str(&"// padding\n".repeat(60_000));
        assert!(oversized.len() as u64 > MAX_FILE_BYTES);
        fs::write(root.join("src/oversized.rs"), oversized).unwrap();

        let report = run_treesitter_impact(
            root,
            &target_file,
            1,
            "compute_total",
            50,
            &CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(report.files_scanned, 3);
        assert_eq!(report.files_skipped_oversized, 1);
        assert!(!report.hit_file_cap);
        assert!(!report.hit_match_cap);

        // Definition line (src/math.rs:1), comments, strings, and target/ must all be excluded.
        assert!(
            !report
                .matches
                .iter()
                .any(|m| m.rel_path == "src/math.rs" && m.line <= 5),
            "unexpected match on def/comment/string: {:?}",
            report.matches
        );
        assert!(
            !report
                .matches
                .iter()
                .any(|m| m.rel_path.starts_with("target/")),
            "target/ should be skipped"
        );

        // Production matches sort BEFORE test matches.
        let prod_count = report.matches.iter().filter(|m| !m.is_test).count();
        let test_count = report.matches.iter().filter(|m| m.is_test).count();
        assert_eq!(prod_count, 3, "matches: {:?}", report.matches);
        assert_eq!(test_count, 2, "matches: {:?}", report.matches);
        assert!(report.matches[..prod_count].iter().all(|m| !m.is_test));
        assert!(report.matches[prod_count..].iter().all(|m| m.is_test));

        // Verify call vs ref classification and enclosing caller name.
        let service_call = report
            .matches
            .iter()
            .find(|m| m.rel_path == "src/service.rs" && m.line == 6)
            .expect("call in run_job");
        assert!(service_call.is_call);
        assert_eq!(service_call.caller_name.as_deref(), Some("run_job"));

        let service_ref = report
            .matches
            .iter()
            .find(|m| m.rel_path == "src/service.rs" && m.line == 4)
            .expect("ref in run_job");
        assert!(!service_ref.is_call);
        assert_eq!(service_ref.caller_name.as_deref(), Some("run_job"));

        // Inline `#[cfg(test)] mod tests` match in src/math.rs is classified as test!
        let inline_test = report
            .matches
            .iter()
            .find(|m| m.rel_path == "src/math.rs" && m.line == 12)
            .expect("inline cfg(test) call");
        assert!(inline_test.is_test);
        assert!(inline_test.is_call);
        assert_eq!(
            inline_test.caller_name.as_deref(),
            Some("checks_inline_test")
        );
    }

    #[tokio::test]
    async fn typescript_fallback_matches_cross_extension_and_handles_member_calls() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();

        let target_file = root.join("src/api.ts");
        fs::write(
            &target_file,
            "export function fetchUser(id: string) { return id; }\n",
        )
        .unwrap();

        fs::write(
            root.join("src/Widget.tsx"),
            [
                "import { fetchUser } from './api';",
                "// fetchUser('ignored')",
                "export const loadProfile = () => {",
                "  const s = 'fetchUser(ignored)';",
                "  const refOnly = fetchUser.name;",
                "  return fetchUser('42') + s + refOnly;",
                "};",
                "",
            ]
            .join("\n"),
        )
        .unwrap();

        fs::write(
            root.join("src/api.test.ts"),
            [
                "import { fetchUser } from './api';",
                "function testFetch() {",
                "  return client.fetchUser('1');",
                "}",
                "",
            ]
            .join("\n"),
        )
        .unwrap();

        fs::write(
            root.join("node_modules/pkg/index.js"),
            "fetchUser('ignored');\n",
        )
        .unwrap();

        let report = run_treesitter_impact(
            root,
            &target_file,
            1,
            "fetchUser",
            50,
            &CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(report.files_scanned, 3);

        // `fetchUser.name` must be classified as ref (receiver), NOT call.
        let receiver_ref = report
            .matches
            .iter()
            .find(|m| m.rel_path == "src/Widget.tsx" && m.line == 5)
            .expect("receiver ref");
        assert!(!receiver_ref.is_call);
        assert_eq!(receiver_ref.caller_name.as_deref(), Some("loadProfile"));

        // `fetchUser('42')` is a call inside arrow function `loadProfile`.
        let direct_call = report
            .matches
            .iter()
            .find(|m| m.rel_path == "src/Widget.tsx" && m.line == 6)
            .expect("direct call");
        assert!(direct_call.is_call);
        assert_eq!(direct_call.caller_name.as_deref(), Some("loadProfile"));

        // `client.fetchUser('1')` is a member call inside test file `src/api.test.ts`.
        let member_call = report
            .matches
            .iter()
            .find(|m| m.rel_path == "src/api.test.ts" && m.line == 3)
            .expect("member call in test");
        assert!(member_call.is_call);
        assert!(member_call.is_test);
        assert_eq!(member_call.caller_name.as_deref(), Some("testFetch"));
    }
}
