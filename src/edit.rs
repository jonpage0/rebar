//! Snapshot-tagged file reads (`snapshot_read`) and structural/hashline edits (`block_edit`).
//!
//! Tracks per-workspace content snapshots (`[relpath#4HEX]`), seen-line provenance,
//! and persistent cut/paste registers (`""` anonymous and `@name` named registers).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use ast_grep_core::Language;
use ast_grep_language::{LanguageExt, SupportLang};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::journal::{sha256_hex, FileMutation};
use crate::types::{DevkitError, DevkitResult, ToolResult};

/// Default maximum lines returned by an unconstrained `snapshot_read`.
const DEFAULT_READ_LIMIT: usize = 800;

/// Maximum preview lines shown per modified hunk in `block_edit` output.
const MAX_HUNK_PREVIEW_LINES: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEnding {
    Lf,
    Crlf,
}

impl LineEnding {
    fn as_str(self) -> &'static str {
        match self {
            LineEnding::Lf => "\n",
            LineEnding::Crlf => "\r\n",
        }
    }
}

#[derive(Debug, Clone)]
struct FileSnapshot {
    tag: String,
    lines: Vec<String>,
    line_ending: LineEnding,
    trailing_newline: bool,
    seen_lines: HashSet<usize>,
}

#[derive(Debug, Default)]
struct EditStoreInner {
    snapshots: HashMap<PathBuf, FileSnapshot>,
    registers: HashMap<String, String>,
}

/// Per-workspace snapshot and register store for `snapshot_read` and `block_edit`.
#[derive(Debug, Default)]
pub struct EditStore {
    inner: Mutex<EditStoreInner>,
}

impl EditStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn record_read_snapshot(
        &self,
        canonical_path: PathBuf,
        parsed: &ParsedFile,
        shown_lines: &[usize],
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match inner.snapshots.get_mut(&canonical_path) {
            Some(existing)
                if existing.tag == parsed.tag
                    && existing.lines == parsed.lines
                    && existing.trailing_newline == parsed.trailing_newline =>
            {
                existing.seen_lines.extend(shown_lines.iter().copied());
            }
            _ => {
                let mut seen_lines = HashSet::with_capacity(shown_lines.len());
                seen_lines.extend(shown_lines.iter().copied());
                inner.snapshots.insert(
                    canonical_path,
                    FileSnapshot {
                        tag: parsed.tag.clone(),
                        lines: parsed.lines.clone(),
                        line_ending: parsed.line_ending,
                        trailing_newline: parsed.trailing_newline,
                        seen_lines,
                    },
                );
            }
        }
    }

    fn get_snapshot(&self, canonical_path: &Path) -> Option<FileSnapshot> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.snapshots.get(canonical_path).cloned()
    }

    fn clone_registers(&self) -> HashMap<String, String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.registers.clone()
    }

    /// Remove cached snapshots matching `paths` (by verbatim, lexical, or canonicalized path)
    /// so externally modified or undone files require a fresh `snapshot_read` before editing.
    pub fn invalidate_paths(&self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let mut candidates: HashSet<PathBuf> = HashSet::with_capacity(paths.len() * 2);
        for path in paths {
            candidates.insert(path.clone());
            let lex = normalize_lexical_path(path);
            candidates.insert(lex.clone());
            if let Ok(canon) = std::fs::canonicalize(path) {
                candidates.insert(canon);
            }
            let ancestor_canon = canonicalize_with_existing_ancestor(&lex);
            candidates.insert(ancestor_canon);
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for candidate in &candidates {
            inner.snapshots.remove(candidate);
        }
    }

    fn commit_updates(&self, updates: Vec<StoreUpdate>, registers: HashMap<String, String>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for update in updates {
            match update {
                StoreUpdate::Put { path, snapshot } => {
                    inner.snapshots.insert(path, snapshot);
                }
                StoreUpdate::Remove { path } => {
                    inner.snapshots.remove(&path);
                }
                StoreUpdate::Move {
                    old_path,
                    new_path,
                    snapshot,
                } => {
                    inner.snapshots.remove(&old_path);
                    inner.snapshots.insert(new_path, snapshot);
                }
            }
        }
        inner.registers = registers;
    }
}

enum StoreUpdate {
    Put {
        path: PathBuf,
        snapshot: FileSnapshot,
    },
    Remove {
        path: PathBuf,
    },
    Move {
        old_path: PathBuf,
        new_path: PathBuf,
        snapshot: FileSnapshot,
    },
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

/// Arguments for the `snapshot_read` tool (excluding `workspace` and `root`, handled by `src/mcp.rs`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    /// File path (relative to workspace or absolute), optionally with `:N`, `:N-M`,
    /// `:N+K`, `:N-`, `:-N`, comma-separated multi-ranges, and/or `:raw`.
    pub path: String,
    /// Optional 1-based starting line number.
    #[serde(default)]
    pub offset: Option<usize>,
    /// Optional maximum number of lines to return.
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Arguments for the `block_edit` tool (excluding `workspace`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EditArgs {
    /// Multi-file hashline/block patch document starting with `[path#TAG]` headers.
    pub input: String,
    /// When `true`, collect post-edit LSP diagnostics on touched files after applying edits.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub diagnostics: bool,
}

/// Detailed outcome returned by [`run_edit_detailed`], carrying committed file mutations
/// for the transactional undo journal and paths of existing files touched by the edit.
#[derive(Debug, Clone)]
pub struct BlockEditOutcome {
    pub tool_result: ToolResult,
    pub mutations: Vec<FileMutation>,
    pub touched_files: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
struct ParsedFile {
    tag: String,
    lines: Vec<String>,
    line_ending: LineEnding,
    trailing_newline: bool,
}

impl ParsedFile {
    fn from_content(content: &str) -> Self {
        let line_ending = if content.contains("\r\n") {
            LineEnding::Crlf
        } else {
            LineEnding::Lf
        };
        let normalized = if line_ending == LineEnding::Crlf {
            content.replace("\r\n", "\n")
        } else {
            content.to_string()
        };
        let tag = compute_tag(&normalized);
        let (lines, trailing_newline) = split_normalized_lines(&normalized);
        Self {
            tag,
            lines,
            line_ending,
            trailing_newline,
        }
    }
}

fn compute_tag(normalized: &str) -> String {
    let digest = Sha256::digest(normalized.as_bytes());
    format!("{:02X}{:02X}", digest[0], digest[1])
}

fn split_normalized_lines(normalized: &str) -> (Vec<String>, bool) {
    if normalized.is_empty() {
        return (Vec::new(), false);
    }
    if let Some(stripped) = normalized.strip_suffix('\n') {
        let lines = stripped.split('\n').map(str::to_string).collect();
        (lines, true)
    } else {
        let lines = normalized.split('\n').map(str::to_string).collect();
        (lines, false)
    }
}

fn render_file_content(
    lines: &[String],
    line_ending: LineEnding,
    trailing_newline: bool,
) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let sep = line_ending.as_str();
    let mut out = lines.join(sep);
    if trailing_newline {
        out.push_str(sep);
    }
    out
}

fn render_normalized(lines: &[String], trailing_newline: bool) -> String {
    render_file_content(lines, LineEnding::Lf, trailing_newline)
}

fn resolve_candidate_path(cwd: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

fn canonicalize_with_existing_ancestor(lex: &Path) -> PathBuf {
    let mut tail: Vec<OsString> = Vec::new();
    let mut cur = lex;
    loop {
        if let Ok(canon) = std::fs::canonicalize(cur) {
            let mut resolved = canon;
            for seg in tail.into_iter().rev() {
                resolved.push(seg);
            }
            return resolved;
        }
        let Some(name) = cur.file_name() else {
            return lex.to_path_buf();
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return lex.to_path_buf();
        };
        cur = parent;
    }
}

fn normalize_destination_path(canonical_cwd: &Path, raw: &str) -> PathBuf {
    let lex = normalize_lexical_path(&resolve_candidate_path(canonical_cwd, raw));
    canonicalize_with_existing_ancestor(&lex)
}

fn canonicalize_cwd(cwd: &Path) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

fn format_display_path(canonical_cwd: &Path, canonical_file: &Path) -> String {
    if let Ok(rel) = canonical_file.strip_prefix(canonical_cwd) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    canonical_file.to_string_lossy().replace('\\', "/")
}

async fn read_utf8_file(path: &Path, display: &str) -> DevkitResult<String> {
    let meta = tokio::fs::metadata(path).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            DevkitError::NotFound(format!("File not found: '{display}'."))
        } else {
            DevkitError::Io(err)
        }
    })?;
    if meta.is_dir() {
        return Err(DevkitError::InvalidInput(format!(
            "Path '{display}' is a directory, not a file."
        )));
    }
    let bytes = tokio::fs::read(path).await?;
    if bytes.contains(&0) {
        return Err(DevkitError::InvalidInput(format!(
            "File '{display}' appears to be binary (contains NUL bytes)."
        )));
    }
    String::from_utf8(bytes).map_err(|_| {
        DevkitError::InvalidInput(format!("File '{display}' is not valid UTF-8 text."))
    })
}

// ============================================================================
// Selector parsing for `run_read`
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
enum RangeSpec {
    Single(usize),
    Inclusive(usize, usize),
    Count(usize, usize),
    FromEof(usize),
    Tail(usize),
}

#[derive(Debug, Clone)]
struct ParsedPathSelector {
    file_path: String,
    ranges: Option<Vec<RangeSpec>>,
    raw: bool,
}

fn looks_like_range_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b','))
        && seg.bytes().any(|b| b.is_ascii_digit())
}

fn parse_range_list(seg: &str) -> DevkitResult<Vec<RangeSpec>> {
    let mut specs = Vec::new();
    for part in seg.split(',') {
        if part.is_empty() {
            return Err(DevkitError::InvalidInput(format!(
                "Invalid empty range component in selector ':{seg}'."
            )));
        }
        if let Some(tail_str) = part.strip_prefix('-') {
            let n = parse_positive_usize(tail_str, part)?;
            specs.push(RangeSpec::Tail(n));
        } else if let Some((start_str, count_str)) = part.split_once('+') {
            let start = parse_positive_usize(start_str, part)?;
            let count = parse_positive_usize(count_str, part)?;
            specs.push(RangeSpec::Count(start, count));
        } else if let Some((start_str, end_str)) = part.split_once('-') {
            let start = parse_positive_usize(start_str, part)?;
            if end_str.is_empty() {
                specs.push(RangeSpec::FromEof(start));
            } else {
                let end = parse_positive_usize(end_str, part)?;
                if end < start {
                    return Err(DevkitError::InvalidInput(format!(
                        "Invalid line range '{part}': end line {end} is less than start line {start}."
                    )));
                }
                specs.push(RangeSpec::Inclusive(start, end));
            }
        } else {
            let line = parse_positive_usize(part, part)?;
            specs.push(RangeSpec::Single(line));
        }
    }
    Ok(specs)
}

fn parse_positive_usize(token: &str, context: &str) -> DevkitResult<usize> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
        return Err(DevkitError::InvalidInput(format!(
            "Invalid line number '{token}' in '{context}'."
        )));
    }
    let val = token.parse::<usize>().map_err(|_| {
        DevkitError::InvalidInput(format!("Line number out of range in '{context}'."))
    })?;
    if val == 0 {
        return Err(DevkitError::InvalidInput(format!(
            "Line numbers and counts must be >= 1 in '{context}'."
        )));
    }
    Ok(val)
}

