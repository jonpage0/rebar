//! AST syntax search (`ast_grep`) and previewable syntax rewrite (`ast_edit`).
//!
//! Uses `ast-grep-core` and `ast-grep-language` for syntax-aware matching and
//! metavariable-preserving rewrites, `ignore` for gitignore-aware directory
//! traversal, and `globset` for file glob filtering.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use ast_grep_core::matcher::PatternNode;
use ast_grep_core::{Language, MatchStrictness, Pattern};
use ast_grep_language::{LanguageExt, SupportLang};
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use serde::{Deserialize, Deserializer, Serialize};
use tokio_util::sync::CancellationToken;

use crate::journal::{sha256_hex, FileMutation};
use crate::results::{DEFAULT_PREVIEW_BYTES, DEFAULT_PREVIEW_ITEMS};
use crate::types::{RebarError, RebarResult, ToolResult};

/// Bytes reserved for trailing truncation/handle footers when capping inline AST previews.
const AST_PREVIEW_FOOTER_RESERVE: usize = 260;

/// Maximum number of candidate files scanned in a single `ast_edit` pass.
const MAX_FILES: usize = 1000;
/// Maximum number of replacements allowed in a single `ast_edit` pass.
const MAX_REPLACEMENTS: usize = 1000;
/// High internal safety cap on collected `ast_grep` matches to avoid OOM on huge repos.
const MAX_GREP_COLLECT: usize = 50_000;

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

/// Arguments for the `ast_grep` tool (excluding `workspace`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AstGrepArgs {
    /// AST pattern to match (e.g. `console.log($X)`).
    pub pat: String,
    /// Optional language name/alias (e.g. `typescript`, `python`, `rust`).
    /// When omitted, infer language from each candidate file's extension.
    #[serde(default)]
    pub lang: Option<String>,
    /// Target file or directory, relative to workspace or absolute (defaults to workspace root).
    #[serde(default)]
    pub path: Option<String>,
    /// Optional glob filter under a directory target (e.g. `**/*.ts`).
    #[serde(default)]
    pub glob: Option<String>,
    /// Optional maximum number of matches to return.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Optional number of surrounding context lines.
    #[serde(default)]
    pub context: Option<usize>,
    /// Save the named captures with each result for later programmatic use.
    #[serde(default)]
    pub captures: bool,
}

/// Arguments for the `ast_edit` tool (excluding `workspace`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AstEditArgs {
    /// Target file or directory, relative to this workspace or absolute.
    pub path: String,
    /// Optional file filter under a directory target (e.g. `**/*.ts`).
    #[serde(default)]
    pub glob: Option<String>,
    /// Optional language name/alias; inferred from file extension when omitted.
    #[serde(default)]
    pub lang: Option<String>,
    /// AST pattern to match (`$X` captures one node; `$$$ARGS` captures a sequence).
    pub pat: String,
    /// Replacement template (may be empty string to delete matched nodes).
    pub out: String,
    /// Omit or pass `false` to preview without writing; pass `true` to apply writes.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub apply: bool,
    /// When `true` alongside `apply: true`, run post-edit LSP diagnostics on touched files.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub diagnostics: bool,
}

/// Detailed outcome returned by [`run_ast_grep_detailed`], carrying both the inline
/// preview [`ToolResult`] and the full structured match dataset for the result store.
#[derive(Debug, Clone)]
pub struct AstGrepOutcome {
    pub tool_result: ToolResult,
    pub summary: String,
    pub total: usize,
    pub shown: usize,
    pub truncated: bool,
    pub full_text: String,
    pub items: serde_json::Value,
}

/// Detailed outcome returned by [`run_ast_edit_detailed`], carrying committed file
/// mutations for the undo journal, touched file paths, and optional preview payload.
#[derive(Debug, Clone)]
pub struct AstEditOutcome {
    pub tool_result: ToolResult,
    pub mutations: Vec<FileMutation>,
    pub touched_files: Vec<PathBuf>,
    pub stored: Option<(String, usize, usize, bool, String, serde_json::Value)>,
}

/// Search files under `cwd` by AST syntax pattern, returning both the inline preview
/// and full structured match metadata for workspace result storage.
pub async fn run_ast_grep_detailed(
    cwd: &Path,
    args: AstGrepArgs,
    cancel: CancellationToken,
) -> RebarResult<AstGrepOutcome> {
    run_ast_grep_detailed_with_budget(cwd, args, DEFAULT_PREVIEW_BYTES, cancel).await
}

/// Search files under `cwd` by AST syntax pattern, capping the inline preview by `preview_bytes`.
pub async fn run_ast_grep_detailed_with_budget(
    cwd: &Path,
    args: AstGrepArgs,
    preview_bytes: usize,
    cancel: CancellationToken,
) -> RebarResult<AstGrepOutcome> {
    if cancel.is_cancelled() {
        return Err(RebarError::Cancelled("ast_grep cancelled.".to_string()));
    }
    if args.pat.trim().is_empty() {
        return Err(RebarError::InvalidInput(
            "pat must be non-empty.".to_string(),
        ));
    }
    if args.limit == Some(0) {
        return Err(RebarError::InvalidInput(
            "limit must be at least 1.".to_string(),
        ));
    }

    let explicit_lang = match args.lang.as_deref() {
        Some(raw) => Some(parse_lang(raw)?),
        None => None,
    };
    let glob_filter = match args.glob.as_deref() {
        Some(raw) => Some(CompiledGlob::new(raw, true)?),
        None => None,
    };

    let cwd = cwd.to_path_buf();
    tokio::task::spawn_blocking(move || {
        execute_ast_grep(
            &cwd,
            &args,
            explicit_lang,
            glob_filter.as_ref(),
            preview_bytes,
            &cancel,
        )
    })
    .await
    .map_err(|err| RebarError::Internal(format!("ast_grep worker failed: {err}")))?
}

/// Search files under `cwd` by AST syntax pattern.
pub async fn run_ast_grep(
    cwd: &Path,
    args: AstGrepArgs,
    cancel: CancellationToken,
) -> RebarResult<ToolResult> {
    run_ast_grep_detailed(cwd, args, cancel)
        .await
        .map(|outcome| outcome.tool_result)
}

/// Rewrite syntax matches under `cwd` (preview by default; writes only when `args.apply` is true),
/// returning committed file mutations and touched paths on apply or structured preview data on dry-run.
pub async fn run_ast_edit_detailed(
    cwd: &Path,
    args: AstEditArgs,
    cancel: CancellationToken,
) -> RebarResult<AstEditOutcome> {
    run_ast_edit_detailed_with_budget(cwd, args, DEFAULT_PREVIEW_BYTES, cancel).await
}

/// Rewrite syntax matches under `cwd`, capping dry-run inline previews by `preview_bytes`.
pub async fn run_ast_edit_detailed_with_budget(
    cwd: &Path,
    args: AstEditArgs,
    preview_bytes: usize,
    cancel: CancellationToken,
) -> RebarResult<AstEditOutcome> {
    run_ast_edit_reviewed(cwd, args, preview_bytes, cancel, None).await
}

pub(crate) async fn run_ast_edit_reviewed(
    cwd: &Path,
    args: AstEditArgs,
    preview_bytes: usize,
    cancel: CancellationToken,
    review: Option<crate::review::Review>,
) -> RebarResult<AstEditOutcome> {
    if cancel.is_cancelled() {
        return Err(RebarError::Cancelled("ast_edit cancelled.".to_string()));
    }
    if args.path.trim().is_empty() {
        return Err(RebarError::InvalidInput(
            "path must be non-empty.".to_string(),
        ));
    }
    if args.pat.trim().is_empty() {
        return Err(RebarError::InvalidInput(
            "pat must be non-empty.".to_string(),
        ));
    }

    let explicit_lang = match args.lang.as_deref() {
        Some(raw) => Some(parse_lang(raw)?),
        None => None,
    };
    let glob_filter = match args.glob.as_deref() {
        Some(raw) => Some(CompiledGlob::new(raw, true)?),
        None => None,
    };

    let cwd = cwd.to_path_buf();
    tokio::task::spawn_blocking(move || {
        execute_ast_edit(
            &cwd,
            &args,
            explicit_lang,
            glob_filter.as_ref(),
            preview_bytes,
            &cancel,
            review,
        )
    })
    .await
    .map_err(|err| RebarError::Internal(format!("ast_edit worker failed: {err}")))?
}

/// Rewrite syntax matches under `cwd` (preview by default; writes only when `args.apply` is true).
///
/// Output conventions (matching `refactor.ts` and `server.test.ts`):
/// - Preview header: `Preview (no writes): <N> replacements in <M> files.`
///   followed by `<path>:<startLine>:<startColumn>  "<before>" → "<after>"` lines.
/// - Apply header: `Applied: <N> replacements in <M> files.`
///   followed by `<path>: <count>` lines.
/// - Enforces safety bounds (`MAX_FILES = 1000`, `MAX_REPLACEMENTS = 1000`) and fails on
///   parse errors before writing anything.
pub async fn run_ast_edit(
    cwd: &Path,
    args: AstEditArgs,
    cancel: CancellationToken,
) -> RebarResult<ToolResult> {
    run_ast_edit_detailed(cwd, args, cancel)
        .await
        .map(|outcome| outcome.tool_result)
}

#[derive(Debug, Clone)]
struct CandidateFile {
    abs_path: PathBuf,
    rel_path: String,
    lang: SupportLang,
    explicit_single: bool,
}

#[derive(Debug)]
struct CompiledGlob {
    matcher: GlobMatcher,
    match_basename: bool,
}

impl CompiledGlob {
    fn new(raw: &str, allow_basename_match: bool) -> RebarResult<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(RebarError::InvalidInput(
                "glob must be non-empty.".to_string(),
            ));
        }
        let mut normalized = trimmed;
        while let Some(rest) = normalized.strip_prefix("./") {
            normalized = rest;
        }
        let matcher = GlobBuilder::new(normalized)
            .literal_separator(true)
            .build()
            .map_err(|err| {
                RebarError::InvalidInput(format!("Invalid glob pattern '{raw}': {err}"))
            })?
            .compile_matcher();
        let match_basename = allow_basename_match && !normalized.contains('/');
        Ok(Self {
            matcher,
            match_basename,
        })
    }

    fn matches(&self, rel_to_base: &str, file_name: Option<&str>) -> bool {
        if self.matcher.is_match(rel_to_base) {
            return true;
        }
        if self.match_basename {
            if let Some(name) = file_name {
                return self.matcher.is_match(name);
            }
        }
        false
    }
}

struct LineIndex<'a> {
    source: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    fn new(source: &'a str) -> Self {
        let mut line_starts = vec![0];
        for (idx, byte) in source.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            source,
            line_starts,
        }
    }

    /// Convert a byte offset into 1-based `(line, column)` where column counts Unicode scalar values.
    fn line_col(&self, byte_offset: usize) -> (usize, usize) {
        let mut clamped = byte_offset.min(self.source.len());
        let line_idx = self
            .line_starts
            .partition_point(|&start| start <= clamped)
            .saturating_sub(1);
        let line_start = self.line_starts[line_idx];
        while clamped > line_start && !self.source.is_char_boundary(clamped) {
            clamped -= 1;
        }
        let col_chars = self.source[line_start..clamped].chars().count();
        (line_idx + 1, col_chars + 1)
    }

    fn line_count(&self) -> usize {
        if self.source.is_empty() {
            0
        } else if self.source.ends_with('\n') {
            self.line_starts.len().saturating_sub(1)
        } else {
            self.line_starts.len()
        }
    }

    /// Return 1-based line contents without trailing line endings.
    fn line_text(&self, one_based_line: usize) -> &'a str {
        if one_based_line == 0 || one_based_line > self.line_count() {
            return "";
        }
        let idx = one_based_line - 1;
        let start = self.line_starts[idx];
        let end = if idx + 1 < self.line_starts.len() {
            self.line_starts[idx + 1]
        } else {
            self.source.len()
        };
        self.source[start..end]
            .trim_end_matches('\n')
            .trim_end_matches('\r')
    }
}

#[derive(Debug)]
struct GrepMatch {
    rel_path: String,
    start_line: usize,
    start_col: usize,
    end_line: usize,
    end_col: usize,
    text: String,
    captures: Option<serde_json::Value>,
    context_lines: Vec<(usize, String, bool)>,
}

#[derive(Debug)]
struct PlannedEdit {
    start: usize,
    end: usize,
    start_line: usize,
    start_col: usize,
    before: String,
    after: String,
}

#[derive(Debug)]
struct PlannedFileEdit {
    abs_path: PathBuf,
    rel_path: String,
    source: String,
    edits: Vec<PlannedEdit>,
}

fn format_grep_match(m: &GrepMatch, context: usize) -> String {
    if context > 0 && !m.context_lines.is_empty() {
        let mut block = if m.text.contains('\n') {
            format!(
                "{}:{}:{}-{}:{}:",
                m.rel_path, m.start_line, m.start_col, m.end_line, m.end_col
            )
        } else {
            format!(
                "{}:{}:{}: {}",
                m.rel_path, m.start_line, m.start_col, m.text
            )
        };
        for (ln, line_text, is_match_line) in &m.context_lines {
            let marker = if *is_match_line { '>' } else { ' ' };
            let _ = write!(block, "\n{marker} {ln}: {line_text}");
        }
        block
    } else if m.text.contains('\n') {
        let mut block = format!(
            "{}:{}:{}-{}:{}:",
            m.rel_path, m.start_line, m.start_col, m.end_line, m.end_col
        );
        for line in m.text.lines() {
            block.push_str("\n  ");
            block.push_str(line);
        }
        block
    } else {
        format!(
            "{}:{}:{}: {}",
            m.rel_path, m.start_line, m.start_col, m.text
        )
    }
}

/// Only named terminals require exact text in ast-grep's smart matcher.
/// `Pattern::fixed_string` can select an unnamed token, which may match
/// by kind alone or be skipped after an ellipsis.
fn required_grep_literals(pattern: &Pattern) -> Vec<String> {
    fn collect<'a>(node: &'a PatternNode, terms: &mut Vec<&'a str>) {
        match node {
            PatternNode::Terminal {
                text,
                is_named: true,
                ..
            } if !text.is_empty() => terms.push(text),
            PatternNode::Internal { children, .. } => {
                for child in children {
                    collect(child, terms);
                }
            }
            _ => {}
        }
    }

    let mut terms = Vec::new();
    if matches!(pattern.strictness, MatchStrictness::Smart) {
        collect(&pattern.node, &mut terms);
    }
    // Two distinct terms can distinguish e.g. JSON.parse from unrelated
    // parse calls while bounding the number of scans for large patterns.
    terms.sort_unstable_by_key(|text| Reverse((text.len(), *text)));
    terms.dedup();
    terms.into_iter().take(2).map(str::to_owned).collect()
}

// Limit additional data independently of the match count. Return an explicit
// error if a capture would be lost, so an analysis cannot silently undercount.
#[derive(Default)]
struct CaptureBudget {
    nodes: usize,
    text_bytes: usize,
}

impl CaptureBudget {
    fn collect<D: ast_grep_core::Doc>(
        &mut self,
        hit: &ast_grep_core::NodeMatch<'_, D>,
    ) -> RebarResult<serde_json::Value> {
        use ast_grep_core::meta_var::MetaVariable;
        let env = hit.get_env();
        let start = hit.range().start;
        let mut captures = serde_json::Map::new();
        for var in env.get_matched_variables() {
            let (name, nodes) = match var {
                MetaVariable::Capture(name, _) => {
                    let nodes = env.get_match(&name).cloned().into_iter().collect();
                    (name, nodes)
                }
                MetaVariable::MultiCapture(name) => {
                    let mut nodes = env.get_multiple_matches(&name);
                    nodes.retain(|n| n.is_named() && !n.is_extra());
                    (name, nodes)
                }
                _ => continue,
            };
            let mut values = Vec::new();
            for node in nodes {
                let span = node.range();
                if span.start < start || span.end > hit.range().end {
                    return Err(RebarError::External(
                        "Captured node was outside its match.".into(),
                    ));
                }
                self.nodes += 1;
                self.text_bytes = self.text_bytes.saturating_add(span.len());
                if self.nodes > 100_000 || self.text_bytes > 8 * 1024 * 1024 {
                    return Err(RebarError::InvalidInput(
                        "Capture budget exceeded. Narrow the search or omit captures.".into(),
                    ));
                }
                values.push(serde_json::json!({
                    "kind":node.kind(), "text":node.text(),
                    "start_byte":span.start-start, "end_byte":span.end-start,
                }));
            }
            captures.insert(name, serde_json::Value::Array(values));
        }
        Ok(serde_json::Value::Object(captures))
    }
}