fn parse_path_selector(cwd: &Path, spec: &str) -> DevkitResult<ParsedPathSelector> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(DevkitError::InvalidInput(
            "path must be non-empty.".to_string(),
        ));
    }

    // If the verbatim path exists on disk (e.g. a filename containing ':'), treat it literally.
    if resolve_candidate_path(cwd, trimmed).is_file() {
        return Ok(ParsedPathSelector {
            file_path: trimmed.to_string(),
            ranges: None,
            raw: false,
        });
    }

    let mut base = trimmed;
    let mut raw = false;
    let mut ranges: Option<Vec<RangeSpec>> = None;

    // Peel up to two trailing `:raw` / `:<ranges>` suffixes from the right.
    for _ in 0..2 {
        let Some(colon_idx) = base.rfind(':') else {
            break;
        };
        // Avoid peeling a Windows drive prefix like `C:` at index 1.
        if colon_idx == 1 && base.as_bytes()[0].is_ascii_alphabetic() {
            break;
        }
        let suffix = &base[colon_idx + 1..];
        let prefix = &base[..colon_idx];
        if prefix.is_empty() {
            break;
        }

        if suffix.eq_ignore_ascii_case("raw") && !raw {
            raw = true;
            base = prefix;
        } else if ranges.is_none() && looks_like_range_segment(suffix) {
            ranges = Some(parse_range_list(suffix)?);
            base = prefix;
        } else {
            break;
        }
    }

    Ok(ParsedPathSelector {
        file_path: base.to_string(),
        ranges,
        raw,
    })
}

fn resolve_ranges(specs: &[RangeSpec], total_lines: usize) -> DevkitResult<Vec<(usize, usize)>> {
    if total_lines == 0 {
        for spec in specs {
            match spec {
                RangeSpec::Tail(_) => {}
                RangeSpec::Single(n)
                | RangeSpec::Inclusive(n, _)
                | RangeSpec::Count(n, _)
                | RangeSpec::FromEof(n) => {
                    return Err(DevkitError::InvalidInput(format!(
                        "Line {n} is out of range: file is empty (0 lines)."
                    )));
                }
            }
        }
        return Ok(Vec::new());
    }

    let mut resolved = Vec::with_capacity(specs.len());
    for spec in specs {
        let (start, end) = match *spec {
            RangeSpec::Single(n) => {
                if n > total_lines {
                    return Err(DevkitError::InvalidInput(format!(
                        "Line {n} exceeds file length ({total_lines} lines)."
                    )));
                }
                (n, n)
            }
            RangeSpec::Inclusive(n, m) => {
                if n > total_lines {
                    return Err(DevkitError::InvalidInput(format!(
                        "Start line {n} exceeds file length ({total_lines} lines)."
                    )));
                }
                (n, m.min(total_lines))
            }
            RangeSpec::Count(n, k) => {
                if n > total_lines {
                    return Err(DevkitError::InvalidInput(format!(
                        "Start line {n} exceeds file length ({total_lines} lines)."
                    )));
                }
                let end = n.saturating_add(k - 1).min(total_lines);
                (n, end)
            }
            RangeSpec::FromEof(n) => {
                if n > total_lines {
                    return Err(DevkitError::InvalidInput(format!(
                        "Start line {n} exceeds file length ({total_lines} lines)."
                    )));
                }
                (n, total_lines)
            }
            RangeSpec::Tail(n) => {
                let start = if n >= total_lines {
                    1
                } else {
                    total_lines - n + 1
                };
                (start, total_lines)
            }
        };
        resolved.push((start, end));
    }

    // Sort and merge overlapping or adjacent intervals so output is ordered and duplicate-free.
    resolved.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(resolved.len());
    for (start, end) in resolved {
        if let Some(last) = merged.last_mut() {
            if start <= last.1.saturating_add(1) {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    Ok(merged)
}

/// Read a file under `cwd`.
///
/// - For non-raw reads (`path`, `path:N`, `path:N-M`, `path:N+K`, `path:N-`, `path:-N`,
///   comma-separated multi-ranges), emits a `[<rel_path>#<4-HEX>]` snapshot tag header +
///   numbered lines and records the snapshot & seen lines in `store`.
/// - For `:raw` reads (`path:raw`, `path:START-END:raw`, `path:raw:START-END`), emits
///   verbatim lines without a header or line numbers and does NOT mark lines seen.
pub async fn run_read(
    cwd: &Path,
    store: &EditStore,
    args: ReadArgs,
    cancel: CancellationToken,
) -> DevkitResult<ToolResult> {
    if args.path.trim().is_empty() {
        return Err(DevkitError::InvalidInput(
            "path must be non-empty.".to_string(),
        ));
    }
    if cancel.is_cancelled() {
        return Err(DevkitError::Cancelled("read cancelled.".to_string()));
    }

    let selector = parse_path_selector(cwd, &args.path)?;
    if selector.ranges.is_some() && (args.offset.is_some() || args.limit.is_some()) {
        return Err(DevkitError::InvalidInput(
            "Cannot combine an inline path range selector with offset/limit arguments.".to_string(),
        ));
    }
    if args.offset == Some(0) {
        return Err(DevkitError::InvalidInput(
            "offset must be >= 1 (1-based line number).".to_string(),
        ));
    }
    if args.limit == Some(0) {
        return Err(DevkitError::InvalidInput(
            "limit must be >= 1.".to_string(),
        ));
    }

    let candidate = resolve_candidate_path(cwd, &selector.file_path);
    let content = read_utf8_file(&candidate, &selector.file_path).await?;
    if cancel.is_cancelled() {
        return Err(DevkitError::Cancelled("read cancelled.".to_string()));
    }

    let canonical_file = tokio::fs::canonicalize(&candidate).await?;
    let canonical_cwd = canonicalize_cwd(cwd);
    let display_path = format_display_path(&canonical_cwd, &canonical_file);

    let parsed = ParsedFile::from_content(&content);
    let total_lines = parsed.lines.len();

    let mut truncated_note: Option<String> = None;
    let ranges: Vec<(usize, usize)> = if let Some(ref specs) = selector.ranges {
        resolve_ranges(specs, total_lines)?
    } else if total_lines == 0 {
        if let Some(offset) = args.offset {
            if offset > 1 {
                return Err(DevkitError::InvalidInput(format!(
                    "Start line {offset} exceeds file length (0 lines)."
                )));
            }
        }
        Vec::new()
    } else {
        let start = args.offset.unwrap_or(1);
        if start > total_lines {
            return Err(DevkitError::InvalidInput(format!(
                "Start line {start} exceeds file length ({total_lines} lines)."
            )));
        }
        let limit = args.limit.unwrap_or(DEFAULT_READ_LIMIT);
        let end = start.saturating_add(limit - 1).min(total_lines);
        if end < total_lines {
            let remaining = total_lines - end;
            let next_start = end + 1;
            let next_end = next_start.saturating_add(limit - 1).min(total_lines);
            truncated_note = Some(format!(
                "... ({remaining} more lines; showing {start}-{end} of {total_lines}, read `{display_path}:{next_start}-{next_end}` to continue)"
            ));
        }
        vec![(start, end)]
    };

    if selector.raw {
        let mut raw_lines = Vec::new();
        for (start, end) in &ranges {
            for line_no in *start..=*end {
                raw_lines.push(parsed.lines[line_no - 1].as_str());
            }
        }
        return Ok(ToolResult::text(raw_lines.join("\n")));
    }

    let mut shown_lines = Vec::new();
    let mut out_lines = Vec::new();
    out_lines.push(format!("[{}#{}]", display_path, parsed.tag));

    for (idx, (start, end)) in ranges.iter().enumerate() {
        if idx > 0 {
            out_lines.push("...".to_string());
        }
        for line_no in *start..=*end {
            shown_lines.push(line_no);
            out_lines.push(format!("{line_no}:{}", parsed.lines[line_no - 1]));
        }
    }

    if let Some(note) = truncated_note {
        out_lines.push(note);
    }

    store.record_read_snapshot(canonical_file, &parsed, &shown_lines);
    Ok(ToolResult::text(out_lines.join("\n")))
}

// ============================================================================
// Patch document AST & parser for `run_edit`
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
enum LineRef {
    Number(usize),
    Eof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PutTarget {
    Range(usize, usize),
    Block(usize),
    BeforeLine(LineRef),
    AfterLine(LineRef),
    AfterBlock(usize),
    BeforeBlock(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CutTarget {
    Range(usize, usize),
    Block(usize),
}

#[derive(Debug, Clone)]
enum EditOp {
    PutInline {
        target: PutTarget,
        body: Vec<String>,
    },
    PutRegister {
        target: PutTarget,
        register: String,
    },
    Cut {
        target: CutTarget,
        register: String,
    },
    Rem,
    Mv {
        dest: String,
    },
}

#[derive(Debug, Clone)]
struct FileSection {
    path: String,
    tag: String,
    ops: Vec<EditOp>,
}

fn parse_section_header(trimmed: &str) -> Option<DevkitResult<(String, String)>> {
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return None;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let Some(hash_idx) = inner.rfind('#') else {
        return Some(Err(DevkitError::InvalidInput(format!(
            "Invalid file header '{trimmed}': expected [path#4HEX] with a 4-character hex snapshot tag."
        ))));
    };
    let path = inner[..hash_idx].trim();
    let tag = inner[hash_idx + 1..].trim();
    if path.is_empty() {
        return Some(Err(DevkitError::InvalidInput(format!(
            "Invalid file header '{trimmed}': missing file path before '#'."
        ))));
    }
    if tag.len() != 4 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(Err(DevkitError::InvalidInput(format!(
            "Invalid snapshot tag '#{tag}' in header '{trimmed}': expected 4 hex characters."
        ))));
    }
    Some(Ok((path.to_string(), tag.to_ascii_uppercase())))
}

fn parse_register_name(token: &str) -> DevkitResult<String> {
    let Some(name) = token.strip_prefix('@') else {
        return Err(DevkitError::InvalidInput(format!(
            "Expected register name starting with '@', got '{token}'."
        )));
    };
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(DevkitError::InvalidInput(format!(
            "Invalid register name '{token}': use @[A-Za-z0-9_-]+."
        )));
    }
    Ok(name.to_string())
}

fn parse_line_ref(token: &str, context: &str) -> DevkitResult<LineRef> {
    if token == "$" {
        Ok(LineRef::Eof)
    } else {
        Ok(LineRef::Number(parse_positive_usize(token, context)?))
    }
}

fn parse_put_target(token: &str) -> DevkitResult<PutTarget> {
    if let Some(rest) = token.strip_prefix('<') {
        if let Some(block_str) = rest.strip_suffix('*') {
            return Ok(PutTarget::BeforeBlock(parse_positive_usize(
                block_str, token,
            )?));
        }
        return Ok(PutTarget::BeforeLine(parse_line_ref(rest, token)?));
    }
    if let Some(rest) = token.strip_prefix('>') {
        if let Some(block_str) = rest.strip_suffix('*') {
            return Ok(PutTarget::AfterBlock(parse_positive_usize(
                block_str, token,
            )?));
        }
        return Ok(PutTarget::AfterLine(parse_line_ref(rest, token)?));
    }
    if let Some(block_str) = token.strip_suffix('*') {
        return Ok(PutTarget::Block(parse_positive_usize(block_str, token)?));
    }
    if let Some((start_str, end_str)) = token.split_once(".=") {
        let start = parse_positive_usize(start_str, token)?;
        let end = parse_positive_usize(end_str, token)?;
        if end < start {
            return Err(DevkitError::InvalidInput(format!(
                "Invalid line range '{token}': end line {end} is less than start line {start}."
            )));
        }
        return Ok(PutTarget::Range(start, end));
    }
    let single = parse_positive_usize(token, token)?;
    Ok(PutTarget::Range(single, single))
}

fn parse_cut_target(token: &str) -> DevkitResult<CutTarget> {
    if let Some(block_str) = token.strip_suffix('*') {
        return Ok(CutTarget::Block(parse_positive_usize(block_str, token)?));
    }
    if let Some((start_str, end_str)) = token.split_once(".=") {
        let start = parse_positive_usize(start_str, token)?;
        let end = parse_positive_usize(end_str, token)?;
        if end < start {
            return Err(DevkitError::InvalidInput(format!(
                "Invalid line range '{token}': end line {end} is less than start line {start}."
            )));
        }
        return Ok(CutTarget::Range(start, end));
    }
    let single = parse_positive_usize(token, token)?;
    Ok(CutTarget::Range(single, single))
}

fn parse_mv_destination(rest: &str) -> DevkitResult<String> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return Err(DevkitError::InvalidInput(
            "MV requires a destination path.".to_string(),
        ));
    }
    if let Some(inner) = trimmed.strip_prefix('"') {
        let Some(body) = inner.strip_suffix('"') else {
            return Err(DevkitError::InvalidInput(format!(
                "Unterminated double-quoted destination in 'MV {trimmed}'."
            )));
        };
        let mut out = String::with_capacity(body.len());
        let mut chars = body.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some(escaped) => out.push(escaped),
                    None => {
                        return Err(DevkitError::InvalidInput(format!(
                            "Dangling escape in 'MV {trimmed}'."
                        )));
                    }
                }
            } else {
                out.push(ch);
            }
        }
        if out.trim().is_empty() {
            return Err(DevkitError::InvalidInput(
                "MV destination path must be non-empty.".to_string(),
            ));
        }
        return Ok(out);
    }
    if let Some(inner) = trimmed.strip_prefix('\'') {
        let Some(body) = inner.strip_suffix('\'') else {
            return Err(DevkitError::InvalidInput(format!(
                "Unterminated single-quoted destination in 'MV {trimmed}'."
            )));
        };
        if body.trim().is_empty() {
            return Err(DevkitError::InvalidInput(
                "MV destination path must be non-empty.".to_string(),
            ));
        }
        return Ok(body.to_string());
    }
    if trimmed.contains(char::is_whitespace) {
        return Err(DevkitError::InvalidInput(format!(
            "MV destination with spaces must be quoted: MV \"{trimmed}\"."
        )));
    }
    Ok(trimmed.to_string())
}

fn parse_patch_document(input: &str) -> DevkitResult<Vec<FileSection>> {
    let normalized = input.replace("\r\n", "\n");
    let raw_lines: Vec<&str> = normalized.split('\n').collect();
    let mut sections: Vec<FileSection> = Vec::new();
    let mut idx = 0;

    while idx < raw_lines.len() {
        let raw_line = raw_lines[idx];
        let trimmed = raw_line.trim();
        let line_no = idx + 1;

        if trimmed.is_empty() {
            idx += 1;
            continue;
        }

        if let Some(header_res) = parse_section_header(trimmed) {
            let (path, tag) = header_res?;
            sections.push(FileSection {
                path,
                tag,
                ops: Vec::new(),
            });
            idx += 1;
            continue;
        }

        let Some(current) = sections.last_mut() else {
            return Err(DevkitError::InvalidInput(format!(
                "Edit command on line {line_no} appeared before any [path#TAG] file header."
            )));
        };

        if raw_line.starts_with('+') {
            return Err(DevkitError::InvalidInput(format!(
                "Unexpected '+' body line on line {line_no} without a preceding 'PUT ...:' command."
            )));
        }

        if trimmed == "REM" {
            current.ops.push(EditOp::Rem);
            idx += 1;
            continue;
        }

        if let Some(rest) = trimmed
            .strip_prefix("MV ")
            .or_else(|| trimmed.strip_prefix("MV\t"))
        {
            let dest = parse_mv_destination(rest)?;
            current.ops.push(EditOp::Mv { dest });
            idx += 1;
            continue;
        }
        if trimmed == "MV" {
            return Err(DevkitError::InvalidInput(format!(
                "MV on line {line_no} requires a destination path."
            )));
        }

        if let Some(rest) = trimmed
            .strip_prefix("CUT ")
            .or_else(|| trimmed.strip_prefix("CUT\t"))
        {
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            if tokens.is_empty() || tokens.len() > 2 {
                return Err(DevkitError::InvalidInput(format!(
                    "Invalid CUT command on line {line_no}: '{trimmed}'."
                )));
            }
            let target = parse_cut_target(tokens[0])?;
            let register = if tokens.len() == 2 {
                parse_register_name(tokens[1])?
            } else {
                String::new()
            };
            current.ops.push(EditOp::Cut { target, register });
            idx += 1;
            continue;
        }

        if let Some(rest) = trimmed
            .strip_prefix("PUT ")
            .or_else(|| trimmed.strip_prefix("PUT\t"))
        {
            let rest = rest.trim();
            if let Some(target_part) = rest.strip_suffix(':') {
                let target_str = target_part.trim();
                if target_str.is_empty() || target_str.contains(char::is_whitespace) {
                    return Err(DevkitError::InvalidInput(format!(
                        "Invalid PUT target on line {line_no}: '{trimmed}'."
                    )));
                }
                let target = parse_put_target(target_str)?;
                idx += 1;
                let mut body = Vec::new();
                while idx < raw_lines.len() {
                    if let Some(content_line) = raw_lines[idx].strip_prefix('+') {
                        body.push(content_line.to_string());
                        idx += 1;
                    } else {
                        break;
                    }
                }
                if body.is_empty()
                    && matches!(
                        target,
                        PutTarget::BeforeLine(_)
                            | PutTarget::AfterLine(_)
                            | PutTarget::AfterBlock(_)
                            | PutTarget::BeforeBlock(_)
                    )
                {
                    return Err(DevkitError::InvalidInput(format!(
                        "Insert command '{trimmed}' on line {line_no} has no '+' body lines."
                    )));
                }
                current.ops.push(EditOp::PutInline { target, body });
                continue;
            } else {
                let tokens: Vec<&str> = rest.split_whitespace().collect();
                if tokens.is_empty() || tokens.len() > 2 {
                    return Err(DevkitError::InvalidInput(format!(
                        "Invalid PUT command on line {line_no}: '{trimmed}'. Add ':' for inline '+' body lines or use 'PUT <target> [@register]'."
                    )));
                }
                let target = parse_put_target(tokens[0])?;
                let register = if tokens.len() == 2 {
                    parse_register_name(tokens[1])?
                } else {
                    String::new()
                };
                current.ops.push(EditOp::PutRegister { target, register });
                idx += 1;
                continue;
            }
        }

        return Err(DevkitError::InvalidInput(format!(
            "Unrecognized edit command on line {line_no}: '{trimmed}'. Body lines after 'PUT ...:' must begin with '+'."
        )));
    }

    if sections.is_empty() {
        return Err(DevkitError::InvalidInput(
            "Edit payload contains no [path#TAG] file sections.".to_string(),
        ));
    }

    for section in &sections {
        if section.ops.is_empty() {
            return Err(DevkitError::InvalidInput(format!(
                "File section '[{}#{}]' contains no edit operations.",
                section.path, section.tag
            )));
        }
    }

    Ok(sections)
}

// ============================================================================
// Structural block resolution (`N*`)
// ============================================================================

fn resolve_structural_block(
    path: &Path,
    lines: &[String],
    start_line: usize,
) -> DevkitResult<usize> {
    if start_line == 0 || start_line > lines.len() {
        return Err(DevkitError::InvalidInput(format!(
            "Block start line {start_line} is out of range (file has {} lines).",
            lines.len()
        )));
    }

    // 1. Markdown ATX headings (and fenced blocks) take precedence before ast-grep.
    if is_markdown_path(path) {
        return resolve_markdown_block(lines, start_line);
    }

    // 2. Source languages supported by `ast-grep-language`.
    if let Some(lang) = <SupportLang as Language>::from_path(path) {
        return resolve_ast_block(lang, lines, start_line);
    }

    // 3. Fallback: brace-delimited / indent-delimited / section blocks.
    resolve_fallback_block(lines, start_line)
}

fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
        .unwrap_or(false)
}

fn parse_fence_marker(line: &str) -> Option<(u8, usize)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let ch = bytes[i];
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let start = i;
    while i < bytes.len() && bytes[i] == ch {
        i += 1;
    }
    let len = i - start;
    if len < 3 {
        return None;
    }
    // Backtick info strings cannot contain backticks per CommonMark.
    if ch == b'`' && bytes[i..].contains(&b'`') {
        return None;
    }
    Some((ch, len))
}

fn is_closing_fence(line: &str, fence_char: u8, min_len: usize) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i] == fence_char {
        i += 1;
    }
    let count = i - start;
    count >= min_len && bytes[i..].iter().all(|b| *b == b' ' || *b == b'\t')
}

fn parse_atx_heading_level(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i] == b'#' {
        i += 1;
    }
    let level = i - start;
    if !(1..=6).contains(&level) {
        return None;
    }
    if i == bytes.len() || bytes[i] == b' ' || bytes[i] == b'\t' {
        Some(level)
    } else {
        None
    }
}

fn resolve_markdown_block(lines: &[String], start_line: usize) -> DevkitResult<usize> {
    // Track fenced code blocks from line 1 up to start_line so `# comments` inside code blocks
    // are not mistaken for Markdown headings.
    let mut active_fence: Option<(u8, usize)> = None;
    for line in &lines[..start_line - 1] {
        if let Some((fc, flen)) = active_fence {
            if is_closing_fence(line, fc, flen) {
                active_fence = None;
            }
        } else if let Some(fence) = parse_fence_marker(line) {
            active_fence = Some(fence);
        }
    }

    if active_fence.is_some() {
        return Err(DevkitError::InvalidInput(format!(
            "Line {start_line} is inside a Markdown fenced code block, not a heading start."
        )));
    }

    let target_line = &lines[start_line - 1];
    if let Some(level) = parse_atx_heading_level(target_line) {
        let mut fence: Option<(u8, usize)> = None;
        for (idx, line) in lines.iter().enumerate().skip(start_line) {
            if let Some((fc, flen)) = fence {
                if is_closing_fence(line, fc, flen) {
                    fence = None;
                }
                continue;
            }
            if let Some(new_fence) = parse_fence_marker(line) {
                fence = Some(new_fence);
                continue;
            }
            if let Some(other_level) = parse_atx_heading_level(line) {
                if other_level <= level {
                    // `idx` is 0-based of the next heading, which equals the 1-based previous line.
                    return Ok(idx);
                }
            }
        }
        return Ok(lines.len());
    }

    // Also allow targeting a fenced code block starting at `start_line`.
    if let Some((fc, flen)) = parse_fence_marker(target_line) {
        for (idx, line) in lines.iter().enumerate().skip(start_line) {
            if is_closing_fence(line, fc, flen) {
                return Ok(idx + 1);
            }
        }
        return Err(DevkitError::InvalidInput(format!(
            "Unclosed Markdown fenced code block starting at line {start_line}."
        )));
    }

    Err(DevkitError::InvalidInput(format!(
        "Line {start_line} in Markdown file does not start an ATX heading (#..######) or fenced block; use PUT {start_line}.={start_line}: for a single line."
    )))
}