fn execute_ast_grep(
    cwd: &Path,
    args: &AstGrepArgs,
    explicit_lang: Option<SupportLang>,
    glob_filter: Option<&CompiledGlob>,
    preview_bytes: usize,
    cancel: &CancellationToken,
) -> RebarResult<AstGrepOutcome> {
    check_cancelled(cancel, "ast_grep")?;

    let mut pattern_cache: HashMap<SupportLang, Result<Pattern, String>> = HashMap::new();
    if let Some(lang) = explicit_lang {
        let compiled = compile_pattern(&args.pat, lang)?;
        pattern_cache.insert(lang, Ok(compiled));
    }

    let raw_path = args.path.as_deref().unwrap_or(".");
    let candidates = collect_candidate_files(
        cwd,
        raw_path,
        explicit_lang,
        glob_filter,
        None,
        cancel,
        "ast_grep",
    )?;

    let context = args.context.unwrap_or(0);
    let mut matches: Vec<GrepMatch> = Vec::new();
    let mut capture_budget = CaptureBudget::default();
    let mut hit_collect_cap = false;
    let mut compiled_any_lang = explicit_lang.is_some();
    let mut first_pattern_err: Option<String> = None;
    let mut required_by_lang = HashMap::new();

    for file in &candidates {
        check_cancelled(cancel, "ast_grep")?;

        let pattern = match get_or_compile_pattern(&mut pattern_cache, &args.pat, file.lang) {
            Ok(pat) => {
                compiled_any_lang = true;
                pat
            }
            Err(err_msg) => {
                if explicit_lang.is_some() || file.explicit_single {
                    return Err(RebarError::InvalidInput(err_msg));
                }
                if first_pattern_err.is_none() {
                    first_pattern_err = Some(err_msg);
                }
                continue;
            }
        };

        let source = match read_source_file(&file.abs_path, file.explicit_single)? {
            Some(src) => src,
            None => continue,
        };

        let required = required_by_lang
            .entry(file.lang)
            .or_insert_with(|| required_grep_literals(pattern));
        if required.iter().any(|term| !source.contains(term)) {
            continue;
        }

        let ast = file.lang.ast_grep(&source);
        let line_index = LineIndex::new(&source);
        let mut file_matches: Vec<GrepMatch> = Vec::new();

        for node_match in ast.root().find_all(pattern) {
            let range = node_match.range();
            let (start_line, start_col) = line_index.line_col(range.start);
            let (end_line, end_col) = line_index.line_col(range.end);
            let matched_text = node_match.text().into_owned();

            let context_lines = if context > 0 {
                let last_line = if range.end > range.start {
                    line_index.line_col(range.end - 1).0
                } else {
                    start_line
                };
                let ctx_start = start_line.saturating_sub(context).max(1);
                let ctx_end = last_line
                    .saturating_add(context)
                    .min(line_index.line_count());
                (ctx_start..=ctx_end)
                    .map(|ln| {
                        let is_match_line = ln >= start_line && ln <= last_line;
                        (ln, line_index.line_text(ln).to_string(), is_match_line)
                    })
                    .collect()
            } else {
                Vec::new()
            };

            file_matches.push(GrepMatch {
                rel_path: file.rel_path.clone(),
                start_line,
                start_col,
                end_line,
                end_col,
                text: matched_text,
                captures: args
                    .captures
                    .then(|| capture_budget.collect(&node_match))
                    .transpose()?,
                context_lines,
            });
        }

        file_matches.sort_by(|a, b| {
            (a.start_line, a.start_col, a.end_line, a.end_col).cmp(&(
                b.start_line,
                b.start_col,
                b.end_line,
                b.end_col,
            ))
        });

        for m in file_matches {
            if matches.len() >= MAX_GREP_COLLECT {
                hit_collect_cap = true;
                break;
            }
            matches.push(m);
        }

        if hit_collect_cap {
            break;
        }
    }

    if !compiled_any_lang {
        if let Some(err_msg) = first_pattern_err {
            return Err(RebarError::InvalidInput(err_msg));
        }
    }

    if matches.is_empty() {
        return Ok(AstGrepOutcome {
            tool_result: ToolResult::text("No matches found."),
            summary: format!("ast_grep `{}` (0 matches across 0 files)", args.pat),
            total: 0,
            shown: 0,
            truncated: false,
            full_text: "No matches found.".to_string(),
            items: serde_json::Value::Array(Vec::new()),
        });
    }

    matches.sort_by(|a, b| {
        (
            &a.rel_path,
            a.start_line,
            a.start_col,
            a.end_line,
            a.end_col,
        )
            .cmp(&(
                &b.rel_path,
                b.start_line,
                b.start_col,
                b.end_line,
                b.end_col,
            ))
    });

    let file_count = matches
        .iter()
        .map(|m| m.rel_path.as_str())
        .collect::<HashSet<_>>()
        .len();
    let total = matches.len();
    let preview_cap = args.limit.unwrap_or(if args.captures {
        3
    } else {
        DEFAULT_PREVIEW_ITEMS
    });

    let match_word = if total == 1 { "match" } else { "matches" };
    let file_word = if file_count == 1 { "file" } else { "files" };
    let summary = format!(
        "ast_grep `{}` ({total} {match_word} across {file_count} {file_word})",
        args.pat
    );

    let all_formatted: Vec<String> = matches
        .iter()
        .map(|m| format_grep_match(m, context))
        .collect();
    let items = serde_json::Value::Array(
        matches
            .iter_mut()
            .map(|m| {
                let mut item = serde_json::json!({
                    "path": m.rel_path,
                    "line": m.start_line,
                    "column": m.start_col,
                    "end_line": m.end_line,
                    "end_column": m.end_col,
                    "text": m.text,
                });
                if let Some(captures) = m.captures.take() {
                    item["captures"] = captures;
                }
                item
            })
            .collect(),
    );

    let full_text = if hit_collect_cap {
        let mut full_lines = all_formatted.clone();
        full_lines.push(format!(
            "... (collection capped at {MAX_GREP_COLLECT} matches)"
        ));
        full_lines.join("\n")
    } else {
        all_formatted.join("\n")
    };

    let footer_reserve = AST_PREVIEW_FOOTER_RESERVE + if args.captures { 160 } else { 0 };
    let body_byte_budget = preview_bytes.saturating_sub(footer_reserve);
    let mut preview_lines: Vec<String> = Vec::with_capacity(total.min(preview_cap) + 1);
    let mut used_bytes: usize = 0;
    let mut byte_capped = false;
    for row in all_formatted.into_iter().take(preview_cap) {
        let added = if preview_lines.is_empty() {
            row.len()
        } else {
            row.len() + 1
        };
        if !preview_lines.is_empty() && used_bytes.saturating_add(added) > body_byte_budget {
            byte_capped = true;
            break;
        }
        used_bytes = used_bytes.saturating_add(added);
        preview_lines.push(row);
    }
    let shown = preview_lines.len();
    let truncated = total > shown || hit_collect_cap;

    if truncated {
        if total > shown {
            if byte_capped {
                preview_lines.push(format!(
                    "... (showing {shown} of {total} matches; preview capped at {preview_bytes} bytes)"
                ));
            } else if let Some(limit) = args.limit {
                preview_lines.push(format!(
                    "... (truncated at limit {limit}; showing {shown} of {total} matches)"
                ));
            } else {
                preview_lines.push(format!(
                    "... (showing {shown} of {total} matches; preview capped at {preview_cap})"
                ));
            }
        } else if hit_collect_cap {
            preview_lines.push(format!(
                "... (collection capped at {MAX_GREP_COLLECT} matches)"
            ));
        }
    }

    Ok(AstGrepOutcome {
        tool_result: ToolResult::text(preview_lines.join("\n")),
        summary,
        total,
        shown,
        truncated,
        full_text,
        items,
    })
}