fn compute_line_starts(source: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (idx, b) in source.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn byte_to_line_1(line_starts: &[usize], byte_offset: usize) -> usize {
    match line_starts.binary_search(&byte_offset) {
        Ok(idx) => idx + 1,
        Err(insert_idx) => insert_idx,
    }
}

fn range_to_lines_1(
    source: &str,
    line_starts: &[usize],
    range: std::ops::Range<usize>,
) -> Option<(usize, usize)> {
    if range.end <= range.start || range.end > source.len() {
        return None;
    }
    let bytes = source.as_bytes();
    let mut eff_end = range.end;
    while eff_end > range.start && matches!(bytes[eff_end - 1], b'\n' | b'\r') {
        eff_end -= 1;
    }
    if eff_end <= range.start {
        return None;
    }
    let start_line = byte_to_line_1(line_starts, range.start);
    let end_line = byte_to_line_1(line_starts, eff_end - 1);
    Some((start_line, end_line))
}

fn is_transparent_container_kind(kind: &str, node_text: &str) -> bool {
    if matches!(
        kind,
        "program"
            | "source_file"
            | "module"
            | "translation_unit"
            | "compilation_unit"
            | "chunk"
            | "document"
            | "stream"
            | "fragment"
            | "body_statement"
            | "statement_list"
            | "block_mapping"
            | "block_sequence"
            | "block_node"
    ) {
        return true;
    }
    // Python/Lua `block` is an indentation container without `{`, whereas Rust/Go `block` starts with `{`.
    if kind == "block" && !node_text.trim_start().starts_with('{') {
        return true;
    }
    false
}

fn is_attribute_or_decorator_kind(kind: &str) -> bool {
    matches!(
        kind,
        "attribute_item"
            | "inner_attribute_item"
            | "attribute"
            | "decorator"
            | "annotation"
            | "marker_annotation"
            | "modifiers"
    )
}

fn is_comment_kind(kind: &str) -> bool {
    matches!(kind, "comment" | "line_comment" | "block_comment")
}

fn resolve_ast_block(
    lang: SupportLang,
    lines: &[String],
    start_line: usize,
) -> DevkitResult<usize> {
    let source = lines.join("\n");
    let line_starts = compute_line_starts(&source);
    let grep = LanguageExt::ast_grep(&lang, &source);
    let root = grep.root();

    let mut best_multiline_end: Option<usize> = None;
    let mut attribute_extended_end: Option<usize> = None;

    for node in root.dfs() {
        if node.parent().is_none() || !node.is_named() {
            continue;
        }
        let range = node.range();
        let Some((node_start, node_end)) = range_to_lines_1(&source, &line_starts, range.clone())
        else {
            continue;
        };
        if node_start != start_line {
            continue;
        }
        let kind = node.kind();
        let node_text = &source[range.clone()];
        if is_transparent_container_kind(kind.as_ref(), node_text) {
            continue;
        }

        // If the target line starts on a standalone attribute/decorator sibling (e.g. Rust
        // `#[derive(...)]` or TS class-method `@decorator`), walk forward across consecutive
        // attributes/doc-comments to the attached declaration sibling.
        if is_attribute_or_decorator_kind(kind.as_ref()) {
            if let Some(parent) = node.parent() {
                let mut found_self = false;
                for sib in parent.children() {
                    if !sib.is_named() {
                        continue;
                    }
                    let sib_range = sib.range();
                    if !found_self {
                        if sib_range == range {
                            found_self = true;
                        }
                        continue;
                    }
                    let sib_kind = sib.kind();
                    if is_attribute_or_decorator_kind(sib_kind.as_ref())
                        || is_comment_kind(sib_kind.as_ref())
                    {
                        continue;
                    }
                    if let Some((_, sib_end)) = range_to_lines_1(&source, &line_starts, sib_range) {
                        if sib_end > start_line {
                            attribute_extended_end =
                                Some(attribute_extended_end.map_or(sib_end, |prev| prev.max(sib_end)));
                        }
                    }
                    break;
                }
            }
            if node_end > start_line && best_multiline_end.is_none() {
                best_multiline_end = Some(node_end);
            }
            continue;
        }

        if node_end > start_line {
            // DFS visits ancestors before descendants, so keeping the outermost (largest)
            // non-root non-container multi-line node starting on `start_line` captures full
            // `export_statement`, `decorated_definition`, `function_item`, `class_declaration`, etc.
            best_multiline_end =
                Some(best_multiline_end.map_or(node_end, |prev| prev.max(node_end)));
        }
    }

    let resolved_end = match (attribute_extended_end, best_multiline_end) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    if let Some(end) = resolved_end {
        return Ok(end);
    }

    Err(DevkitError::InvalidInput(format!(
        "Line {start_line} does not start a multi-line structural block; use PUT {start_line}.={start_line}: for a single line."
    )))
}

fn line_indent_width(line: &str) -> usize {
    let mut width = 0;
    for b in line.bytes() {
        match b {
            b' ' => width += 1,
            b'\t' => width += 4,
            _ => break,
        }
    }
    width
}

fn count_brace_delta(line: &str) -> (bool, isize) {
    let mut saw_open = false;
    let mut delta: isize = 0;
    let mut in_quote: Option<u8> = None;
    let mut escaped = false;

    for b in line.bytes() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                in_quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = Some(b),
            b'{' => {
                saw_open = true;
                delta += 1;
            }
            b'}' => delta -= 1,
            _ => {}
        }
    }
    (saw_open, delta)
}

fn resolve_fallback_block(lines: &[String], start_line: usize) -> DevkitResult<usize> {
    let idx = start_line - 1;
    let first = &lines[idx];
    if first.trim().is_empty() {
        return Err(DevkitError::InvalidInput(format!(
            "Line {start_line} is blank and does not start a structural block."
        )));
    }

    // 1. Brace-delimited multi-line block.
    let (saw_open, mut balance) = count_brace_delta(first);
    if saw_open && balance > 0 {
        for (j, line) in lines.iter().enumerate().skip(idx + 1) {
            let (_, d) = count_brace_delta(line);
            balance += d;
            if balance <= 0 {
                return Ok(j + 1);
            }
        }
        return Err(DevkitError::InvalidInput(format!(
            "Unclosed brace block starting at line {start_line}."
        )));
    }

    // 2. Indentation-delimited multi-line block.
    let base_indent = line_indent_width(first);
    let mut last_indented: Option<usize> = None;
    for (j, line) in lines.iter().enumerate().skip(idx + 1) {
        if line.trim().is_empty() {
            continue;
        }
        if line_indent_width(line) > base_indent {
            last_indented = Some(j);
        } else {
            break;
        }
    }
    if let Some(end_idx) = last_indented {
        return Ok(end_idx + 1);
    }

    // 3. INI/TOML `[section]` header block.
    let trimmed = first.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 3 {
        let mut last_body = idx;
        for (j, line) in lines.iter().enumerate().skip(idx + 1) {
            let t = line.trim();
            if t.starts_with('[') && t.ends_with(']') && t.len() >= 3 {
                break;
            }
            if !t.is_empty() {
                last_body = j;
            }
        }
        if last_body > idx {
            return Ok(last_body + 1);
        }
    }

    Err(DevkitError::InvalidInput(format!(
        "Line {start_line} does not start a multi-line structural block; use PUT {start_line}.={start_line}: for a single line."
    )))
}

// ============================================================================
// Validation, planning, and execution for `run_edit`
// ============================================================================

#[derive(Debug, Clone)]
struct ReplaceSpan {
    start: usize, // 1-based inclusive
    end: usize,   // 1-based inclusive
    replacement: Vec<String>,
}

#[derive(Debug, Clone)]
struct GapInsert {
    gap: usize, // 0..=total_lines
    op_order: usize,
    lines: Vec<String>,
}

#[derive(Debug)]
enum PlannedSectionAction {
    Modify {
        canonical_src: PathBuf,
        display_src: String,
        original_bytes: Vec<u8>,
        before_mode: Option<u32>,
        move_dest: Option<PathBuf>,
        new_lines: Vec<String>,
        new_tag: String,
        line_ending: LineEnding,
        trailing_newline: bool,
        new_seen_lines: HashSet<usize>,
        hunk_summaries: Vec<HunkOutput>,
        cut_notes: Vec<String>,
    },
    Remove {
        canonical_src: PathBuf,
        display_src: String,
        original_bytes: Vec<u8>,
        before_mode: Option<u32>,
        cut_notes: Vec<String>,
    },
}

enum RollbackEntry {
    RestoreFile {
        path: PathBuf,
        original_bytes: Vec<u8>,
    },
    UndoMove {
        src: PathBuf,
        dest: PathBuf,
        original_bytes: Vec<u8>,
    },
}

#[derive(Debug)]
struct HunkOutput {
    new_start: usize, // 1-based
    new_end: usize,   // 1-based inclusive
}

fn ensure_lines_seen(
    snap: &FileSnapshot,
    display_path: &str,
    start: usize,
    end: usize,
) -> DevkitResult<()> {
    let unseen: Vec<usize> = (start..=end)
        .filter(|line_no| !snap.seen_lines.contains(line_no))
        .collect();
    if unseen.is_empty() {
        return Ok(());
    }
    Err(DevkitError::InvalidInput(format!(
        "Cannot modify unseen lines in '{}': line(s) {} were not read in snapshot #{}. Read those lines with snapshot_read first.",
        display_path,
        format_compact_line_list(&unseen),
        snap.tag
    )))
}

fn format_compact_line_list(lines: &[usize]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    let mut range_start = lines[0];
    let mut prev = lines[0];
    for &n in &lines[1..] {
        if n == prev + 1 {
            prev = n;
        } else {
            if range_start == prev {
                parts.push(range_start.to_string());
            } else {
                parts.push(format!("{range_start}-{prev}"));
            }
            range_start = n;
            prev = n;
        }
    }
    if range_start == prev {
        parts.push(range_start.to_string());
    } else {
        parts.push(format!("{range_start}-{prev}"));
    }
    parts.join(", ")
}

fn format_register_label(reg: &str) -> String {
    if reg.is_empty() {
        "anonymous register".to_string()
    } else {
        format!("@{reg}")
    }
}

fn apply_hunks(
    orig_lines: &[String],
    orig_seen: &HashSet<usize>,
    mut spans: Vec<ReplaceSpan>,
    mut inserts: Vec<GapInsert>,
) -> DevkitResult<(Vec<String>, HashSet<usize>, Vec<HunkOutput>)> {
    let total = orig_lines.len();

    // Sort spans and reject overlaps.
    spans.sort_by_key(|s| (s.start, s.end));
    for pair in spans.windows(2) {
        if pair[0].end >= pair[1].start {
            return Err(DevkitError::InvalidInput(format!(
                "Overlapping edit hunks: lines {}-{} overlap with {}-{}.",
                pair[0].start, pair[0].end, pair[1].start, pair[1].end
            )));
        }
    }

    // Reject gap inserts that fall strictly inside a replaced/cut span.
    for ins in &inserts {
        for span in &spans {
            if ins.gap >= span.start && ins.gap < span.end {
                return Err(DevkitError::InvalidInput(format!(
                    "Overlapping edit hunk: insert at gap {} falls inside replaced/cut range {}-{}.",
                    ins.gap, span.start, span.end
                )));
            }
        }
    }

    // Group inserts by gap position, preserving document order within the same gap.
    inserts.sort_by_key(|i| (i.gap, i.op_order));
    let mut inserts_by_gap: BTreeMap<usize, Vec<Vec<String>>> = BTreeMap::new();
    for ins in inserts {
        inserts_by_gap.entry(ins.gap).or_default().push(ins.lines);
    }

    let mut new_lines: Vec<String> = Vec::with_capacity(total);
    let mut new_seen: HashSet<usize> = HashSet::new();
    let mut hunks: Vec<HunkOutput> = Vec::new();

    let mut span_idx = 0;
    let mut line_idx = 0; // 0-based index into orig_lines

    while line_idx < total {
        if let Some(gap_batches) = inserts_by_gap.remove(&line_idx) {
            let start_new = new_lines.len() + 1;
            for batch in gap_batches {
                for line in batch {
                    new_lines.push(line);
                    new_seen.insert(new_lines.len());
                }
            }
            if new_lines.len() >= start_new {
                hunks.push(HunkOutput {
                    new_start: start_new,
                    new_end: new_lines.len(),
                });
            }
        }

        let line_1 = line_idx + 1;
        if span_idx < spans.len() && spans[span_idx].start == line_1 {
            let span = &spans[span_idx];
            let start_new = new_lines.len() + 1;
            for line in &span.replacement {
                new_lines.push(line.clone());
                new_seen.insert(new_lines.len());
            }
            if !span.replacement.is_empty() {
                hunks.push(HunkOutput {
                    new_start: start_new,
                    new_end: new_lines.len(),
                });
            }
            line_idx = span.end; // advance past inclusive 1-based end
            span_idx += 1;
        } else {
            new_lines.push(orig_lines[line_idx].clone());
            if orig_seen.contains(&line_1) {
                new_seen.insert(new_lines.len());
            }
            line_idx += 1;
        }
    }

    // Emit any remaining inserts at EOF (`gap == total`).
    if let Some(gap_batches) = inserts_by_gap.remove(&total) {
        let start_new = new_lines.len() + 1;
        for batch in gap_batches {
            for line in batch {
                new_lines.push(line);
                new_seen.insert(new_lines.len());
            }
        }
        if new_lines.len() >= start_new {
            hunks.push(HunkOutput {
                new_start: start_new,
                new_end: new_lines.len(),
            });
        }
    }

    Ok((new_lines, new_seen, hunks))
}