fn execute_ast_edit(
    cwd: &Path,
    args: &AstEditArgs,
    explicit_lang: Option<SupportLang>,
    glob_filter: Option<&CompiledGlob>,
    preview_bytes: usize,
    cancel: &CancellationToken,
    mut review: Option<crate::review::Review>,
) -> RebarResult<AstEditOutcome> {
    check_cancelled(cancel, "ast_edit")?;

    let mut pattern_cache: HashMap<SupportLang, Result<Pattern, String>> = HashMap::new();
    if let Some(lang) = explicit_lang {
        let compiled = compile_pattern(&args.pat, lang)?;
        pattern_cache.insert(lang, Ok(compiled));
    }

    let candidates = collect_candidate_files(
        cwd,
        &args.path,
        explicit_lang,
        glob_filter,
        Some(MAX_FILES),
        cancel,
        "ast_edit",
    )?;

    let mut parse_errors: Vec<String> = Vec::new();
    let mut planned_files: Vec<PlannedFileEdit> = Vec::new();
    let mut total_replacements: usize = 0;
    let mut compiled_any_lang = explicit_lang.is_some();
    let mut first_pattern_err: Option<String> = None;
    let replacer: &str = args.out.as_str();

    for file in &candidates {
        check_cancelled(cancel, "ast_edit")?;

        let pattern = match get_or_compile_pattern(&mut pattern_cache, &args.pat, file.lang) {
            Ok(pat) => {
                compiled_any_lang = true;
                pat
            }
            Err(err_msg) => {
                if explicit_lang.is_some() || file.explicit_single {
                    return Err(RebarError::InvalidInput(err_msg));
                }
                if first_pattern_err.is_none() {
                    first_pattern_err = Some(err_msg);
                }
                continue;
            }
        };

        let source = match read_source_file(&file.abs_path, file.explicit_single)? {
            Some(src) => src,
            None => continue,
        };

        let ast = file.lang.ast_grep(&source);
        let root = ast.root();
        let line_index = LineIndex::new(&source);

        if let Some((err_line, err_col)) = find_first_parse_error(&root, &line_index) {
            parse_errors.push(format!(
                "{}:{err_line}:{err_col}: parse error",
                file.rel_path
            ));
            continue;
        }

        let mut raw_edits: Vec<PlannedEdit> = Vec::new();
        for node_match in root.find_all(pattern) {
            let edit = node_match.make_edit(pattern, &replacer);
            let start = edit.position;
            let end = start.saturating_add(edit.deleted_length);
            if end > source.len()
                || !source.is_char_boundary(start)
                || !source.is_char_boundary(end)
            {
                return Err(RebarError::Internal(format!(
                    "Invalid edit byte range {start}..{end} in '{}'.",
                    file.rel_path
                )));
            }
            let before = source[start..end].to_string();
            let after = String::from_utf8(edit.inserted_text).map_err(|err| {
                RebarError::Internal(format!(
                    "Replacement in '{}' produced invalid UTF-8: {err}",
                    file.rel_path
                ))
            })?;
            let (start_line, start_col) = line_index.line_col(start);
            raw_edits.push(PlannedEdit {
                start,
                end,
                start_line,
                start_col,
                before,
                after,
            });
        }

        if raw_edits.is_empty() {
            continue;
        }

        // Keep deterministic non-overlapping edits (outermost / earliest match wins).
        raw_edits.sort_by_key(|e| (e.start, Reverse(e.end)));
        let mut non_overlapping: Vec<PlannedEdit> = Vec::with_capacity(raw_edits.len());
        let mut last_end: usize = 0;
        for edit in raw_edits {
            if edit.start >= last_end {
                last_end = edit.end;
                non_overlapping.push(edit);
            }
        }

        total_replacements += non_overlapping.len();
        if total_replacements > MAX_REPLACEMENTS {
            return Err(RebarError::InvalidInput(format!(
                "Rewrite preview reached its limit (max {MAX_REPLACEMENTS} replacements). Narrow path or glob; no changes applied."
            )));
        }

        let updated = rewrite_text(&source, &non_overlapping);
        if let Some((line, col)) = find_first_parse_error(
            &file.lang.ast_grep(&updated).root(),
            &LineIndex::new(&updated),
        ) {
            parse_errors.push(format!(
                "{}:{line}:{col}: replacement produces invalid syntax",
                file.rel_path
            ));
            continue;
        }
        if let Some(r) = review.as_mut() {
            for edit in &non_overlapping {
                r.bind(&(edit.start, edit.end, &edit.after))?;
            }
            r.text(&file.abs_path, &file.rel_path, &source, &updated)?;
        }
        planned_files.push(PlannedFileEdit {
            abs_path: file.abs_path.clone(),
            rel_path: file.rel_path.clone(),
            source,
            edits: non_overlapping,
        });
    }

    if !compiled_any_lang {
        if let Some(err_msg) = first_pattern_err {
            return Err(RebarError::InvalidInput(err_msg));
        }
    }

    if !parse_errors.is_empty() {
        return Err(RebarError::InvalidInput(format!(
            "Incomplete rewrite preview; no changes applied. {}",
            parse_errors.join("; ")
        )));
    }

    let files_touched = planned_files.len();
    let writing = args.apply && total_replacements > 0;

    if args.apply {
        if let Some(r) = review.take() {
            r.finish(&mut ToolResult::text(""))?;
        }
    }
    if writing {
        for file in &planned_files {
            check_cancelled(cancel, "ast_edit")?;
            if fs::read(&file.abs_path)? != file.source.as_bytes() {
                return Err(crate::review::stale());
            }
        }
        let (mutations, touched_files) = commit_planned_edits(&planned_files, cancel)?;

        let summary =
            format!("Applied: {total_replacements} replacements in {files_touched} files.");
        let mut lines = Vec::with_capacity(files_touched + 1);
        lines.push(summary);
        for file in &planned_files {
            lines.push(format!("{}: {}", file.rel_path, file.edits.len()));
        }
        Ok(AstEditOutcome {
            tool_result: ToolResult::text(lines.join("\n")),
            mutations,
            touched_files,
            stored: None,
        })
    } else {
        let header = format!(
            "Preview (no writes): {total_replacements} replacements in {files_touched} files."
        );
        let mut all_rows = Vec::with_capacity(total_replacements);
        let mut all_items = Vec::with_capacity(total_replacements);
        for file in &planned_files {
            for edit in &file.edits {
                let before_json = serde_json::to_string(&edit.before)?;
                let after_json = serde_json::to_string(&edit.after)?;
                all_rows.push(format!(
                    "{}:{}:{}  {before_json} → {after_json}",
                    file.rel_path, edit.start_line, edit.start_col
                ));
                all_items.push(serde_json::json!({
                    "path": file.rel_path,
                    "line": edit.start_line,
                    "column": edit.start_col,
                    "before": edit.before,
                    "after": edit.after,
                }));
            }
        }

        let preview_cap = DEFAULT_PREVIEW_ITEMS;
        let body_byte_budget = preview_bytes.saturating_sub(AST_PREVIEW_FOOTER_RESERVE);
        let mut selected_rows: Vec<String> =
            Vec::with_capacity(total_replacements.min(preview_cap));
        let mut used_bytes = header.len();
        for row in all_rows.iter().take(preview_cap) {
            let added = row.len() + 1;
            if !selected_rows.is_empty() && used_bytes.saturating_add(added) > body_byte_budget {
                break;
            }
            used_bytes = used_bytes.saturating_add(added);
            selected_rows.push(row.clone());
        }
        let shown = selected_rows.len();
        let truncated = total_replacements > shown;

        let stored = if !args.apply && total_replacements > 0 {
            let mut full_lines = Vec::with_capacity(all_rows.len() + 1);
            full_lines.push(header.clone());
            full_lines.extend(all_rows.iter().cloned());
            let full_text = full_lines.join("\n");
            let store_summary = format!(
                "ast_edit preview `{}` -> `{}` ({total_replacements} replacements in {files_touched} files)",
                args.pat, args.out
            );
            Some((
                store_summary,
                total_replacements,
                shown,
                truncated,
                full_text,
                serde_json::Value::Array(all_items),
            ))
        } else {
            None
        };

        let mut preview_lines = Vec::with_capacity(shown + 2);
        preview_lines.push(header);
        preview_lines.extend(selected_rows);
        if truncated {
            preview_lines.push(format!(
                "... (showing {shown} of {total_replacements} planned replacements)"
            ));
        }

        let mut tool_result = ToolResult::text(preview_lines.join("\n"));
        if let Some(r) = review {
            r.finish(&mut tool_result)?;
        }
        Ok(AstEditOutcome {
            tool_result,
            mutations: Vec::new(),
            touched_files: Vec::new(),
            stored,
        })
    }
}

#[cfg(unix)]
fn read_unix_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).ok().map(|m| m.permissions().mode())
}

#[cfg(not(unix))]
fn read_unix_mode(_path: &Path) -> Option<u32> {
    None
}

fn rewrite_text(source: &str, edits: &[PlannedEdit]) -> String {
    let mut updated = source.to_owned();
    for edit in edits.iter().rev() {
        updated.replace_range(edit.start..edit.end, &edit.after);
    }
    updated
}

/// Stage all file rewrites in memory, gate on cancellation once before mutating disk,
/// attempt best-effort rollback of earlier files if a mid-batch write fails, and return
/// journal mutations + touched file paths for committed writes.
fn commit_planned_edits(
    planned_files: &[PlannedFileEdit],
    cancel: &CancellationToken,
) -> RebarResult<(Vec<FileMutation>, Vec<PathBuf>)> {
    let mut staged: Vec<(&PlannedFileEdit, String, PathBuf, Option<u32>)> =
        Vec::with_capacity(planned_files.len());
    for file in planned_files {
        check_cancelled(cancel, "ast_edit")?;
        let updated = rewrite_text(&file.source, &file.edits);
        let canonical_path =
            fs::canonicalize(&file.abs_path).unwrap_or_else(|_| file.abs_path.clone());
        let before_mode = read_unix_mode(&file.abs_path);
        staged.push((file, updated, canonical_path, before_mode));
    }

    // Final cancellation check before mutating disk; once writes start, complete the batch
    // rather than aborting mid-commit and tearing multi-file edits.
    check_cancelled(cancel, "ast_edit")?;

    let mut written: Vec<&PlannedFileEdit> = Vec::with_capacity(staged.len());
    let mut mutations: Vec<FileMutation> = Vec::with_capacity(staged.len());
    let mut touched_files: Vec<PathBuf> = Vec::with_capacity(staged.len());

    for (file, updated, canonical_path, before_mode) in staged {
        if let Err(write_err) = fs::write(&file.abs_path, updated.as_bytes()) {
            let mut rollback_failures: Vec<String> = Vec::new();
            for prev in written.iter().rev() {
                if let Err(rb_err) = fs::write(&prev.abs_path, prev.source.as_bytes()) {
                    rollback_failures.push(format!("{} ({rb_err})", prev.rel_path));
                }
            }
            if rollback_failures.is_empty() {
                return Err(RebarError::Io(std::io::Error::new(
                    write_err.kind(),
                    format!(
                        "Failed writing '{}': {write_err} (rolled back {} earlier file(s)).",
                        file.rel_path,
                        written.len()
                    ),
                )));
            }
            return Err(RebarError::Internal(format!(
                "Failed writing '{}': {write_err}; rollback failed for modified file(s): {}",
                file.rel_path,
                rollback_failures.join(", ")
            )));
        }
        written.push(file);
        let after_hash = Some(sha256_hex(updated.as_bytes()));
        mutations.push(FileMutation {
            original_path: canonical_path.clone(),
            new_path: None,
            before_bytes: Some(file.source.as_bytes().to_vec()),
            before_mode,
            after_hash,
            deleted: false,
        });
        touched_files.push(canonical_path);
    }

    Ok((mutations, touched_files))
}

fn find_first_parse_error<D: ast_grep_core::Doc>(
    root: &ast_grep_core::Node<'_, D>,
    line_index: &LineIndex<'_>,
) -> Option<(usize, usize)> {
    for node in root.dfs() {
        if node.is_error() || node.is_missing() {
            return Some(line_index.line_col(node.range().start));
        }
    }
    None
}