fn format_modified_section(
    display_path: &str,
    new_tag: &str,
    moved_from: Option<&str>,
    new_lines: &[String],
    hunks: &[HunkOutput],
    cut_notes: &[String],
) -> String {
    let mut out = Vec::new();
    if let Some(old_path) = moved_from {
        out.push(format!("[{display_path}#{new_tag}] (moved from {old_path})"));
    } else {
        out.push(format!("[{display_path}#{new_tag}]"));
    }

    for note in cut_notes {
        out.push(note.clone());
    }

    if !hunks.is_empty() {
        let mut ranges: Vec<(usize, usize)> = hunks
            .iter()
            .filter(|h| h.new_end >= h.new_start && h.new_start >= 1)
            .map(|h| (h.new_start, h.new_end.min(new_lines.len())))
            .collect();
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (s, e) in ranges {
            if let Some(last) = merged.last_mut() {
                if s <= last.1 + 1 {
                    last.1 = last.1.max(e);
                    continue;
                }
            }
            merged.push((s, e));
        }
        for (idx, (s, e)) in merged.iter().enumerate() {
            if idx > 0 {
                out.push("...".to_string());
            }
            let count = e - s + 1;
            if count <= MAX_HUNK_PREVIEW_LINES {
                for line_no in *s..=*e {
                    out.push(format!("{line_no}:{}", new_lines[line_no - 1]));
                }
            } else {
                let head = MAX_HUNK_PREVIEW_LINES / 2;
                let tail = MAX_HUNK_PREVIEW_LINES - head;
                for line_no in *s..(*s + head) {
                    out.push(format!("{line_no}:{}", new_lines[line_no - 1]));
                }
                out.push(format!(
                    "... ({} lines omitted)",
                    count - MAX_HUNK_PREVIEW_LINES
                ));
                for line_no in (*e - tail + 1)..=*e {
                    out.push(format!("{line_no}:{}", new_lines[line_no - 1]));
                }
            }
        }
    } else if cut_notes.is_empty() && moved_from.is_none() {
        out.push(format!("({} lines)", new_lines.len()));
    }

    out.join("\n")
}

async fn write_new_destination(src: &Path, dest: &Path, content: &[u8]) -> DevkitResult<()> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await?;
        }
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .await?;
    if let Err(err) = file.write_all(content).await {
        drop(file);
        let _ = tokio::fs::remove_file(dest).await;
        return Err(DevkitError::Io(err));
    }
    if let Err(err) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(dest).await;
        return Err(DevkitError::Io(err));
    }
    drop(file);
    if let Ok(meta) = tokio::fs::metadata(src).await {
        let _ = tokio::fs::set_permissions(dest, meta.permissions()).await;
    }
    Ok(())
}

async fn rollback_mutations(entries: Vec<RollbackEntry>) {
    for entry in entries.into_iter().rev() {
        match entry {
            RollbackEntry::RestoreFile {
                path,
                original_bytes,
            } => {
                let _ = tokio::fs::write(&path, &original_bytes).await;
            }
            RollbackEntry::UndoMove {
                src,
                dest,
                original_bytes,
            } => {
                let _ = tokio::fs::write(&src, &original_bytes).await;
                let _ = tokio::fs::remove_file(&dest).await;
            }
        }
    }
}

#[cfg(unix)]
fn read_unix_mode(meta: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode())
}

#[cfg(not(unix))]
fn read_unix_mode(_meta: &std::fs::Metadata) -> Option<u32> {
    None
}

/// Apply snapshot-verified hashline and structural block edits under `cwd`, returning
/// committed [`FileMutation`] records for transactional undo and touched file paths.
///
/// Validates ALL sections, tags against current disk contents, seen-line provenance,
/// block boundaries, register availability, overlaps, and `REM`/`MV` constraints
/// BEFORE mutating any file on disk.
pub async fn run_edit_detailed(
    cwd: &Path,
    store: &EditStore,
    args: EditArgs,
    cancel: CancellationToken,
) -> DevkitResult<BlockEditOutcome> {
    if args.input.trim().is_empty() {
        return Err(DevkitError::InvalidInput(
            "input must be non-empty.".to_string(),
        ));
    }
    if cancel.is_cancelled() {
        return Err(DevkitError::Cancelled("edit cancelled.".to_string()));
    }

    let sections = parse_patch_document(&args.input)?;
    let canonical_cwd = canonicalize_cwd(cwd);
    let mut sim_registers = store.clone_registers();
    let mut seen_section_paths: HashSet<PathBuf> = HashSet::new();
    let mut planned_move_dests: HashSet<PathBuf> = HashSet::new();
    let mut planned_actions: Vec<PlannedSectionAction> = Vec::with_capacity(sections.len());

    // Phase 1: Validate every file section against disk + store without mutating anything.
    for section in sections {
        if cancel.is_cancelled() {
            return Err(DevkitError::Cancelled("edit cancelled.".to_string()));
        }

        let candidate = resolve_candidate_path(cwd, &section.path);
        let disk_content = read_utf8_file(&candidate, &section.path).await?;
        let canonical_file = tokio::fs::canonicalize(&candidate).await?;
        let before_mode = tokio::fs::metadata(&canonical_file)
            .await
            .ok()
            .as_ref()
            .and_then(read_unix_mode);
        let display_path = format_display_path(&canonical_cwd, &canonical_file);

        if !seen_section_paths.insert(canonical_file.clone()) {
            return Err(DevkitError::InvalidInput(format!(
                "Duplicate file section for '{display_path}' in the same edit payload; combine operations into one section."
            )));
        }

        let disk_parsed = ParsedFile::from_content(&disk_content);
        if disk_parsed.tag != section.tag {
            return Err(DevkitError::StaleSnapshot(format!(
                "File '{display_path}' has changed on disk since snapshot #{} (current tag is #{}); snapshot is stale — please re-read with snapshot_read before editing.",
                section.tag, disk_parsed.tag
            )));
        }

        let Some(snap) = store.get_snapshot(&canonical_file) else {
            return Err(DevkitError::InvalidInput(format!(
                "No snapshot recorded for '{display_path}#{}'. Run snapshot_read (without :raw) before editing.",
                section.tag
            )));
        };
        if snap.tag != section.tag
            || snap.lines != disk_parsed.lines
            || snap.trailing_newline != disk_parsed.trailing_newline
        {
            return Err(DevkitError::StaleSnapshot(format!(
                "File '{display_path}' has changed since snapshot #{} (snapshot is stale); please re-read with snapshot_read before editing.",
                section.tag
            )));
        }

        let orig_lines = &snap.lines;
        let total = orig_lines.len();
        let mut spans: Vec<ReplaceSpan> = Vec::new();
        let mut inserts: Vec<GapInsert> = Vec::new();
        let mut cut_notes: Vec<String> = Vec::new();
        let mut has_rem = false;
        let mut has_put = false;
        let mut move_dest: Option<PathBuf> = None;

        for (op_order, op) in section.ops.into_iter().enumerate() {
            match op {
                EditOp::Rem => {
                    if has_rem {
                        return Err(DevkitError::InvalidInput(format!(
                            "Duplicate REM command in '{display_path}'."
                        )));
                    }
                    has_rem = true;
                }
                EditOp::Mv { dest } => {
                    if move_dest.is_some() {
                        return Err(DevkitError::InvalidInput(format!(
                            "Duplicate MV command in '{display_path}'."
                        )));
                    }
                    let dest_path = normalize_destination_path(&canonical_cwd, &dest);
                    if dest_path.exists() {
                        let dest_canon = tokio::fs::canonicalize(&dest_path).await?;
                        if dest_canon != canonical_file {
                            if dest_path.is_dir() {
                                return Err(DevkitError::InvalidInput(format!(
                                    "MV destination '{dest}' is an existing directory; specify the full destination file path."
                                )));
                            }
                            return Err(DevkitError::InvalidInput(format!(
                                "MV destination '{dest}' already exists."
                            )));
                        }
                    }
                    if !planned_move_dests.insert(dest_path.clone()) {
                        return Err(DevkitError::InvalidInput(format!(
                            "Duplicate MV destination '{dest}' in the same edit payload."
                        )));
                    }
                    move_dest = Some(dest_path);
                }
                EditOp::Cut { target, register } => {
                    let (start, end) = match target {
                        CutTarget::Range(s, e) => {
                            if e > total {
                                return Err(DevkitError::InvalidInput(format!(
                                    "CUT range {s}.={e} exceeds '{display_path}' length ({total} lines)."
                                )));
                            }
                            (s, e)
                        }
                        CutTarget::Block(s) => {
                            let e = resolve_structural_block(&canonical_file, orig_lines, s)?;
                            (s, e)
                        }
                    };
                    ensure_lines_seen(&snap, &display_path, start, end)?;
                    let captured = orig_lines[start - 1..end].join("\n");
                    sim_registers.insert(register.clone(), captured);
                    cut_notes.push(format!(
                        "(cut lines {start}-{end} -> {})",
                        format_register_label(&register)
                    ));
                    spans.push(ReplaceSpan {
                        start,
                        end,
                        replacement: Vec::new(),
                    });
                }
                EditOp::PutInline { target, body } => {
                    has_put = true;
                    plan_put_op(
                        &canonical_file,
                        &display_path,
                        orig_lines,
                        &snap,
                        target,
                        body,
                        op_order,
                        &mut spans,
                        &mut inserts,
                    )?;
                }
                EditOp::PutRegister { target, register } => {
                    has_put = true;
                    let Some(reg_text) = sim_registers.get(&register) else {
                        return Err(DevkitError::InvalidInput(format!(
                            "Register {} is empty/unset; CUT into it before pasting into '{display_path}'.",
                            format_register_label(&register)
                        )));
                    };
                    let body: Vec<String> = reg_text.split('\n').map(str::to_string).collect();
                    plan_put_op(
                        &canonical_file,
                        &display_path,
                        orig_lines,
                        &snap,
                        target,
                        body,
                        op_order,
                        &mut spans,
                        &mut inserts,
                    )?;
                }
            }
        }

        if has_rem && (has_put || move_dest.is_some()) {
            return Err(DevkitError::InvalidInput(format!(
                "Cannot combine REM with PUT or MV in '{display_path}'."
            )));
        }

        if has_rem {
            // Still validate that any CUT ops in the section didn't overlap each other.
            let _ = apply_hunks(orig_lines, &snap.seen_lines, spans, inserts)?;
            planned_actions.push(PlannedSectionAction::Remove {
                canonical_src: canonical_file,
                display_src: display_path,
                original_bytes: disk_content.into_bytes(),
                before_mode,
                cut_notes,
            });
            continue;
        }

        let (new_lines, new_seen_lines, hunk_summaries) =
            apply_hunks(orig_lines, &snap.seen_lines, spans, inserts)?;

        let orig_was_empty = orig_lines.is_empty();
        let trailing_newline = if new_lines.is_empty() {
            false
        } else if orig_was_empty {
            true
        } else {
            snap.trailing_newline
        };

        let new_normalized = render_normalized(&new_lines, trailing_newline);
        let new_tag = compute_tag(&new_normalized);

        planned_actions.push(PlannedSectionAction::Modify {
            canonical_src: canonical_file,
            display_src: display_path,
            original_bytes: disk_content.into_bytes(),
            before_mode,
            move_dest,
            new_lines,
            new_tag,
            line_ending: snap.line_ending,
            trailing_newline,
            new_seen_lines,
            hunk_summaries,
            cut_notes,
        });
    }

    if cancel.is_cancelled() {
        return Err(DevkitError::Cancelled("edit cancelled.".to_string()));
    }

    // Phase 2: Execute validated filesystem mutations with best-effort rollback on failure.
    let mut rollback_log: Vec<RollbackEntry> = Vec::with_capacity(planned_actions.len());
    let mut store_updates: Vec<StoreUpdate> = Vec::with_capacity(planned_actions.len());
    let mut output_sections: Vec<String> = Vec::with_capacity(planned_actions.len());
    let mut mutations: Vec<FileMutation> = Vec::with_capacity(planned_actions.len());
    let mut touched_files: Vec<PathBuf> = Vec::with_capacity(planned_actions.len());

    for action in planned_actions {
        match action {
            PlannedSectionAction::Remove {
                canonical_src,
                display_src,
                original_bytes,
                before_mode,
                cut_notes,
            } => {
                if let Err(err) = tokio::fs::remove_file(&canonical_src).await {
                    rollback_mutations(rollback_log).await;
                    return Err(DevkitError::Io(err));
                }
                rollback_log.push(RollbackEntry::RestoreFile {
                    path: canonical_src.clone(),
                    original_bytes: original_bytes.clone(),
                });
                mutations.push(FileMutation {
                    original_path: canonical_src.clone(),
                    new_path: None,
                    before_bytes: Some(original_bytes),
                    before_mode,
                    after_hash: None,
                    deleted: true,
                });
                store_updates.push(StoreUpdate::Remove {
                    path: canonical_src,
                });
                let mut lines = vec![format!("Removed {display_src}")];
                lines.extend(cut_notes);
                output_sections.push(lines.join("\n"));
            }
            PlannedSectionAction::Modify {
                canonical_src,
                display_src,
                original_bytes,
                before_mode,
                move_dest,
                new_lines,
                new_tag,
                line_ending,
                trailing_newline,
                new_seen_lines,
                hunk_summaries,
                cut_notes,
            } => {
                let rendered = render_file_content(&new_lines, line_ending, trailing_newline);
                let snapshot = FileSnapshot {
                    tag: new_tag.clone(),
                    lines: new_lines.clone(),
                    line_ending,
                    trailing_newline,
                    seen_lines: new_seen_lines,
                };

                if let Some(dest_path) = move_dest {
                    let is_same = tokio::fs::canonicalize(&dest_path)
                        .await
                        .map(|c| c == canonical_src)
                        .unwrap_or(false);
                    if is_same {
                        if let Err(err) = tokio::fs::write(&canonical_src, rendered.as_bytes()).await
                        {
                            let _ = tokio::fs::write(&canonical_src, &original_bytes).await;
                            rollback_mutations(rollback_log).await;
                            return Err(DevkitError::Io(err));
                        }
                        rollback_log.push(RollbackEntry::RestoreFile {
                            path: canonical_src.clone(),
                            original_bytes: original_bytes.clone(),
                        });
                        mutations.push(FileMutation {
                            original_path: canonical_src.clone(),
                            new_path: None,
                            before_bytes: Some(original_bytes),
                            before_mode,
                            after_hash: Some(sha256_hex(rendered.as_bytes())),
                            deleted: false,
                        });
                        touched_files.push(canonical_src.clone());
                        store_updates.push(StoreUpdate::Put {
                            path: canonical_src,
                            snapshot,
                        });
                        output_sections.push(format_modified_section(
                            &display_src,
                            &new_tag,
                            Some(&display_src),
                            &new_lines,
                            &hunk_summaries,
                            &cut_notes,
                        ));
                    } else {
                        // Write new destination before removing source so `canonical_src` is
                        // untouched if creating/writing `dest_path` fails.
                        if let Err(err) =
                            write_new_destination(&canonical_src, &dest_path, rendered.as_bytes())
                                .await
                        {
                            rollback_mutations(rollback_log).await;
                            return Err(err);
                        }
                        if let Err(err) = tokio::fs::remove_file(&canonical_src).await {
                            let _ = tokio::fs::remove_file(&dest_path).await;
                            rollback_mutations(rollback_log).await;
                            return Err(DevkitError::Io(err));
                        }
                        let canonical_dest = match tokio::fs::canonicalize(&dest_path).await {
                            Ok(c) => c,
                            Err(err) => {
                                rollback_log.push(RollbackEntry::UndoMove {
                                    src: canonical_src,
                                    dest: dest_path,
                                    original_bytes,
                                });
                                rollback_mutations(rollback_log).await;
                                return Err(DevkitError::Io(err));
                            }
                        };
                        rollback_log.push(RollbackEntry::UndoMove {
                            src: canonical_src.clone(),
                            dest: canonical_dest.clone(),
                            original_bytes: original_bytes.clone(),
                        });
                        mutations.push(FileMutation {
                            original_path: canonical_src.clone(),
                            new_path: Some(canonical_dest.clone()),
                            before_bytes: Some(original_bytes),
                            before_mode,
                            after_hash: Some(sha256_hex(rendered.as_bytes())),
                            deleted: false,
                        });
                        touched_files.push(canonical_dest.clone());
                        let final_display = format_display_path(&canonical_cwd, &canonical_dest);
                        store_updates.push(StoreUpdate::Move {
                            old_path: canonical_src,
                            new_path: canonical_dest,
                            snapshot,
                        });
                        output_sections.push(format_modified_section(
                            &final_display,
                            &new_tag,
                            Some(&display_src),
                            &new_lines,
                            &hunk_summaries,
                            &cut_notes,
                        ));
                    }
                } else {
                    if let Err(err) = tokio::fs::write(&canonical_src, rendered.as_bytes()).await {
                        let _ = tokio::fs::write(&canonical_src, &original_bytes).await;
                        rollback_mutations(rollback_log).await;
                        return Err(DevkitError::Io(err));
                    }
                    rollback_log.push(RollbackEntry::RestoreFile {
                        path: canonical_src.clone(),
                        original_bytes: original_bytes.clone(),
                    });
                    mutations.push(FileMutation {
                        original_path: canonical_src.clone(),
                        new_path: None,
                        before_bytes: Some(original_bytes),
                        before_mode,
                        after_hash: Some(sha256_hex(rendered.as_bytes())),
                        deleted: false,
                    });
                    touched_files.push(canonical_src.clone());
                    store_updates.push(StoreUpdate::Put {
                        path: canonical_src,
                        snapshot,
                    });
                    output_sections.push(format_modified_section(
                        &display_src,
                        &new_tag,
                        None,
                        &new_lines,
                        &hunk_summaries,
                        &cut_notes,
                    ));
                }
            }
        }
    }

    store.commit_updates(store_updates, sim_registers);
    Ok(BlockEditOutcome {
        tool_result: ToolResult::text(output_sections.join("\n\n")),
        mutations,
        touched_files,
    })
}