fn check_cancelled(cancel: &CancellationToken, tool: &str) -> RebarResult<()> {
    if cancel.is_cancelled() {
        Err(RebarError::Cancelled(format!("{tool} cancelled.")))
    } else {
        Ok(())
    }
}

fn compile_pattern(pat: &str, lang: SupportLang) -> RebarResult<Pattern> {
    Pattern::try_new(pat, lang)
        .map_err(|err| RebarError::InvalidInput(format!("Invalid AST pattern for {lang:?}: {err}")))
}

fn get_or_compile_pattern<'a>(
    cache: &'a mut HashMap<SupportLang, Result<Pattern, String>>,
    pat: &str,
    lang: SupportLang,
) -> Result<&'a Pattern, String> {
    let entry = cache.entry(lang).or_insert_with(|| {
        Pattern::try_new(pat, lang)
            .map_err(|err| format!("Invalid AST pattern for {lang:?}: {err}"))
    });
    match entry {
        Ok(compiled) => Ok(compiled),
        Err(msg) => Err(msg.clone()),
    }
}

fn read_source_file(path: &Path, explicit_single: bool) -> RebarResult<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if !explicit_single && err.kind() == std::io::ErrorKind::InvalidData => Ok(None),
        Err(err) => Err(RebarError::Io(err)),
    }
}

/// Parse a user-supplied language identifier or common alias into [`SupportLang`].
fn parse_lang(raw: &str) -> RebarResult<SupportLang> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RebarError::InvalidInput(
            "lang must be non-empty.".to_string(),
        ));
    }

    let lower = trimmed.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "typescript" | "ts" | "mts" | "cts" => Some(SupportLang::TypeScript),
        "tsx" => Some(SupportLang::Tsx),
        "javascript" | "js" | "jsx" | "mjs" | "cjs" => Some(SupportLang::JavaScript),
        "python" | "py" | "pyi" => Some(SupportLang::Python),
        "rust" | "rs" => Some(SupportLang::Rust),
        "go" | "golang" => Some(SupportLang::Go),
        "cpp" | "c++" | "cxx" | "cc" | "hpp" | "hh" | "hxx" => Some(SupportLang::Cpp),
        "c" | "h" => Some(SupportLang::C),
        "java" => Some(SupportLang::Java),
        "bash" | "sh" | "shell" | "zsh" => Some(SupportLang::Bash),
        "json" | "jsonc" => Some(SupportLang::Json),
        "yaml" | "yml" => Some(SupportLang::Yaml),
        "html" | "htm" => Some(SupportLang::Html),
        "css" => Some(SupportLang::Css),
        "swift" => Some(SupportLang::Swift),
        "kotlin" | "kt" | "kts" => Some(SupportLang::Kotlin),
        "zig" => Some(SupportLang::Zig),
        "ruby" | "rb" => Some(SupportLang::Ruby),
        "php" => Some(SupportLang::Php),
        "csharp" | "c#" | "cs" | "c_sharp" | "c-sharp" => Some(SupportLang::CSharp),
        "scala" | "sc" => Some(SupportLang::Scala),
        "lua" => Some(SupportLang::Lua),
        "elixir" | "ex" | "exs" => Some(SupportLang::Elixir),
        "haskell" | "hs" => Some(SupportLang::Haskell),
        "hcl" | "tf" | "tfvars" | "terraform" => Some(SupportLang::Hcl),
        "nix" => Some(SupportLang::Nix),
        "solidity" | "sol" => Some(SupportLang::Solidity),
        "dart" => Some(SupportLang::Dart),
        _ => None,
    };

    if let Some(lang) = mapped {
        return Ok(lang);
    }

    SupportLang::from_str(trimmed)
        .or_else(|_| SupportLang::from_str(&lower))
        .map_err(|_| RebarError::InvalidInput(format!("Unsupported language '{raw}'.")))
}

/// Infer a [`SupportLang`] from a file path via `ast-grep-language` with common alias fallbacks.
fn infer_lang_from_path(path: &Path) -> Option<SupportLang> {
    if let Some(lang) = <SupportLang as Language>::from_path(path) {
        return Some(lang);
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "mts" | "cts" => Some(SupportLang::TypeScript),
        "mjs" | "cjs" | "jsx" => Some(SupportLang::JavaScript),
        "pyi" => Some(SupportLang::Python),
        "zsh" => Some(SupportLang::Bash),
        "tf" | "tfvars" => Some(SupportLang::Hcl),
        "kts" => Some(SupportLang::Kotlin),
        "exs" => Some(SupportLang::Elixir),
        "sol" => Some(SupportLang::Solidity),
        "yml" => Some(SupportLang::Yaml),
        "sc" => Some(SupportLang::Scala),
        _ => None,
    }
}

fn collect_candidate_files(
    cwd: &Path,
    raw_path: &str,
    explicit_lang: Option<SupportLang>,
    glob_filter: Option<&CompiledGlob>,
    max_files: Option<usize>,
    cancel: &CancellationToken,
    tool_name: &str,
) -> RebarResult<Vec<CandidateFile>> {
    let canonical_cwd = fs::canonicalize(cwd).ok();
    let segments: Vec<&str> = raw_path
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let segments = if segments.is_empty() {
        vec!["."]
    } else {
        segments
    };

    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut files: Vec<CandidateFile> = Vec::new();

    for seg in segments {
        check_cancelled(cancel, tool_name)?;

        let literal_target = resolve_against_cwd(cwd, seg);
        let literal_exists = literal_target.exists();

        if !literal_exists && has_glob_meta(seg) {
            let (static_prefix, path_glob_raw) = split_glob_path(seg);
            let walk_root = if static_prefix.as_os_str().is_empty() {
                normalize_path(cwd)
            } else {
                resolve_against_cwd(cwd, &static_prefix.to_string_lossy())
            };
            if !walk_root.exists() {
                return Err(RebarError::NotFound(format!("Path not found: {seg}")));
            }
            let path_glob = CompiledGlob::new(&path_glob_raw, false)?;
            walk_directory_into(
                cwd,
                canonical_cwd.as_deref(),
                &walk_root,
                explicit_lang,
                Some(&path_glob),
                glob_filter,
                max_files,
                cancel,
                tool_name,
                &mut seen,
                &mut files,
            )?;
            continue;
        }

        let meta = fs::metadata(&literal_target).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                RebarError::NotFound(format!("Path not found: {seg}"))
            } else {
                RebarError::Io(err)
            }
        })?;

        if meta.is_file() {
            let file_name = literal_target.file_name().and_then(|n| n.to_str());
            let rel_path = display_rel_path(cwd, canonical_cwd.as_deref(), &literal_target);
            if let Some(gf) = glob_filter {
                if !gf.matches(&rel_path, file_name) {
                    continue;
                }
            }
            let lang = match explicit_lang.or_else(|| infer_lang_from_path(&literal_target)) {
                Some(l) => l,
                None => {
                    return Err(RebarError::InvalidInput(format!(
                        "Unsupported or unrecognized language for '{rel_path}'; specify lang explicitly."
                    )));
                }
            };
            let dedup_key =
                fs::canonicalize(&literal_target).unwrap_or_else(|_| literal_target.clone());
            if seen.insert(dedup_key) {
                files.push(CandidateFile {
                    abs_path: literal_target,
                    rel_path,
                    lang,
                    explicit_single: true,
                });
                if let Some(limit) = max_files {
                    if files.len() > limit {
                        return Err(RebarError::InvalidInput(format!(
                            "Rewrite preview reached its limit (max {limit} files). Narrow path or glob; no changes applied."
                        )));
                    }
                }
            }
        } else if meta.is_dir() {
            walk_directory_into(
                cwd,
                canonical_cwd.as_deref(),
                &literal_target,
                explicit_lang,
                None,
                glob_filter,
                max_files,
                cancel,
                tool_name,
                &mut seen,
                &mut files,
            )?;
        }
    }

    files.sort_by(|a, b| (&a.rel_path, &a.abs_path).cmp(&(&b.rel_path, &b.abs_path)));
    Ok(files)
}

#[allow(clippy::too_many_arguments)]
fn walk_directory_into(
    cwd: &Path,
    canonical_cwd: Option<&Path>,
    walk_root: &Path,
    explicit_lang: Option<SupportLang>,
    path_glob: Option<&CompiledGlob>,
    user_glob: Option<&CompiledGlob>,
    max_files: Option<usize>,
    cancel: &CancellationToken,
    tool_name: &str,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<CandidateFile>,
) -> RebarResult<()> {
    let mut builder = WalkBuilder::new(walk_root);
    builder
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true)
        .require_git(false);

    let has_glob_constraint = path_glob.is_some() || user_glob.is_some();

    for entry_res in builder.build() {
        check_cancelled(cancel, tool_name)?;
        let Ok(entry) = entry_res else {
            continue;
        };
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }

        let abs_path = entry.into_path();
        let file_name = abs_path.file_name().and_then(|n| n.to_str());
        let rel_to_root = abs_path
            .strip_prefix(walk_root)
            .map(path_to_slash)
            .unwrap_or_else(|_| path_to_slash(&abs_path));

        if let Some(pg) = path_glob {
            if !pg.matches(&rel_to_root, file_name) {
                continue;
            }
        }
        if let Some(ug) = user_glob {
            if !ug.matches(&rel_to_root, file_name) {
                continue;
            }
        }

        let lang = match explicit_lang {
            Some(forced) => {
                if !has_glob_constraint && infer_lang_from_path(&abs_path) != Some(forced) {
                    continue;
                }
                forced
            }
            None => match infer_lang_from_path(&abs_path) {
                Some(inferred) => inferred,
                None => continue,
            },
        };

        let dedup_key = fs::canonicalize(&abs_path).unwrap_or_else(|_| abs_path.clone());
        if !seen.insert(dedup_key) {
            continue;
        }

        let rel_path = display_rel_path(cwd, canonical_cwd, &abs_path);
        out.push(CandidateFile {
            abs_path,
            rel_path,
            lang,
            explicit_single: false,
        });

        if let Some(limit) = max_files {
            if out.len() > limit {
                return Err(RebarError::InvalidInput(format!(
                    "Rewrite preview reached its limit (max {limit} files). Narrow path or glob; no changes applied."
                )));
            }
        }
    }

    Ok(())
}