/// Apply snapshot-verified hashline and structural block edits under `cwd`.
///
/// Validates ALL sections, tags against current disk contents, seen-line provenance,
/// block boundaries, register availability, overlaps, and `REM`/`MV` constraints
/// BEFORE mutating any file on disk.
pub async fn run_edit(
    cwd: &Path,
    store: &EditStore,
    args: EditArgs,
    cancel: CancellationToken,
) -> DevkitResult<ToolResult> {
    run_edit_detailed(cwd, store, args, cancel)
        .await
        .map(|outcome| outcome.tool_result)
}

#[allow(clippy::too_many_arguments)]
fn plan_put_op(
    canonical_file: &Path,
    display_path: &str,
    orig_lines: &[String],
    snap: &FileSnapshot,
    target: PutTarget,
    body: Vec<String>,
    op_order: usize,
    spans: &mut Vec<ReplaceSpan>,
    inserts: &mut Vec<GapInsert>,
) -> DevkitResult<()> {
    let total = orig_lines.len();
    match target {
        PutTarget::Range(start, end) => {
            if end > total {
                return Err(DevkitError::InvalidInput(format!(
                    "PUT range {start}.={end} exceeds '{display_path}' length ({total} lines)."
                )));
            }
            ensure_lines_seen(snap, display_path, start, end)?;
            spans.push(ReplaceSpan {
                start,
                end,
                replacement: body,
            });
        }
        PutTarget::Block(start) => {
            let end = resolve_structural_block(canonical_file, orig_lines, start)?;
            ensure_lines_seen(snap, display_path, start, end)?;
            spans.push(ReplaceSpan {
                start,
                end,
                replacement: body,
            });
        }
        PutTarget::BeforeLine(LineRef::Number(1)) => {
            // `<1` (start of file) is permitted on any snapshot-read file (including empty files).
            inserts.push(GapInsert {
                gap: 0,
                op_order,
                lines: body,
            });
        }
        PutTarget::BeforeLine(LineRef::Number(n)) => {
            if n > total {
                return Err(DevkitError::InvalidInput(format!(
                    "PUT <{n} exceeds '{display_path}' length ({total} lines)."
                )));
            }
            ensure_lines_seen(snap, display_path, n, n)?;
            inserts.push(GapInsert {
                gap: n - 1,
                op_order,
                lines: body,
            });
        }
        PutTarget::BeforeLine(LineRef::Eof) => {
            if total == 0 {
                inserts.push(GapInsert {
                    gap: 0,
                    op_order,
                    lines: body,
                });
            } else {
                ensure_lines_seen(snap, display_path, total, total)?;
                inserts.push(GapInsert {
                    gap: total - 1,
                    op_order,
                    lines: body,
                });
            }
        }
        PutTarget::AfterLine(LineRef::Eof) => {
            // `>$` (end of file) is permitted on any snapshot-read file (including empty files).
            inserts.push(GapInsert {
                gap: total,
                op_order,
                lines: body,
            });
        }
        PutTarget::AfterLine(LineRef::Number(n)) => {
            if n > total {
                return Err(DevkitError::InvalidInput(format!(
                    "PUT >{n} exceeds '{display_path}' length ({total} lines)."
                )));
            }
            ensure_lines_seen(snap, display_path, n, n)?;
            inserts.push(GapInsert {
                gap: n,
                op_order,
                lines: body,
            });
        }
        PutTarget::AfterBlock(start) => {
            ensure_lines_seen(snap, display_path, start, start)?;
            let end = resolve_structural_block(canonical_file, orig_lines, start)?;
            inserts.push(GapInsert {
                gap: end,
                op_order,
                lines: body,
            });
        }
        PutTarget::BeforeBlock(start) => {
            ensure_lines_seen(snap, display_path, start, start)?;
            let _end = resolve_structural_block(canonical_file, orig_lines, start)?;
            inserts.push(GapInsert {
                gap: start - 1,
                op_order,
                lines: body,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract_header(output: &str) -> String {
        output
            .lines()
            .next()
            .expect("read output must have header line")
            .to_string()
    }

    async fn read_ok(cwd: &Path, store: &EditStore, path: &str) -> String {
        run_read(
            cwd,
            store,
            ReadArgs {
                path: path.to_string(),
                offset: None,
                limit: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("run_read should succeed")
        .plain_text()
    }

    async fn edit_ok(cwd: &Path, store: &EditStore, input: &str) -> String {
        run_edit(
            cwd,
            store,
            EditArgs {
                input: input.to_string(),
                diagnostics: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("run_edit should succeed")
        .plain_text()
    }

    async fn edit_err(cwd: &Path, store: &EditStore, input: &str) -> DevkitError {
        run_edit(
            cwd,
            store,
            EditArgs {
                input: input.to_string(),
                diagnostics: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("run_edit should fail")
    }

    #[test]
    fn edit_store_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<EditStore>();
    }

    #[tokio::test]
    async fn snapshot_read_ranges_tail_multirange_truncation_and_raw() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.txt");
        let content: String = (1..=10).map(|i| format!("line {i}\n")).collect();
        tokio::fs::write(&file, &content).await.unwrap();

        let store = EditStore::new();

        // Single line :3
        let out = read_ok(dir.path(), &store, "sample.txt:3").await;
        let header = extract_header(&out);
        assert!(header.starts_with("[sample.txt#") && header.ends_with(']') && header.len() == 17);
        assert_eq!(out, format!("{header}\n3:line 3"));

        // Inclusive range :2-4
        let out = read_ok(dir.path(), &store, "sample.txt:2-4").await;
        assert_eq!(out, format!("{header}\n2:line 2\n3:line 3\n4:line 4"));

        // Offset+count :5+3 -> lines 5, 6, 7
        let out = read_ok(dir.path(), &store, "sample.txt:5+3").await;
        assert_eq!(out, format!("{header}\n5:line 5\n6:line 6\n7:line 7"));

        // Open-ended :8-
        let out = read_ok(dir.path(), &store, "sample.txt:8-").await;
        assert_eq!(out, format!("{header}\n8:line 8\n9:line 9\n10:line 10"));

        // Tail :-3
        let out = read_ok(dir.path(), &store, "sample.txt:-3").await;
        assert_eq!(out, format!("{header}\n8:line 8\n9:line 9\n10:line 10"));

        // Multi-range :1-2,9-10
        let out = read_ok(dir.path(), &store, "sample.txt:1-2,9-10").await;
        assert_eq!(
            out,
            format!("{header}\n1:line 1\n2:line 2\n...\n9:line 9\n10:line 10")
        );

        // Explicit offset & limit emits truncation note
        let limited = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "sample.txt".to_string(),
                offset: Some(2),
                limit: Some(3),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .plain_text();
        assert!(limited.contains("2:line 2\n3:line 3\n4:line 4"));
        assert!(limited.contains("6 more lines"));

        // Raw variants: path:1-3:raw, path:raw:1-3, path:raw
        let raw1 = read_ok(dir.path(), &store, "sample.txt:1-3:raw").await;
        assert_eq!(raw1, "line 1\nline 2\nline 3");
        let raw2 = read_ok(dir.path(), &store, "sample.txt:raw:1-3").await;
        assert_eq!(raw2, "line 1\nline 2\nline 3");
        let raw_all = read_ok(dir.path(), &store, "sample.txt:raw").await;
        assert_eq!(raw_all.lines().count(), 10);
        assert!(!raw_all.contains("[sample.txt#"));

        // Verify :raw alone does NOT mark lines seen in a fresh store.
        let fresh_store = EditStore::new();
        let _ = read_ok(dir.path(), &fresh_store, "sample.txt:1-10:raw").await;
        let err = edit_err(
            dir.path(),
            &fresh_store,
            &format!("{header}\nPUT 1.=1:\n+changed"),
        )
        .await;
        assert!(err.to_string().contains("No snapshot recorded"));
    }

    #[tokio::test]
    async fn put_range_and_boundary_inserts_preserve_line_endings_and_chain_edits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lines.txt");
        tokio::fs::write(&file, "alpha\r\nbeta\r\ngamma\r\n")
            .await
            .unwrap();

        let store = EditStore::new();
        let read_out = read_ok(dir.path(), &store, "lines.txt:1-3").await;
        let header = extract_header(&read_out);

        let patch = format!(
            "{header}\nPUT <1:\n+header\n+\nPUT 2.=2:\n+bravo\nPUT >$:\n+footer"
        );
        let edit_out = edit_ok(dir.path(), &store, &patch).await;
        let new_header = extract_header(&edit_out);
        assert!(new_header.starts_with("[lines.txt#"));
        assert_ne!(new_header, header);

        let on_disk = tokio::fs::read_to_string(&file).await.unwrap();
        assert_eq!(
            on_disk,
            "header\r\n\r\nalpha\r\nbravo\r\ngamma\r\nfooter\r\n"
        );

        // Chained follow-up edit using the returned tag works immediately without re-reading.
        edit_ok(
            dir.path(),
            &store,
            &format!("{new_header}\nPUT 4.=4:\n+BRAVO"),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&file).await.unwrap(),
            "header\r\n\r\nalpha\r\nBRAVO\r\ngamma\r\nfooter\r\n"
        );
    }

    #[tokio::test]
    async fn put_block_typescript_rust_python_and_markdown() {
        let dir = tempfile::tempdir().unwrap();
        let store = EditStore::new();

        // 1. TypeScript function
        let ts_path = dir.path().join("greeter.ts");
        tokio::fs::write(
            &ts_path,
            "export function greet(name: string): string {\n  return `hi ${name}`;\n}\n\nexport const VERSION = 1;\n",
        )
        .await
        .unwrap();
        let ts_header = extract_header(&read_ok(dir.path(), &store, "greeter.ts").await);
        edit_ok(
            dir.path(),
            &store,
            &format!(
                "{ts_header}\nPUT 1*:\n+export function greet(name: string): string {{\n+  return `hello ${{name}}!`;\n+}}"
            ),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&ts_path).await.unwrap(),
            "export function greet(name: string): string {\n  return `hello ${name}!`;\n}\n\nexport const VERSION = 1;\n"
        );

        // 2. Rust attributed struct & function
        let rs_path = dir.path().join("lib.rs");
        tokio::fs::write(
            &rs_path,
            "#[derive(Debug)]\npub struct Item {\n    id: u32,\n}\n\npub fn make() -> Item {\n    Item { id: 1 }\n}\n",
        )
        .await
        .unwrap();
        let rs_header = extract_header(&read_ok(dir.path(), &store, "lib.rs").await);
        edit_ok(
            dir.path(),
            &store,
            &format!(
                "{rs_header}\nPUT 1*:\n+#[derive(Debug, Clone)]\n+pub struct Item {{\n+    pub id: u64,\n+}}\nPUT >6*:\n+\n+pub fn zero() -> Item {{\n+    Item {{ id: 0 }}\n+}}"
            ),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&rs_path).await.unwrap(),
            "#[derive(Debug, Clone)]\npub struct Item {\n    pub id: u64,\n}\n\npub fn make() -> Item {\n    Item { id: 1 }\n}\n\npub fn zero() -> Item {\n    Item { id: 0 }\n}\n"
        );

        // 3. Python class method (ensures `block` container does not swallow sibling method) + decorated fn
        let py_path = dir.path().join("app.py");
        tokio::fs::write(
            &py_path,
            "class Calc:\n    def add(self, a, b):\n        return a + b\n    def sub(self, a, b):\n        return a - b\n\n@cache\ndef double(x):\n    return x * 2\n",
        )
        .await
        .unwrap();
        let py_header = extract_header(&read_ok(dir.path(), &store, "app.py").await);
        edit_ok(
            dir.path(),
            &store,
            &format!(
                "{py_header}\nPUT 2*:\n+    def add(self, a, b):\n+        return int(a) + int(b)\nPUT 7*:\n+@lru_cache\n+def double(x):\n+    return x + x"
            ),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&py_path).await.unwrap(),
            "class Calc:\n    def add(self, a, b):\n        return int(a) + int(b)\n    def sub(self, a, b):\n        return a - b\n\n@lru_cache\ndef double(x):\n    return x + x\n"
        );

        // 4. Markdown ATX headings (runs through deeper headings + ignores `#` inside code fence)
        let md_path = dir.path().join("README.md");
        tokio::fs::write(
            &md_path,
            "# Guide\nintro\n## Install\n```sh\n# not a heading\necho hi\n```\n### macOS\nbrew install\n## Usage\nrun it\n",
        )
        .await
        .unwrap();
        let md_header = extract_header(&read_ok(dir.path(), &store, "README.md").await);
        edit_ok(
            dir.path(),
            &store,
            &format!("{md_header}\nPUT 3*:\n+## Install\n+cargo install agy-devkit"),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&md_path).await.unwrap(),
            "# Guide\nintro\n## Install\ncargo install agy-devkit\n## Usage\nrun it\n"
        );

        // Single-line non-block must be rejected cleanly.
        let ts_header2 = extract_header(&read_ok(dir.path(), &store, "greeter.ts").await);
        let err = edit_err(
            dir.path(),
            &store,
            &format!("{ts_header2}\nPUT 5*:\n+export const VERSION = 2;"),
        )
        .await;
        assert!(err.to_string().contains("multi-line structural block"));
    }

    #[tokio::test]
    async fn cut_and_paste_named_and_anonymous_registers_across_files_and_calls() {
        let dir = tempfile::tempdir().unwrap();
        let src_a = dir.path().join("a.ts");
        let src_b = dir.path().join("b.ts");
        tokio::fs::write(
            &src_a,
            "export function helper(n: number) {\n  return n * 2;\n}\n\nexport const keep = true;\n",
        )
        .await
        .unwrap();
        tokio::fs::write(&src_b, "export const existing = 1;\n")
            .await
            .unwrap();

        let store = EditStore::new();
        let tag_a = extract_header(&read_ok(dir.path(), &store, "a.ts").await);
        let tag_b = extract_header(&read_ok(dir.path(), &store, "b.ts").await);

        // Single multi-file patch moving `helper` from a.ts to top of b.ts via @fn.
        let patch = format!("{tag_a}\nCUT 1* @fn\n\n{tag_b}\nPUT <1 @fn");
        edit_ok(dir.path(), &store, &patch).await;

        assert_eq!(
            tokio::fs::read_to_string(&src_a).await.unwrap(),
            "\nexport const keep = true;\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(&src_b).await.unwrap(),
            "export function helper(n: number) {\n  return n * 2;\n}\nexport const existing = 1;\n"
        );

        // Register @fn survives across calls into a third file, and anonymous CUT/PUT works.
        let src_c = dir.path().join("c.ts");
        tokio::fs::write(&src_c, "// top\n// bottom\n").await.unwrap();
        let tag_c = extract_header(&read_ok(dir.path(), &store, "c.ts").await);
        edit_ok(
            dir.path(),
            &store,
            &format!("{tag_c}\nCUT 1.=1\nPUT >2\nPUT >$ @fn"),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&src_c).await.unwrap(),
            "// bottom\n// top\nexport function helper(n: number) {\n  return n * 2;\n}\n"
        );
    }

    #[tokio::test]
    async fn rem_and_mv_with_quoted_path_and_prior_edits() {
        let dir = tempfile::tempdir().unwrap();
        let old_file = dir.path().join("old.txt");
        let drop_file = dir.path().join("drop.txt");
        tokio::fs::write(&old_file, "one\ntwo\n").await.unwrap();
        tokio::fs::write(&drop_file, "goodbye\n").await.unwrap();

        let store = EditStore::new();
        let tag_old = extract_header(&read_ok(dir.path(), &store, "old.txt").await);
        let tag_drop = extract_header(&read_ok(dir.path(), &store, "drop.txt").await);

        let patch = format!(
            "{tag_old}\nPUT 2.=2:\n+TWO\nMV \"nested dir/new name.txt\"\n\n{tag_drop}\nREM"
        );
        let out = edit_ok(dir.path(), &store, &patch).await;
        assert!(out.contains("moved from old.txt"));
        assert!(out.contains("Removed drop.txt"));

        assert!(!old_file.exists());
        assert!(!drop_file.exists());
        let moved = dir.path().join("nested dir/new name.txt");
        assert_eq!(
            tokio::fs::read_to_string(&moved).await.unwrap(),
            "one\nTWO\n"
        );
    }

    #[tokio::test]
    async fn stale_tag_refusal_and_atomic_multifile_validation() {
        let dir = tempfile::tempdir().unwrap();
        let file1 = dir.path().join("first.ts");
        let file2 = dir.path().join("source.ts");
        tokio::fs::write(&file1, "export const a = 1;\n")
            .await
            .unwrap();
        tokio::fs::write(&file2, "export function count(n: number) { return n + 1; }\n")
            .await
            .unwrap();

        let store = EditStore::new();
        let tag1 = extract_header(&read_ok(dir.path(), &store, "first.ts:1").await);
        let stale_tag2 = extract_header(&read_ok(dir.path(), &store, "source.ts:1").await);

        let external = "export function count(n: number) { return n + 8; }\n";
        tokio::fs::write(&file2, external).await.unwrap();

        // Multi-file patch where file2 is stale: file1 MUST NOT be mutated either.
        let err = edit_err(
            dir.path(),
            &store,
            &format!(
                "{tag1}\nPUT 1.=1:\n+export const a = 2;\n\n{stale_tag2}\nPUT 1.=1:\n+export function count(n: number) {{ return n + 3; }}"
            ),
        )
        .await;
        assert!(matches!(err, DevkitError::StaleSnapshot(_)));
        let msg = err.to_string().to_ascii_lowercase();
        assert!(msg.contains("changed") && msg.contains("stale") && msg.contains("re-read"));
        assert_eq!(
            tokio::fs::read_to_string(&file1).await.unwrap(),
            "export const a = 1;\n"
        );
        assert_eq!(tokio::fs::read_to_string(&file2).await.unwrap(), external);
    }

    #[tokio::test]
    async fn unseen_line_and_overlap_refusals_keep_disk_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.txt");
        let original = "l1\nl2\nl3\nl4\nl5\n";
        tokio::fs::write(&file, original).await.unwrap();

        let store = EditStore::new();
        // Only read lines 1-2; lines 3-5 are unseen.
        let tag = extract_header(&read_ok(dir.path(), &store, "doc.txt:1-2").await);

        let unseen_err = edit_err(
            dir.path(),
            &store,
            &format!("{tag}\nPUT 4.=4:\n+edited"),
        )
        .await;
        assert!(unseen_err.to_string().contains("unseen"));
        assert_eq!(tokio::fs::read_to_string(&file).await.unwrap(), original);

        // Sequential disjoint read accumulates seen lines for the same tag.
        let tag_more = extract_header(&read_ok(dir.path(), &store, "doc.txt:3-5").await);
        assert_eq!(tag, tag_more);

        // Overlapping hunks are rejected cleanly.
        let overlap_err = edit_err(
            dir.path(),
            &store,
            &format!("{tag}\nPUT 1.=3:\n+a\nPUT 3.=4:\n+b"),
        )
        .await;
        assert!(overlap_err.to_string().contains("Overlapping"));
        assert_eq!(tokio::fs::read_to_string(&file).await.unwrap(), original);
    }

    #[tokio::test]
    async fn fallback_brace_and_indent_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("custom.cfg");
        tokio::fs::write(
            &file,
            "block {\n  a = 1\n}\n\nserver:\n  host: 127.0.0.1\n  port: 8080\n\nother: true\n",
        )
        .await
        .unwrap();

        let store = EditStore::new();
        let tag = extract_header(&read_ok(dir.path(), &store, "custom.cfg").await);

        edit_ok(
            dir.path(),
            &store,
            &format!(
                "{tag}\nPUT 1*:\n+block {{\n+  a = 2\n+}}\nPUT 5*:\n+server:\n+  host: 0.0.0.0"
            ),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&file).await.unwrap(),
            "block {\n  a = 2\n}\n\nserver:\n  host: 0.0.0.0\n\nother: true\n"
        );
    }

    #[tokio::test]
    async fn ast_block_does_not_truncate_multiline_annotated_declaration() {
        let dir = tempfile::tempdir().unwrap();
        let java_path = dir.path().join("Demo.java");
        tokio::fs::write(
            &java_path,
            "class Demo {\n    @Override\n    public int compute(int x) {\n        int y = x + 1;\n        return y;\n    }\n}\n",
        )
        .await
        .unwrap();

        let store = EditStore::new();
        let tag = extract_header(&read_ok(dir.path(), &store, "Demo.java").await);

        // Line 2 starts `@Override` inside `modifiers` of the enclosing 5-line `method_declaration`
        // (lines 2..=6); must replace the full method rather than truncating to line 3.
        edit_ok(
            dir.path(),
            &store,
            &format!(
                "{tag}\nPUT 2*:\n+    @Override\n+    public int compute(int x) {{\n+        return x + 2;\n+    }}"
            ),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&java_path).await.unwrap(),
            "class Demo {\n    @Override\n    public int compute(int x) {\n        return x + 2;\n    }\n}\n"
        );
    }

    #[tokio::test]
    async fn mv_rejects_unnormalized_duplicate_destinations() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        tokio::fs::write(&a, "a\n").await.unwrap();
        tokio::fs::write(&b, "b\n").await.unwrap();

        let store = EditStore::new();
        let tag_a = extract_header(&read_ok(dir.path(), &store, "a.txt").await);
        let tag_b = extract_header(&read_ok(dir.path(), &store, "b.txt").await);

        let err = edit_err(
            dir.path(),
            &store,
            &format!("{tag_a}\nMV sub/../out.txt\n\n{tag_b}\nMV out.txt"),
        )
        .await;
        assert!(err.to_string().contains("Duplicate MV destination"));
        assert!(a.exists() && b.exists());
        assert!(!dir.path().join("out.txt").exists());
    }

    #[tokio::test]
    async fn phase2_failure_rolls_back_earlier_section_and_keeps_store_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let file_a = dir.path().join("a.txt");
        let file_b = dir.path().join("b.txt");
        let blocker = dir.path().join("blocker");
        tokio::fs::write(&file_a, "orig a\n").await.unwrap();
        tokio::fs::write(&file_b, "orig b\n").await.unwrap();
        tokio::fs::write(&blocker, "not a directory\n")
            .await
            .unwrap();

        let store = EditStore::new();
        let tag_a = extract_header(&read_ok(dir.path(), &store, "a.txt").await);
        let tag_b = extract_header(&read_ok(dir.path(), &store, "b.txt").await);

        // Section 1 edits a.txt; Section 2 fails in Phase 2 when creating parent dir `blocker`.
        let err = edit_err(
            dir.path(),
            &store,
            &format!(
                "{tag_a}\nPUT 1.=1:\n+edited a\n\n{tag_b}\nPUT 1.=1:\n+edited b\nMV blocker/moved.txt"
            ),
        )
        .await;
        assert!(matches!(err, DevkitError::Io(_)));

        // Section 1 must be rolled back on disk, Section 2 untouched, and store still accepts tag_a.
        assert_eq!(tokio::fs::read_to_string(&file_a).await.unwrap(), "orig a\n");
        assert_eq!(tokio::fs::read_to_string(&file_b).await.unwrap(), "orig b\n");

        edit_ok(dir.path(), &store, &format!("{tag_a}\nPUT 1.=1:\n+final a")).await;
        assert_eq!(tokio::fs::read_to_string(&file_a).await.unwrap(), "final a\n");
    }

    #[tokio::test]
    async fn run_edit_detailed_captures_mutations_for_modify_rem_and_mv_and_invalidates_paths() {
        let dir = tempfile::tempdir().unwrap();
        let mod_path = dir.path().join("mod.txt");
        let gone_path = dir.path().join("gone.txt");
        let move_src_path = dir.path().join("move_src.txt");
        let keep_path = dir.path().join("keep.txt");

        tokio::fs::write(&mod_path, "hello\nworld\n").await.unwrap();
        tokio::fs::write(&gone_path, "remove me\n").await.unwrap();
        tokio::fs::write(&move_src_path, "alpha\nbeta\n")
            .await
            .unwrap();
        tokio::fs::write(&keep_path, "stay\n").await.unwrap();

        let canonical_mod = tokio::fs::canonicalize(&mod_path).await.unwrap();
        let canonical_gone = tokio::fs::canonicalize(&gone_path).await.unwrap();
        let canonical_move_src = tokio::fs::canonicalize(&move_src_path).await.unwrap();
        let canonical_keep = tokio::fs::canonicalize(&keep_path).await.unwrap();

        let store = EditStore::new();
        let tag_mod = extract_header(&read_ok(dir.path(), &store, "mod.txt").await);
        let tag_gone = extract_header(&read_ok(dir.path(), &store, "gone.txt").await);
        let tag_move = extract_header(&read_ok(dir.path(), &store, "move_src.txt").await);
        let _ = read_ok(dir.path(), &store, "keep.txt").await;

        let patch = format!(
            "{tag_mod}\nPUT 2.=2:\n+WORLD\n\n{tag_gone}\nREM\n\n{tag_move}\nPUT 1.=1:\n+ALPHA\nMV moved/dest.txt"
        );
        let outcome = run_edit_detailed(
            dir.path(),
            &store,
            EditArgs {
                input: patch,
                diagnostics: true,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let dest_path = dir.path().join("moved/dest.txt");
        let canonical_dest = tokio::fs::canonicalize(&dest_path).await.unwrap();

        assert_eq!(outcome.mutations.len(), 3);
        assert_eq!(
            outcome.touched_files,
            vec![canonical_mod.clone(), canonical_dest.clone()]
        );

        // 1. Normal modify mutation
        let m_mod = &outcome.mutations[0];
        assert_eq!(m_mod.original_path, canonical_mod);
        assert!(m_mod.new_path.is_none());
        assert_eq!(
            m_mod.before_bytes.as_deref(),
            Some(b"hello\nworld\n".as_slice())
        );
        assert_eq!(
            m_mod.after_hash.as_deref(),
            Some(sha256_hex(b"hello\nWORLD\n").as_str())
        );
        assert!(!m_mod.deleted);
        #[cfg(unix)]
        assert!(m_mod.before_mode.is_some());

        // 2. REM mutation (deleted: true, after_hash: None, excluded from touched_files)
        let m_rem = &outcome.mutations[1];
        assert_eq!(m_rem.original_path, canonical_gone);
        assert!(m_rem.new_path.is_none());
        assert_eq!(
            m_rem.before_bytes.as_deref(),
            Some(b"remove me\n".as_slice())
        );
        assert!(m_rem.after_hash.is_none());
        assert!(m_rem.deleted);
        #[cfg(unix)]
        assert!(m_rem.before_mode.is_some());

        // 3. MV mutation (new_path: Some(canonical_dest), after_hash matches destination bytes)
        let m_mv = &outcome.mutations[2];
        assert_eq!(m_mv.original_path, canonical_move_src);
        assert_eq!(m_mv.new_path.as_deref(), Some(canonical_dest.as_path()));
        assert_eq!(
            m_mv.before_bytes.as_deref(),
            Some(b"alpha\nbeta\n".as_slice())
        );
        assert_eq!(
            m_mv.after_hash.as_deref(),
            Some(sha256_hex(b"ALPHA\nbeta\n").as_str())
        );
        assert!(!m_mv.deleted);
        #[cfg(unix)]
        assert!(m_mv.before_mode.is_some());

        // Verify EditJournal reverses all three mutations cleanly.
        let journal = crate::journal::EditJournal::new();
        let tx_id = journal
            .record("block_edit", "modify + rem + mv", outcome.mutations)
            .expect("mutations should be recorded");
        assert_eq!(tx_id, "tx_1");
        let undo_out = journal
            .undo(dir.path(), &crate::journal::UndoArgs::default())
            .unwrap();
        assert!(!undo_out.dry_run);
        assert_eq!(
            tokio::fs::read_to_string(&mod_path).await.unwrap(),
            "hello\nworld\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(&gone_path).await.unwrap(),
            "remove me\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(&move_src_path).await.unwrap(),
            "alpha\nbeta\n"
        );
        assert!(!dest_path.exists());

        // Store still holds snapshots for canonical_mod, canonical_dest, and canonical_keep until invalidated.
        assert!(store.get_snapshot(&canonical_mod).is_some());
        assert!(store.get_snapshot(&canonical_dest).is_some());
        assert!(store.get_snapshot(&canonical_keep).is_some());

        // Invalidate using lexical / uncanonicalized paths (including already-deleted dest_path).
        store.invalidate_paths(&[
            dir.path().join("sub/../mod.txt"),
            dir.path().join("moved/../moved/dest.txt"),
        ]);
        assert!(store.get_snapshot(&canonical_mod).is_none());
        assert!(store.get_snapshot(&canonical_dest).is_none());
        assert!(store.get_snapshot(&canonical_keep).is_some());

        // Undone file now requires a fresh snapshot_read before editing.
        let err = edit_err(dir.path(), &store, &format!("{tag_mod}\nPUT 1.=1:\n+HELLO")).await;
        assert!(
            err.to_string().contains("No snapshot recorded"),
            "unexpected error: {err}"
        );
        let refreshed_tag = extract_header(&read_ok(dir.path(), &store, "mod.txt").await);
        edit_ok(
            dir.path(),
            &store,
            &format!("{refreshed_tag}\nPUT 1.=1:\n+HELLO"),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&mod_path).await.unwrap(),
            "HELLO\nworld\n"
        );

        // Verify EditArgs accepts omitted, null, and boolean `diagnostics`.
        let parsed_default: EditArgs =
            serde_json::from_str(r#"{"input":"[a#0000]\nREM"}"#).unwrap();
        assert!(!parsed_default.diagnostics);
        let parsed_null: EditArgs =
            serde_json::from_str(r#"{"input":"[a#0000]\nREM","diagnostics":null}"#).unwrap();
        assert!(!parsed_null.diagnostics);
        let parsed_true: EditArgs =
            serde_json::from_str(r#"{"input":"[a#0000]\nREM","diagnostics":true}"#).unwrap();
        assert!(parsed_true.diagnostics);
    }
}