fn has_glob_meta(path: &str) -> bool {
    path.contains('*') || path.contains('?') || path.contains('[') || path.contains('{')
}

fn split_glob_path(raw: &str) -> (PathBuf, String) {
    let path = Path::new(raw);
    let mut prefix = PathBuf::new();
    let mut rest: Vec<String> = Vec::new();
    let mut in_glob = false;

    for comp in path.components() {
        let comp_str = comp.as_os_str().to_string_lossy();
        if !in_glob && !has_glob_meta(&comp_str) {
            prefix.push(comp.as_os_str());
        } else {
            in_glob = true;
            rest.push(comp_str.into_owned());
        }
    }

    (prefix, rest.join("/"))
}

fn resolve_against_cwd(cwd: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        normalize_path(p)
    } else {
        normalize_path(&cwd.join(p))
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => out.push(comp.as_os_str()),
            },
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn display_rel_path(cwd: &Path, canonical_cwd: Option<&Path>, file: &Path) -> String {
    if let Ok(rel) = file.strip_prefix(cwd) {
        return strip_dot_slash(path_to_slash(rel));
    }
    if let (Some(canon_cwd), Ok(canon_file)) = (canonical_cwd, fs::canonicalize(file)) {
        if let Ok(rel) = canon_file.strip_prefix(canon_cwd) {
            return strip_dot_slash(path_to_slash(rel));
        }
    }
    path_to_slash(file)
}

fn path_to_slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn strip_dot_slash(mut s: String) -> String {
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn captures_keep_typed_nodes_and_enforce_both_budgets() {
        let ast = SupportLang::TypeScript.ast_grep("call('è', /* note */ n + 1, 5_000)");
        let hit = ast.root().find("$FN($$$ARGS)").unwrap();
        let result = CaptureBudget::default().collect(&hit).unwrap();
        assert_eq!(result["FN"][0]["text"], "call");
        assert_eq!(result["ARGS"][0]["kind"], "string");
        assert_eq!(result["ARGS"][1]["text"], "n + 1");
        assert_eq!(result["ARGS"][2]["text"], "5_000");
        for capture in result["ARGS"].as_array().unwrap() {
            let start = capture["start_byte"].as_u64().unwrap() as usize;
            let end = capture["end_byte"].as_u64().unwrap() as usize;
            assert_eq!(&hit.text()[start..end], capture["text"]);
        }
        let mut by_count = CaptureBudget {
            nodes: 100_000,
            text_bytes: 0,
        };
        assert!(by_count.collect(&hit).is_err());
        let mut by_size = CaptureBudget {
            nodes: 0,
            text_bytes: 8 * 1024 * 1024,
        };
        assert!(by_size.collect(&hit).is_err());
    }

    #[test]
    fn grep_prefilter_only_uses_required_named_text() {
        let lang = SupportLang::TypeScript;
        let pat = compile_pattern("console.debug($$$ARGS)", lang).unwrap();
        assert_eq!(required_grep_literals(&pat), ["console", "debug"]);
        for query in ["$X", "$FUNC($$$ARGS)", "let $KEY = $VALUE"] {
            let pat = compile_pattern(query, lang).unwrap();
            assert!(required_grep_literals(&pat).is_empty(), "{query}");
        }
        let loose = pat.with_strictness(MatchStrictness::Signature);
        assert!(required_grep_literals(&loose).is_empty());
    }

    #[tokio::test]
    async fn grep_prefilter_preserves_inferred_languages_wildcards_and_fresh_reads() {
        let dir = tempdir().unwrap();
        let ts = dir.path().join("a.ts");
        fs::write(&ts, "other(1);\n").unwrap();
        fs::write(dir.path().join("b.py"), "café(2)\n").unwrap();
        fs::write(dir.path().join("c.ts"), "// café(3)\n").unwrap();
        let search = |pat: &str| {
            run_ast_grep_detailed(
                dir.path(),
                AstGrepArgs {
                    pat: pat.to_string(),
                    lang: None,
                    path: None,
                    glob: None,
                    limit: Some(1),
                    context: Some(1),
                    captures: false,
                },
                CancellationToken::new(),
            )
        };
        let wildcard = search("$FUNC($$$ARGS)").await.unwrap();
        assert_eq!(wildcard.total, 2);
        let before = search("café($$$ARGS)").await.unwrap();
        assert_eq!(before.total, 1);
        assert_eq!(before.items[0]["path"], "b.py");

        // Same byte length. A cached absence must not hide a new match.
        fs::write(&ts, "café(1);\n").unwrap();
        let after = search("café($$$ARGS)").await.unwrap();
        assert_eq!((after.total, after.shown, after.truncated), (2, 1, true));
        assert_eq!(after.items[0]["path"], "a.ts");
        assert_eq!(after.items[1], before.items[0]);

        fs::write(&ts, "JSON /* comment */ . parse(input);\n").unwrap();
        fs::write(dir.path().join("c.ts"), "other.parse(input);\n").unwrap();
        let qualified = search("JSON.parse($$$ARGS)").await.unwrap();
        assert_eq!(qualified.total, 1);
        assert_eq!(qualified.items[0]["path"], "a.ts");
    }

    #[tokio::test]
    async fn ast_grep_distinguishes_code_from_strings_and_comments() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("source.ts"),
            "export function count(n: number) { return n + 1; }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("usage.ts"),
            "import { count } from \"./source\";\nconst answer: string = count(41);\nconst notACall = \"count(123)\";\n// count(999)\n",
        )
        .unwrap();

        let res = run_ast_grep(
            dir.path(),
            AstGrepArgs {
                pat: "count($ARG)".to_string(),
                lang: Some("typescript".to_string()),
                path: Some("usage.ts".to_string()),
                glob: None,
                limit: None,
                context: None,
                captures: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let text = res.plain_text();
        assert!(text.contains("usage.ts:2:"), "unexpected output: {text}");
        assert!(text.contains("count(41)"), "unexpected output: {text}");
        assert!(
            !text.contains("count(123)"),
            "string literal matched: {text}"
        );
        assert!(!text.contains("count(999)"), "comment matched: {text}");
    }

    #[tokio::test]
    async fn ast_grep_supports_semicolon_paths_glob_lang_aliases_limit_context_and_gitignore() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("tests")).unwrap();
        fs::create_dir_all(dir.path().join("ignored")).unwrap();

        fs::write(dir.path().join(".gitignore"), "ignored/\n").unwrap();
        fs::write(
            dir.path().join("src/a.ts"),
            "const before = 0;\nconst x = ping(1);\nconst after = 2;\n",
        )
        .unwrap();
        fs::write(dir.path().join("src/skip.js"), "const y = ping(2);\n").unwrap();
        fs::write(dir.path().join("tests/b.ts"), "const z = ping(3);\n").unwrap();
        fs::write(dir.path().join("ignored/c.ts"), "const w = ping(4);\n").unwrap();

        // Semicolon-delimited paths + glob filter + deterministic sorting.
        let res = run_ast_grep(
            dir.path(),
            AstGrepArgs {
                pat: "ping($X)".to_string(),
                lang: None,
                path: Some("src; tests".to_string()),
                glob: Some("*.ts".to_string()),
                limit: None,
                context: None,
                captures: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let text = res.plain_text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "unexpected lines: {text}");
        assert!(lines[0].starts_with("src/a.ts:2:"));
        assert!(lines[0].contains("ping(1)"));
        assert!(lines[1].starts_with("tests/b.ts:1:"));
        assert!(lines[1].contains("ping(3)"));

        // Limit + context lines.
        let limited = run_ast_grep(
            dir.path(),
            AstGrepArgs {
                pat: "ping($X)".to_string(),
                lang: Some("ts".to_string()),
                path: None,
                glob: None,
                limit: Some(1),
                context: Some(1),
                captures: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let limited_text = limited.plain_text();
        assert!(limited_text.contains("src/a.ts:2:"), "{limited_text}");
        assert!(limited_text.contains("const before = 0;"), "{limited_text}");
        assert!(limited_text.contains("const after = 2;"), "{limited_text}");
        assert!(
            limited_text.contains("truncated at limit 1"),
            "{limited_text}"
        );
        assert!(!limited_text.contains("ignored/c.ts"), "{limited_text}");

        // Explicit language override on extensionless file + variadic metavariable.
        fs::write(dir.path().join("snippet"), "def f():\n    call(1, 2, 3)\n").unwrap();
        let py = run_ast_grep(
            dir.path(),
            AstGrepArgs {
                pat: "call($$$ARGS)".to_string(),
                lang: Some("py".to_string()),
                path: Some("snippet".to_string()),
                glob: None,
                limit: None,
                context: None,
                captures: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(py.plain_text().contains("call(1, 2, 3)"));

        // Verify common aliases parse properly.
        assert_eq!(parse_lang("ts").unwrap(), SupportLang::TypeScript);
        assert_eq!(parse_lang("js").unwrap(), SupportLang::JavaScript);
        assert_eq!(parse_lang("py").unwrap(), SupportLang::Python);
        assert_eq!(parse_lang("rs").unwrap(), SupportLang::Rust);
        assert_eq!(parse_lang("sh").unwrap(), SupportLang::Bash);
        assert_eq!(parse_lang("c++").unwrap(), SupportLang::Cpp);
        assert_eq!(parse_lang("cs").unwrap(), SupportLang::CSharp);
    }

    #[tokio::test]
    async fn ast_edit_preview_does_not_write_and_apply_swaps_arguments_safely() {
        let dir = tempdir().unwrap();
        let math_path = dir.path().join("math.ts");
        let main_path = dir.path().join("main.ts");
        let original = "import { sum } from \"./math\";\nconst value = sum(1, 2);\nfunction shadow(sum: number) { return sum; }\nconst example = \"sum(1, 2)\";\n";

        fs::write(dir.path().join("tsconfig.json"), "{}\n").unwrap();
        fs::write(
            &math_path,
            "export function sum(a: number, b: number) { return a + b; }\n",
        )
        .unwrap();
        fs::write(&main_path, original).unwrap();

        // Preview (apply: false) MUST NOT modify disk.
        let preview = run_ast_edit(
            dir.path(),
            AstEditArgs {
                path: ".".to_string(),
                glob: Some("main.ts".to_string()),
                lang: None,
                pat: "sum($A, $B)".to_string(),
                out: "sum($B, $A)".to_string(),
                apply: false,
                diagnostics: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let preview_text = preview.plain_text();
        assert!(
            preview_text.starts_with("Preview (no writes): 1 replacements in 1 files."),
            "unexpected preview: {preview_text}"
        );
        assert!(
            preview_text.contains("main.ts:2:15  \"sum(1, 2)\" → \"sum(2, 1)\""),
            "unexpected preview row: {preview_text}"
        );
        assert_eq!(fs::read_to_string(&main_path).unwrap(), original);

        // Apply (apply: true) rewrites only the AST call, leaving string literal untouched.
        let applied = run_ast_edit(
            dir.path(),
            AstEditArgs {
                path: ".".to_string(),
                glob: Some("main.ts".to_string()),
                lang: None,
                pat: "sum($A, $B)".to_string(),
                out: "sum($B, $A)".to_string(),
                apply: true,
                diagnostics: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let applied_text = applied.plain_text();
        assert!(
            applied_text.starts_with("Applied: 1 replacements in 1 files."),
            "unexpected apply output: {applied_text}"
        );
        assert!(
            applied_text.contains("main.ts: 1"),
            "unexpected apply output: {applied_text}"
        );
        let expected = original.replace("value = sum(1, 2)", "value = sum(2, 1)");
        assert_eq!(fs::read_to_string(&main_path).unwrap(), expected);
    }

    #[tokio::test]
    async fn ast_edit_handles_multiple_same_line_matches_and_empty_replacement() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("multi.ts");
        fs::write(&file, "const total = sum(1, 2) + sum(3, 4);\n").unwrap();

        let applied = run_ast_edit(
            dir.path(),
            AstEditArgs {
                path: "multi.ts".to_string(),
                glob: None,
                lang: None,
                pat: "sum($A, $B)".to_string(),
                out: "sum($B, $A)".to_string(),
                apply: true,
                diagnostics: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(applied
            .plain_text()
            .contains("Applied: 2 replacements in 1 files."));
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "const total = sum(2, 1) + sum(4, 3);\n"
        );

        // Empty replacement template deletes matched statement.
        let logs = dir.path().join("logs.ts");
        fs::write(&logs, "const a = 1;\nconsole.log(a);\nconst b = 2;\n").unwrap();
        let deleted = run_ast_edit(
            dir.path(),
            AstEditArgs {
                path: "logs.ts".to_string(),
                glob: None,
                lang: None,
                pat: "console.log($$$ARGS);".to_string(),
                out: String::new(),
                apply: true,
                diagnostics: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(deleted
            .plain_text()
            .contains("Applied: 1 replacements in 1 files."));
        assert_eq!(
            fs::read_to_string(&logs).unwrap(),
            "const a = 1;\n\nconst b = 2;\n"
        );
    }

    #[tokio::test]
    async fn ast_edit_rejects_parse_errors_without_writing_any_file() {
        let dir = tempdir().unwrap();
        let good = dir.path().join("good.ts");
        let broken = dir.path().join("broken.ts");
        let good_original = "const ok = sum(1, 2);\n";
        let broken_original = "const bad = sum(1, ;\n";

        fs::write(&good, good_original).unwrap();
        fs::write(&broken, broken_original).unwrap();

        let err = run_ast_edit(
            dir.path(),
            AstEditArgs {
                path: ".".to_string(),
                glob: Some("*.ts".to_string()),
                lang: None,
                pat: "sum($A, $B)".to_string(),
                out: "sum($B, $A)".to_string(),
                apply: true,
                diagnostics: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();

        let msg = err.to_string();
        assert!(
            msg.contains("Incomplete rewrite preview; no changes applied."),
            "unexpected error: {msg}"
        );
        assert!(msg.contains("broken.ts"), "unexpected error: {msg}");
        assert_eq!(fs::read_to_string(&good).unwrap(), good_original);
        assert_eq!(fs::read_to_string(&broken).unwrap(), broken_original);
    }

    #[tokio::test]
    async fn ast_edit_enforces_max_replacements_and_respects_cancellation() {
        let dir = tempdir().unwrap();
        let many = dir.path().join("many.ts");
        let mut content = String::new();
        for i in 0..=MAX_REPLACEMENTS {
            content.push_str(&format!("f({i});\n"));
        }
        fs::write(&many, &content).unwrap();

        let err = run_ast_edit(
            dir.path(),
            AstEditArgs {
                path: "many.ts".to_string(),
                glob: None,
                lang: None,
                pat: "f($X)".to_string(),
                out: "g($X)".to_string(),
                apply: true,
                diagnostics: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("reached its limit"), "{err}");
        assert_eq!(fs::read_to_string(&many).unwrap(), content);

        let token = CancellationToken::new();
        token.cancel();
        let grep_err = run_ast_grep(
            dir.path(),
            AstGrepArgs {
                pat: "f($X)".to_string(),
                lang: None,
                path: None,
                glob: None,
                limit: None,
                context: None,
                captures: false,
            },
            token.clone(),
        )
        .await
        .unwrap_err();
        assert!(matches!(grep_err, RebarError::Cancelled(_)));

        let edit_err = run_ast_edit(
            dir.path(),
            AstEditArgs {
                path: "many.ts".to_string(),
                glob: None,
                lang: None,
                pat: "f($X)".to_string(),
                out: "g($X)".to_string(),
                apply: false,
                diagnostics: false,
            },
            token,
        )
        .await
        .unwrap_err();
        assert!(matches!(edit_err, RebarError::Cancelled(_)));
    }

    #[tokio::test]
    async fn ast_grep_large_context_does_not_overflow() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("sample.ts"),
            "const a = 1;\nconst b = count(42);\nconst c = 3;\n",
        )
        .unwrap();

        let res = run_ast_grep(
            dir.path(),
            AstGrepArgs {
                pat: "count($X)".to_string(),
                lang: Some("ts".to_string()),
                path: Some("sample.ts".to_string()),
                glob: None,
                limit: None,
                context: Some(usize::MAX),
                captures: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let text = res.plain_text();
        assert!(text.contains("const a = 1;"), "{text}");
        assert!(text.contains("const b = count(42);"), "{text}");
        assert!(text.contains("const c = 3;"), "{text}");
    }

    #[test]
    fn ast_edit_commit_rolls_back_earlier_files_on_write_failure() {
        let dir = tempdir().unwrap();
        let first_path = dir.path().join("first.ts");
        let unwritable_dir = dir.path().join("as_dir.ts");
        let original = "const v = sum(1, 2);\n";
        fs::write(&first_path, original).unwrap();
        fs::create_dir(&unwritable_dir).unwrap();

        let planned = vec![
            PlannedFileEdit {
                abs_path: first_path.clone(),
                rel_path: "first.ts".to_string(),
                source: original.to_string(),
                edits: vec![PlannedEdit {
                    start: 10,
                    end: 19,
                    start_line: 1,
                    start_col: 11,
                    before: "sum(1, 2)".to_string(),
                    after: "sum(2, 1)".to_string(),
                }],
            },
            PlannedFileEdit {
                abs_path: unwritable_dir,
                rel_path: "as_dir.ts".to_string(),
                source: original.to_string(),
                edits: vec![PlannedEdit {
                    start: 10,
                    end: 19,
                    start_line: 1,
                    start_col: 11,
                    before: "sum(1, 2)".to_string(),
                    after: "sum(2, 1)".to_string(),
                }],
            },
        ];

        let err = commit_planned_edits(&planned, &CancellationToken::new()).unwrap_err();
        assert!(
            err.to_string().contains("rolled back 1 earlier file"),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&first_path).unwrap(), original);
    }

    #[tokio::test]
    async fn ast_grep_detailed_truncates_preview_above_50_and_keeps_complete_items() {
        let dir = tempdir().unwrap();
        for (pkg, file) in [("pkg-a", "a.ts"), ("pkg-b", "b.ts"), ("pkg-c", "c.ts")] {
            fs::create_dir_all(dir.path().join(pkg)).unwrap();
            let mut src = String::new();
            for i in 1..=25 {
                let _ = writeln!(src, "track({i});");
            }
            fs::write(dir.path().join(pkg).join(file), src).unwrap();
        }

        let outcome = run_ast_grep_detailed(
            dir.path(),
            AstGrepArgs {
                pat: "track($X)".to_string(),
                lang: Some("ts".to_string()),
                path: None,
                glob: None,
                limit: None,
                context: None,
                captures: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(outcome.total, 75);
        assert_eq!(outcome.shown, DEFAULT_PREVIEW_ITEMS);
        assert!(outcome.truncated);
        assert!(
            outcome.summary.contains("75 matches"),
            "{}",
            outcome.summary
        );
        assert!(outcome.summary.contains("3 files"), "{}", outcome.summary);

        let items = outcome
            .items
            .as_array()
            .expect("ast_grep items must be a JSON array");
        assert_eq!(items.len(), 75);
        assert_eq!(items[0]["path"], "pkg-a/a.ts");
        assert_eq!(items[0]["line"], 1);
        assert_eq!(items[0]["column"], 1);
        assert_eq!(items[0]["end_line"], 1);
        assert_eq!(items[0]["end_column"], 9);
        assert_eq!(items[0]["text"], "track(1)");

        let count_for = |rel: &str| {
            items
                .iter()
                .filter(|item| item["path"].as_str() == Some(rel))
                .count()
        };
        assert_eq!(count_for("pkg-a/a.ts"), 25);
        assert_eq!(count_for("pkg-b/b.ts"), 25);
        assert_eq!(count_for("pkg-c/c.ts"), 25);

        assert_eq!(outcome.full_text.lines().count(), 75);
        assert!(outcome.full_text.contains("pkg-c/c.ts:25:1: track(25)"));

        let preview = outcome.tool_result.plain_text();
        assert_eq!(preview.lines().count(), DEFAULT_PREVIEW_ITEMS + 1);
        assert!(preview.contains("pkg-a/a.ts:1:1: track(1)"));
        assert!(preview.contains("pkg-b/b.ts:25:1: track(25)"));
        assert!(!preview.contains("pkg-c/c.ts:"));
        assert!(preview.contains("showing 50 of 75 matches"), "{preview}");

        // Zero-match detailed outcome returns empty items array without truncation.
        let empty = run_ast_grep_detailed(
            dir.path(),
            AstGrepArgs {
                pat: "missingCall($X)".to_string(),
                lang: Some("ts".to_string()),
                path: None,
                glob: None,
                limit: None,
                context: None,
                captures: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(empty.total, 0);
        assert_eq!(empty.shown, 0);
        assert!(!empty.truncated);
        assert_eq!(empty.items, serde_json::json!([]));
    }

    #[tokio::test]
    async fn ast_edit_detailed_captures_mutations_and_preview_stored_payload() {
        let dir = tempdir().unwrap();
        let many_path = dir.path().join("many.ts");
        let other_path = dir.path().join("other.ts");

        let mut many_orig = String::new();
        for i in 0..60 {
            let _ = writeln!(many_orig, "oldFn({i});");
        }
        let other_orig = "oldFn(100);\n".to_string();
        fs::write(&many_path, &many_orig).unwrap();
        fs::write(&other_path, &other_orig).unwrap();

        // 1. Preview populates `stored` with all 61 replacements while truncating inline preview to 50.
        let preview = run_ast_edit_detailed(
            dir.path(),
            AstEditArgs {
                path: ".".to_string(),
                glob: Some("*.ts".to_string()),
                lang: None,
                pat: "oldFn($X)".to_string(),
                out: "newFn($X)".to_string(),
                apply: false,
                diagnostics: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(preview.mutations.is_empty());
        assert!(preview.touched_files.is_empty());
        let (summary, total, shown, truncated, full_text, items) = preview
            .stored
            .expect("preview with replacements must populate stored payload");
        assert!(summary.contains("61 replacements"), "{summary}");
        assert_eq!(total, 61);
        assert_eq!(shown, DEFAULT_PREVIEW_ITEMS);
        assert!(truncated);
        assert_eq!(full_text.lines().count(), 62);

        let arr = items.as_array().expect("preview items must be JSON array");
        assert_eq!(arr.len(), 61);
        assert_eq!(arr[0]["path"], "many.ts");
        assert_eq!(arr[0]["line"], 1);
        assert_eq!(arr[0]["column"], 1);
        assert_eq!(arr[0]["before"], "oldFn(0)");
        assert_eq!(arr[0]["after"], "newFn(0)");
        assert_eq!(arr[60]["path"], "other.ts");
        assert_eq!(arr[60]["before"], "oldFn(100)");
        assert_eq!(arr[60]["after"], "newFn(100)");

        let preview_text = preview.tool_result.plain_text();
        assert_eq!(preview_text.lines().count(), DEFAULT_PREVIEW_ITEMS + 2);
        assert!(
            preview_text.contains("showing 50 of 61 planned replacements"),
            "{preview_text}"
        );
        assert_eq!(fs::read_to_string(&many_path).unwrap(), many_orig);
        assert_eq!(fs::read_to_string(&other_path).unwrap(), other_orig);

        // 2. Apply writes files and captures journal mutations (before_bytes + after_hash + touched_files).
        let applied = run_ast_edit_detailed(
            dir.path(),
            AstEditArgs {
                path: ".".to_string(),
                glob: Some("*.ts".to_string()),
                lang: None,
                pat: "oldFn($X)".to_string(),
                out: "newFn($X)".to_string(),
                apply: true,
                diagnostics: true,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(applied.stored.is_none());
        assert_eq!(applied.mutations.len(), 2);
        assert_eq!(applied.touched_files.len(), 2);

        let canon_many = fs::canonicalize(&many_path).unwrap();
        let canon_other = fs::canonicalize(&other_path).unwrap();
        assert_eq!(
            applied.touched_files,
            vec![canon_many.clone(), canon_other.clone()]
        );

        let m_many = &applied.mutations[0];
        assert_eq!(m_many.original_path, canon_many);
        assert!(m_many.new_path.is_none());
        assert!(!m_many.deleted);
        assert_eq!(m_many.before_bytes.as_deref(), Some(many_orig.as_bytes()));
        assert_eq!(
            m_many.after_hash.as_deref(),
            Some(sha256_hex(&fs::read(&canon_many).unwrap()).as_str())
        );
        #[cfg(unix)]
        assert!(m_many.before_mode.is_some());

        let m_other = &applied.mutations[1];
        assert_eq!(m_other.original_path, canon_other);
        assert!(m_other.new_path.is_none());
        assert!(!m_other.deleted);
        assert_eq!(m_other.before_bytes.as_deref(), Some(other_orig.as_bytes()));
        assert_eq!(
            m_other.after_hash.as_deref(),
            Some(sha256_hex(&fs::read(&canon_other).unwrap()).as_str())
        );
        #[cfg(unix)]
        assert!(m_other.before_mode.is_some());

        // Verify mutations integrate cleanly with EditJournal undo.
        let journal = crate::journal::EditJournal::new();
        let tx_id = journal
            .record("ast_edit", "rewrite oldFn -> newFn", applied.mutations)
            .expect("mutations should be recorded");
        assert_eq!(tx_id, "tx_1");
        journal
            .undo(dir.path(), &crate::journal::UndoArgs::default())
            .unwrap();
        assert_eq!(fs::read_to_string(&many_path).unwrap(), many_orig);
        assert_eq!(fs::read_to_string(&other_path).unwrap(), other_orig);

        // 3. AstEditArgs accepts omitted, null, and boolean `diagnostics` / `apply`.
        let parsed_default: AstEditArgs =
            serde_json::from_str(r#"{"path":"a.ts","pat":"f($X)","out":"g($X)"}"#).unwrap();
        assert!(!parsed_default.apply);
        assert!(!parsed_default.diagnostics);

        let parsed_null: AstEditArgs = serde_json::from_str(
            r#"{"path":"a.ts","pat":"f($X)","out":"g($X)","apply":null,"diagnostics":null}"#,
        )
        .unwrap();
        assert!(!parsed_null.apply);
        assert!(!parsed_null.diagnostics);

        let parsed_true: AstEditArgs = serde_json::from_str(
            r#"{"path":"a.ts","pat":"f($X)","out":"g($X)","apply":true,"diagnostics":true}"#,
        )
        .unwrap();
        assert!(parsed_true.apply);
        assert!(parsed_true.diagnostics);
    }
}
