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
use crate::types::{RebarError, RebarResult, ToolResult};

/// Default maximum lines returned by an unconstrained `snapshot_read`.
const DEFAULT_READ_LIMIT: usize = 800;

/// Maximum preview lines shown per modified hunk in `block_edit` output.
const MAX_HUNK_PREVIEW_LINES: usize = 40;

/// Number of unchanged surrounding context lines echoed above and below each `block_edit` hunk
/// so ±1 line-boundary clips are immediately visible even on non-LSP files.
const HUNK_CONTEXT_LINES: usize = 2;

/// Minimum byte budget allowed for `:outline:budget=N`.
const MIN_OUTLINE_BUDGET_BYTES: usize = 256;

/// Maximum Unicode characters kept for a single-line signature in `:outline`.
const MAX_OUTLINE_SIG_CHARS: usize = 120;

/// Maximum number of available symbols listed in a missing-symbol error message.
const MAX_AVAILABLE_SYMBOLS_HINT: usize = 10;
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

/// Identifies who issued a `snapshot_read` call so eval-bridge reads never feed or hit
/// the model's conversation-level session deduplication state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadCaller {
    /// Direct MCP `snapshot_read` call whose output enters the model's context window.
    Model,
    /// In-cell `eval` bridge (`tool.snapshot_read` / `tool.read`) call whose output is
    /// consumed programmatically and may never be printed to the model.
    EvalBridge,
}

#[derive(Debug, Clone)]
struct FileSnapshot {
    tag: String,
    lines: Vec<String>,
    line_ending: LineEnding,
    trailing_newline: bool,
    /// Edit-provenance lines known to the agent via reads or its own `block_edit` writes.
    seen_lines: HashSet<usize>,
    /// Lines whose exact numbering was emitted directly to the model under this `tag`.
    /// Cleared on every `block_edit` and never populated by `ReadCaller::EvalBridge`.
    emitted_lines: HashSet<usize>,
    /// Tracks whether an empty (0-line) file was emitted directly to the model under this `tag`.
    emitted_empty: bool,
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
        caller: ReadCaller,
    ) {
        let emit_for_model = matches!(caller, ReadCaller::Model);
        let mark_empty = emit_for_model && parsed.lines.is_empty();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match inner.snapshots.get_mut(&canonical_path) {
            Some(existing)
                if existing.tag == parsed.tag
                    && existing.lines == parsed.lines
                    && existing.trailing_newline == parsed.trailing_newline =>
            {
                existing.seen_lines.extend(shown_lines.iter().copied());
                if emit_for_model {
                    existing.emitted_lines.extend(shown_lines.iter().copied());
                    existing.emitted_empty |= mark_empty;
                }
            }
            _ => {
                let mut seen_lines = HashSet::with_capacity(shown_lines.len());
                seen_lines.extend(shown_lines.iter().copied());
                let emitted_lines = if emit_for_model {
                    seen_lines.clone()
                } else {
                    HashSet::new()
                };
                inner.snapshots.insert(
                    canonical_path,
                    FileSnapshot {
                        tag: parsed.tag.clone(),
                        lines: parsed.lines.clone(),
                        line_ending: parsed.line_ending,
                        trailing_newline: parsed.trailing_newline,
                        seen_lines,
                        emitted_lines,
                        emitted_empty: mark_empty,
                    },
                );
            }
        }
    }

    /// Record a snapshot tag from `:outline` without marking unread body lines as seen or emitted.
    /// Preserves any already-seen / already-emitted lines if the exact same snapshot is stored.
    fn record_outline_snapshot(&self, canonical_path: PathBuf, parsed: &ParsedFile) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match inner.snapshots.get(&canonical_path) {
            Some(existing)
                if existing.tag == parsed.tag
                    && existing.lines == parsed.lines
                    && existing.trailing_newline == parsed.trailing_newline => {}
            _ => {
                inner.snapshots.insert(
                    canonical_path,
                    FileSnapshot {
                        tag: parsed.tag.clone(),
                        lines: parsed.lines.clone(),
                        line_ending: parsed.line_ending,
                        trailing_newline: parsed.trailing_newline,
                        seen_lines: HashSet::new(),
                        emitted_lines: HashSet::new(),
                        emitted_empty: false,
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

/// Lexically normalize `path` and canonicalize its nearest existing ancestor so symlinked
/// prefixes (such as macOS `/var` -> `/private/var`) resolve consistently even before a file exists.
pub(crate) fn canonicalize_existing_or_ancestor(path: &Path) -> PathBuf {
    let lex = normalize_lexical_path(path);
    canonicalize_with_existing_ancestor(&lex)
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

async fn read_utf8_file(path: &Path, display: &str) -> RebarResult<String> {
    let meta = tokio::fs::metadata(path).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            RebarError::NotFound(format!("File not found: '{display}'."))
        } else {
            RebarError::Io(err)
        }
    })?;
    if meta.is_dir() {
        return Err(RebarError::InvalidInput(format!(
            "Path '{display}' is a directory, not a file."
        )));
    }
    let bytes = tokio::fs::read(path).await?;
    if bytes.contains(&0) {
        return Err(RebarError::InvalidInput(format!(
            "File '{display}' appears to be binary (contains NUL bytes)."
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| RebarError::InvalidInput(format!("File '{display}' is not valid UTF-8 text.")))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadMode {
    Tagged { full: bool },
    Raw,
    Outline { budget: Option<usize> },
}

#[derive(Debug, Clone)]
struct ParsedPathSelector {
    file_path: String,
    ranges: Option<Vec<RangeSpec>>,
    mode: ReadMode,
}

fn looks_like_single_range_token(seg: &str) -> bool {
    !seg.is_empty()
        && seg
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+'))
        && seg.bytes().any(|b| b.is_ascii_digit())
}

fn looks_like_range_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b','))
        && seg.bytes().any(|b| b.is_ascii_digit())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InlineRangeMode {
    Full,
    Raw,
    Outline,
}

fn strip_inline_range_mode(part: &str) -> (&str, Option<InlineRangeMode>) {
    if let Some((head, tail)) = part.rsplit_once(':') {
        if tail.eq_ignore_ascii_case("full") {
            return (head, Some(InlineRangeMode::Full));
        }
        if tail.eq_ignore_ascii_case("raw") {
            return (head, Some(InlineRangeMode::Raw));
        }
        if tail.eq_ignore_ascii_case("outline") {
            return (head, Some(InlineRangeMode::Outline));
        }
    }
    (part, None)
}

/// Detect a multi-range selector whose individual comma-separated ranges carry inline
/// `:full`, `:raw`, or `:outline` modifiers (e.g. `file.ts:10-20:full,30-40` or
/// `file.ts:10-20:full,30-40:full` after peeling a trailing `:full`).
fn split_multi_range_with_inline_modes(base: &str) -> Option<(&str, &str)> {
    if !base.contains(',') {
        return None;
    }
    let bytes = base.as_bytes();
    for (colon_idx, _) in base.rmatch_indices(':') {
        if colon_idx == 0 {
            continue;
        }
        // Avoid peeling a Windows drive prefix like `C:` at index 1.
        if colon_idx == 1 && bytes[0].is_ascii_alphabetic() {
            continue;
        }
        let suffix = &base[colon_idx + 1..];
        if !suffix.contains(',') || !suffix.contains(':') {
            continue;
        }
        let mut saw_inline_mode = false;
        let all_ranges = suffix.split(',').all(|part| {
            let (range_part, mode) = strip_inline_range_mode(part);
            if mode.is_some() {
                saw_inline_mode = true;
            }
            looks_like_single_range_token(range_part)
        });
        if saw_inline_mode && all_ranges {
            return Some((&base[..colon_idx], suffix));
        }
    }
    None
}

fn strip_prefix_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s.is_char_boundary(prefix.len()) {
        let (head, tail) = s.split_at(prefix.len());
        if head.eq_ignore_ascii_case(prefix) {
            return Some(tail);
        }
    }
    None
}

fn parse_outline_budget(val_str: &str, context: &str) -> RebarResult<usize> {
    if val_str.is_empty() || !val_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RebarError::InvalidInput(format!(
            "Invalid outline budget '{val_str}' in ':{context}': expected a byte count >= {MIN_OUTLINE_BUDGET_BYTES} (e.g. ':outline:budget=4000')."
        )));
    }
    let val = val_str.parse::<usize>().map_err(|_| {
        RebarError::InvalidInput(format!("Outline budget out of range in ':{context}'."))
    })?;
    if val < MIN_OUTLINE_BUDGET_BYTES {
        return Err(RebarError::InvalidInput(format!(
            "Outline budget is in bytes (not lines) and must be >= {MIN_OUTLINE_BUDGET_BYTES} bytes (got {val} in ':{context}'). Omit ':budget=' for the default outline, or pass a byte budget like ':outline:budget=4000'."
        )));
    }
    Ok(val)
}

fn format_selector_ranges(ranges: &[(usize, usize)]) -> String {
    ranges
        .iter()
        .map(|&(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_single_range_spec(part: &str, seg: &str) -> RebarResult<RangeSpec> {
    if part.is_empty() {
        return Err(RebarError::InvalidInput(format!(
            "Invalid empty range component in selector ':{seg}'."
        )));
    }
    if let Some(tail_str) = part.strip_prefix('-') {
        let n = parse_positive_usize(tail_str, part)?;
        Ok(RangeSpec::Tail(n))
    } else if let Some((start_str, count_str)) = part.split_once('+') {
        let start = parse_positive_usize(start_str, part)?;
        let count = parse_positive_usize(count_str, part)?;
        Ok(RangeSpec::Count(start, count))
    } else if let Some((start_str, end_str)) = part.split_once('-') {
        let start = parse_positive_usize(start_str, part)?;
        if end_str.is_empty() {
            Ok(RangeSpec::FromEof(start))
        } else {
            let end = parse_positive_usize(end_str, part)?;
            if end < start {
                return Err(RebarError::InvalidInput(format!(
                    "Invalid line range '{part}': end line {end} is less than start line {start}."
                )));
            }
            Ok(RangeSpec::Inclusive(start, end))
        }
    } else {
        let line = parse_positive_usize(part, part)?;
        Ok(RangeSpec::Single(line))
    }
}

fn parse_range_list(seg: &str) -> RebarResult<Vec<RangeSpec>> {
    seg.split(',')
        .map(|part| parse_single_range_spec(part, seg))
        .collect()
}

fn parse_range_list_with_inline_modes(
    seg: &str,
) -> RebarResult<(Vec<RangeSpec>, bool, bool, bool)> {
    let mut specs = Vec::new();
    let mut inline_full = false;
    let mut inline_raw = false;
    let mut inline_outline = false;
    for part in seg.split(',') {
        let (range_part, mode) = strip_inline_range_mode(part);
        match mode {
            Some(InlineRangeMode::Full) => inline_full = true,
            Some(InlineRangeMode::Raw) => inline_raw = true,
            Some(InlineRangeMode::Outline) => inline_outline = true,
            None => {}
        }
        specs.push(parse_single_range_spec(range_part, seg)?);
    }
    Ok((specs, inline_full, inline_raw, inline_outline))
}

fn parse_positive_usize(token: &str, context: &str) -> RebarResult<usize> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RebarError::InvalidInput(format!(
            "Invalid line number '{token}' in '{context}'."
        )));
    }
    let val = token.parse::<usize>().map_err(|_| {
        RebarError::InvalidInput(format!("Line number out of range in '{context}'."))
    })?;
    if val == 0 {
        return Err(RebarError::InvalidInput(format!(
            "Line numbers and counts must be >= 1 in '{context}'."
        )));
    }
    Ok(val)
}

fn parse_path_selector(cwd: &Path, spec: &str) -> RebarResult<ParsedPathSelector> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(RebarError::InvalidInput(
            "path must be non-empty.".to_string(),
        ));
    }

    // If the verbatim path exists on disk (e.g. a filename containing ':'), treat it literally.
    if resolve_candidate_path(cwd, trimmed).is_file() {
        return Ok(ParsedPathSelector {
            file_path: trimmed.to_string(),
            ranges: None,
            mode: ReadMode::Tagged { full: false },
        });
    }

    let mut base = trimmed;
    let mut has_raw = false;
    let mut has_full = false;
    let mut has_outline = false;
    let mut budget: Option<usize> = None;
    let mut ranges: Option<Vec<RangeSpec>> = None;

    // Peel up to four trailing modifier / range suffixes from the right so conflicting
    // combinations like `file.rs:1-50:outline:budget=4000` are diagnosed cleanly.
    for _ in 0..4 {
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

        if suffix.eq_ignore_ascii_case("raw") {
            if has_raw {
                return Err(RebarError::InvalidInput(
                    "Duplicate :raw modifier in path selector.".to_string(),
                ));
            }
            has_raw = true;
            base = prefix;
        } else if suffix.eq_ignore_ascii_case("full") {
            if has_full {
                return Err(RebarError::InvalidInput(
                    "Duplicate :full modifier in path selector.".to_string(),
                ));
            }
            has_full = true;
            base = prefix;
        } else if suffix.eq_ignore_ascii_case("outline") {
            if has_outline {
                return Err(RebarError::InvalidInput(
                    "Duplicate :outline modifier in path selector.".to_string(),
                ));
            }
            has_outline = true;
            base = prefix;
        } else if let Some(val_str) = strip_prefix_ascii_case(suffix, "budget=") {
            if budget.is_some() {
                return Err(RebarError::InvalidInput(
                    "Duplicate :budget= modifier in path selector.".to_string(),
                ));
            }
            budget = Some(parse_outline_budget(val_str, suffix)?);
            base = prefix;
        } else if ranges.is_none() && looks_like_range_segment(suffix) {
            ranges = Some(parse_range_list(suffix)?);
            base = prefix;
        } else if ranges.is_none() {
            if let Some((range_prefix, range_seg)) = split_multi_range_with_inline_modes(base) {
                let (parsed, inline_full, inline_raw, inline_outline) =
                    parse_range_list_with_inline_modes(range_seg)?;
                ranges = Some(parsed);
                has_full |= inline_full;
                has_raw |= inline_raw;
                has_outline |= inline_outline;
                base = range_prefix;
            } else {
                break;
            }
        } else {
            break;
        }
    }

    if budget.is_some() && !has_outline {
        return Err(RebarError::InvalidInput(
            ":budget=N can only be combined with :outline (e.g. 'file.rs:outline:budget=4000')."
                .to_string(),
        ));
    }
    if has_outline && has_raw {
        return Err(RebarError::InvalidInput(
            "Cannot combine :outline with :raw.".to_string(),
        ));
    }
    if has_outline && has_full {
        return Err(RebarError::InvalidInput(
            "Cannot combine :outline with :full.".to_string(),
        ));
    }
    if has_outline && ranges.is_some() {
        return Err(RebarError::InvalidInput(
            "Cannot combine :outline with explicit line range selectors.".to_string(),
        ));
    }
    if has_raw && has_full {
        return Err(RebarError::InvalidInput(
            "Cannot combine :raw with :full.".to_string(),
        ));
    }

    let mode = if has_outline {
        ReadMode::Outline { budget }
    } else if has_raw {
        ReadMode::Raw
    } else {
        ReadMode::Tagged { full: has_full }
    };

    Ok(ParsedPathSelector {
        file_path: base.to_string(),
        ranges,
        mode,
    })
}

/// Extract the underlying file path from a `snapshot_read` selector string without requiring a
/// workspace `cwd` (peeling trailing `:raw`, `:full`, `:outline`, `:budget=N`, and line-range
/// suffixes unless the verbatim path already exists as a file on disk).
pub(crate) fn extract_read_selector_path(spec: &str) -> String {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if Path::new(trimmed).is_file() {
        return trimmed.to_string();
    }
    let mut base = trimmed;
    for _ in 0..4 {
        let Some(colon_idx) = base.rfind(':') else {
            break;
        };
        if colon_idx == 1 && base.as_bytes()[0].is_ascii_alphabetic() {
            break;
        }
        let suffix = &base[colon_idx + 1..];
        let prefix = &base[..colon_idx];
        if prefix.is_empty() {
            break;
        }
        if suffix.eq_ignore_ascii_case("raw")
            || suffix.eq_ignore_ascii_case("full")
            || suffix.eq_ignore_ascii_case("outline")
            || strip_prefix_ascii_case(suffix, "budget=").is_some()
            || looks_like_range_segment(suffix)
        {
            base = prefix;
        } else if let Some((range_prefix, _)) = split_multi_range_with_inline_modes(base) {
            base = range_prefix;
        } else {
            break;
        }
    }
    base.to_string()
}

/// Validate `offset`/`limit` when combined with an inline path range selector.
///
/// Tolerates redundant values that agree with the resolved range (e.g., `file.md:1-33:full` with
/// `limit: 33` or `offset: 1, limit: 50`) so batch callers do not burn a retry round-trip, while
/// rejecting conflicting `offset` or truncating `limit` values explicitly.
fn validate_inline_range_with_offset_limit(
    ranges: &[(usize, usize)],
    offset: Option<usize>,
    limit: Option<usize>,
) -> RebarResult<()> {
    let total_selected: usize = ranges.iter().map(|&(s, e)| e - s + 1).sum();
    if let Some(off) = offset {
        let offset_matches = match ranges {
            [] => off == 1,
            [(start, _)] => *start == off,
            _ => false,
        };
        if !offset_matches {
            return Err(RebarError::InvalidInput(format!(
                "Cannot combine an inline path range selector with conflicting offset ({off}); omit offset/limit when using inline path ranges."
            )));
        }
    }
    if let Some(lim) = limit {
        if lim < total_selected {
            return Err(RebarError::InvalidInput(format!(
                "Cannot combine an inline path range selector ({total_selected} lines) with a smaller limit ({lim}); omit offset/limit when using inline path ranges."
            )));
        }
    }
    Ok(())
}

fn resolve_ranges(specs: &[RangeSpec], total_lines: usize) -> RebarResult<Vec<(usize, usize)>> {
    if total_lines == 0 {
        for spec in specs {
            match spec {
                RangeSpec::Tail(_) => {}
                RangeSpec::Single(n)
                | RangeSpec::Inclusive(n, _)
                | RangeSpec::Count(n, _)
                | RangeSpec::FromEof(n) => {
                    return Err(RebarError::InvalidInput(format!(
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
                    return Err(RebarError::InvalidInput(format!(
                        "Line {n} exceeds file length ({total_lines} lines)."
                    )));
                }
                (n, n)
            }
            RangeSpec::Inclusive(n, m) => {
                if n > total_lines {
                    return Err(RebarError::InvalidInput(format!(
                        "Start line {n} exceeds file length ({total_lines} lines)."
                    )));
                }
                (n, m.min(total_lines))
            }
            RangeSpec::Count(n, k) => {
                if n > total_lines {
                    return Err(RebarError::InvalidInput(format!(
                        "Start line {n} exceeds file length ({total_lines} lines)."
                    )));
                }
                let end = n.saturating_add(k - 1).min(total_lines);
                (n, end)
            }
            RangeSpec::FromEof(n) => {
                if n > total_lines {
                    return Err(RebarError::InvalidInput(format!(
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
/// - For standard tagged reads (`path`, `path:N`, `path:N-M`, `path:N+K`, `path:N-`, `path:-N`,
///   comma-separated multi-ranges), emits a `[<rel_path>#<4-HEX>]` snapshot tag header +
///   numbered lines and records the snapshot & seen lines in `store`. Repeat reads of
///   already-seen lines of an unchanged snapshot return a compact 1-line deduplicated
///   back-reference unless `:full` is passed.
/// - For `:outline` reads (`path:outline`, `path:outline:budget=N`), emits a folded AST /
///   Markdown structural outline with symbol ranges and unfold hints, recording the snapshot
///   tag without marking unread symbol bodies as seen.
/// - For `:raw` reads (`path:raw`, `path:START-END:raw`, `path:raw:START-END`), emits
///   verbatim lines without a header or line numbers, bypasses deduplication, and does NOT
///   mark lines seen.
pub async fn run_read(
    cwd: &Path,
    store: &EditStore,
    args: ReadArgs,
    cancel: CancellationToken,
) -> RebarResult<ToolResult> {
    run_read_for_caller(cwd, store, args, ReadCaller::Model, cancel).await
}

/// Read a file under `cwd` on behalf of `caller`.
///
/// - [`ReadCaller::Model`] participates in unchanged-range session deduplication.
/// - [`ReadCaller::EvalBridge`] always emits full file content and never populates
///   the model's deduplication state.
pub async fn run_read_for_caller(
    cwd: &Path,
    store: &EditStore,
    args: ReadArgs,
    caller: ReadCaller,
    cancel: CancellationToken,
) -> RebarResult<ToolResult> {
    if args.path.trim().is_empty() {
        return Err(RebarError::InvalidInput(
            "path must be non-empty.".to_string(),
        ));
    }
    if cancel.is_cancelled() {
        return Err(RebarError::Cancelled("read cancelled.".to_string()));
    }

    let selector = parse_path_selector(cwd, &args.path)?;
    if args.offset == Some(0) {
        return Err(RebarError::InvalidInput(
            "offset must be >= 1 (1-based line number).".to_string(),
        ));
    }
    if args.limit == Some(0) {
        return Err(RebarError::InvalidInput("limit must be >= 1.".to_string()));
    }
    if matches!(selector.mode, ReadMode::Outline { .. })
        && (args.offset.is_some() || args.limit.is_some())
    {
        return Err(RebarError::InvalidInput(
            "Cannot combine :outline with offset/limit arguments.".to_string(),
        ));
    }

    let candidate = resolve_candidate_path(cwd, &selector.file_path);
    let content = read_utf8_file(&candidate, &selector.file_path).await?;
    if cancel.is_cancelled() {
        return Err(RebarError::Cancelled("read cancelled.".to_string()));
    }

    let canonical_file = tokio::fs::canonicalize(&candidate).await?;
    let canonical_cwd = canonicalize_cwd(cwd);
    let display_path = format_display_path(&canonical_cwd, &canonical_file);

    let parsed = ParsedFile::from_content(&content);
    let total_lines = parsed.lines.len();

    if let ReadMode::Outline { budget } = selector.mode {
        let outline = render_file_outline(&canonical_file, &display_path, &parsed, budget);
        store.record_outline_snapshot(canonical_file, &parsed);
        return Ok(ToolResult::text(outline));
    }

    let mut truncated_note: Option<String> = None;
    let ranges: Vec<(usize, usize)> = if let Some(ref specs) = selector.ranges {
        let resolved = resolve_ranges(specs, total_lines)?;
        if args.offset.is_some() || args.limit.is_some() {
            validate_inline_range_with_offset_limit(&resolved, args.offset, args.limit)?;
        }
        resolved
    } else if total_lines == 0 {
        if let Some(offset) = args.offset {
            if offset > 1 {
                return Err(RebarError::InvalidInput(format!(
                    "Start line {offset} exceeds file length (0 lines)."
                )));
            }
        }
        Vec::new()
    } else {
        let start = args.offset.unwrap_or(1);
        if start > total_lines {
            return Err(RebarError::InvalidInput(format!(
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
                "... ({remaining} more lines; showing {start}-{end} of {total_lines})\nNext: snapshot_read(path: \"{display_path}:{next_start}-{next_end}\")"
            ));
        }
        vec![(start, end)]
    };

    if matches!(selector.mode, ReadMode::Raw) {
        let mut raw_lines = Vec::new();
        for (start, end) in &ranges {
            for line_no in *start..=*end {
                raw_lines.push(parsed.lines[line_no - 1].as_str());
            }
        }
        return Ok(ToolResult::text(raw_lines.join("\n")));
    }

    if matches!(caller, ReadCaller::Model)
        && matches!(selector.mode, ReadMode::Tagged { full: false })
    {
        if let Some(existing) = store.get_snapshot(&canonical_file) {
            let snapshot_unchanged = existing.tag == parsed.tag
                && existing.lines == parsed.lines
                && existing.trailing_newline == parsed.trailing_newline;
            if snapshot_unchanged {
                if total_lines == 0 && existing.emitted_empty {
                    return Ok(ToolResult::text(format!(
                        "[{display_path}#{}] (empty file, unchanged since earlier read in this session; pass \"{display_path}:full\" to re-emit).",
                        parsed.tag
                    )));
                }
                if !ranges.is_empty()
                    && ranges.iter().all(|&(start, end)| {
                        (start..=end).all(|line_no| existing.emitted_lines.contains(&line_no))
                    })
                {
                    let range_desc = format_selector_ranges(&ranges);
                    return Ok(ToolResult::text(format!(
                        "[{display_path}#{}] lines {range_desc} unchanged since earlier read in this session (pass \"{display_path}:{range_desc}:full\" or \":raw\" to re-emit).",
                        parsed.tag
                    )));
                }
            }
        }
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

    store.record_read_snapshot(canonical_file, &parsed, &shown_lines, caller);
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
    Symbol(String),
    BeforeLine(LineRef),
    AfterLine(LineRef),
    AfterBlock(usize),
    BeforeBlock(usize),
    AfterSymbol(String),
    BeforeSymbol(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CutTarget {
    Range(usize, usize),
    Block(usize),
    Symbol(String),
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

fn parse_section_header(trimmed: &str) -> Option<RebarResult<(String, String)>> {
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return None;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let Some(hash_idx) = inner.rfind('#') else {
        return Some(Err(RebarError::InvalidInput(format!(
            "Invalid file header '{trimmed}': expected [path#4HEX] with a 4-character hex snapshot tag."
        ))));
    };
    let path = inner[..hash_idx].trim();
    let tag = inner[hash_idx + 1..].trim();
    if path.is_empty() {
        return Some(Err(RebarError::InvalidInput(format!(
            "Invalid file header '{trimmed}': missing file path before '#'."
        ))));
    }
    if tag.len() != 4 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(Err(RebarError::InvalidInput(format!(
            "Invalid snapshot tag '#{tag}' in header '{trimmed}': expected 4 hex characters."
        ))));
    }
    Some(Ok((path.to_string(), tag.to_ascii_uppercase())))
}

/// Extract the file path from the first `[path#TAG]` section header in a `block_edit` payload,
/// if present and syntactically valid.
pub(crate) fn extract_first_edit_section_path(input: &str) -> Option<String> {
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        return match parse_section_header(trimmed) {
            Some(Ok((path, _tag))) => Some(path),
            _ => None,
        };
    }
    None
}

fn parse_register_name(token: &str) -> RebarResult<String> {
    let Some(name) = token.strip_prefix('@') else {
        return Err(RebarError::InvalidInput(format!(
            "Expected register name starting with '@', got '{token}'."
        )));
    };
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(RebarError::InvalidInput(format!(
            "Invalid register name '{token}': use @[A-Za-z0-9_-]+."
        )));
    }
    Ok(name.to_string())
}

fn parse_line_ref(token: &str, context: &str) -> RebarResult<LineRef> {
    if token == "$" {
        Ok(LineRef::Eof)
    } else {
        Ok(LineRef::Number(parse_positive_usize(token, context)?))
    }
}

fn parse_symbol_target(raw: &str, context: &str) -> RebarResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RebarError::InvalidInput(format!(
            "Symbol name after 'sym:' must be non-empty in '{context}'."
        )));
    }
    if trimmed.starts_with(':')
        || trimmed.ends_with(':')
        || trimmed.starts_with('.')
        || trimmed.ends_with('.')
    {
        return Err(RebarError::InvalidInput(format!(
            "Invalid symbol name '{trimmed}' in '{context}'."
        )));
    }
    Ok(trimmed.to_string())
}

fn parse_put_target(token: &str) -> RebarResult<PutTarget> {
    if let Some(rest) = token.strip_prefix('<') {
        if let Some(sym) = rest.strip_prefix("sym:") {
            return Ok(PutTarget::BeforeSymbol(parse_symbol_target(sym, token)?));
        }
        if let Some(block_str) = rest.strip_suffix('*') {
            return Ok(PutTarget::BeforeBlock(parse_positive_usize(
                block_str, token,
            )?));
        }
        return Ok(PutTarget::BeforeLine(parse_line_ref(rest, token)?));
    }
    if let Some(rest) = token.strip_prefix('>') {
        if let Some(sym) = rest.strip_prefix("sym:") {
            return Ok(PutTarget::AfterSymbol(parse_symbol_target(sym, token)?));
        }
        if let Some(block_str) = rest.strip_suffix('*') {
            return Ok(PutTarget::AfterBlock(parse_positive_usize(
                block_str, token,
            )?));
        }
        return Ok(PutTarget::AfterLine(parse_line_ref(rest, token)?));
    }
    if let Some(sym) = token.strip_prefix("sym:") {
        return Ok(PutTarget::Symbol(parse_symbol_target(sym, token)?));
    }
    if let Some(block_str) = token.strip_suffix('*') {
        return Ok(PutTarget::Block(parse_positive_usize(block_str, token)?));
    }
    if let Some((start_str, end_str)) = token.split_once(".=") {
        let start = parse_positive_usize(start_str, token)?;
        let end = parse_positive_usize(end_str, token)?;
        if end < start {
            return Err(RebarError::InvalidInput(format!(
                "Invalid line range '{token}': end line {end} is less than start line {start}."
            )));
        }
        return Ok(PutTarget::Range(start, end));
    }
    let single = parse_positive_usize(token, token)?;
    Ok(PutTarget::Range(single, single))
}

fn parse_cut_target(token: &str) -> RebarResult<CutTarget> {
    if let Some(sym) = token.strip_prefix("sym:") {
        return Ok(CutTarget::Symbol(parse_symbol_target(sym, token)?));
    }
    if let Some(block_str) = token.strip_suffix('*') {
        return Ok(CutTarget::Block(parse_positive_usize(block_str, token)?));
    }
    if let Some((start_str, end_str)) = token.split_once(".=") {
        let start = parse_positive_usize(start_str, token)?;
        let end = parse_positive_usize(end_str, token)?;
        if end < start {
            return Err(RebarError::InvalidInput(format!(
                "Invalid line range '{token}': end line {end} is less than start line {start}."
            )));
        }
        return Ok(CutTarget::Range(start, end));
    }
    let single = parse_positive_usize(token, token)?;
    Ok(CutTarget::Range(single, single))
}

fn parse_mv_destination(rest: &str) -> RebarResult<String> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return Err(RebarError::InvalidInput(
            "MV requires a destination path.".to_string(),
        ));
    }
    if let Some(inner) = trimmed.strip_prefix('"') {
        let Some(body) = inner.strip_suffix('"') else {
            return Err(RebarError::InvalidInput(format!(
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
                        return Err(RebarError::InvalidInput(format!(
                            "Dangling escape in 'MV {trimmed}'."
                        )));
                    }
                }
            } else {
                out.push(ch);
            }
        }
        if out.trim().is_empty() {
            return Err(RebarError::InvalidInput(
                "MV destination path must be non-empty.".to_string(),
            ));
        }
        return Ok(out);
    }
    if let Some(inner) = trimmed.strip_prefix('\'') {
        let Some(body) = inner.strip_suffix('\'') else {
            return Err(RebarError::InvalidInput(format!(
                "Unterminated single-quoted destination in 'MV {trimmed}'."
            )));
        };
        if body.trim().is_empty() {
            return Err(RebarError::InvalidInput(
                "MV destination path must be non-empty.".to_string(),
            ));
        }
        return Ok(body.to_string());
    }
    if trimmed.contains(char::is_whitespace) {
        return Err(RebarError::InvalidInput(format!(
            "MV destination with spaces must be quoted: MV \"{trimmed}\"."
        )));
    }
    Ok(trimmed.to_string())
}

fn parse_patch_document(input: &str) -> RebarResult<Vec<FileSection>> {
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
            return Err(RebarError::InvalidInput(format!(
                "Edit command on line {line_no} appeared before any [path#TAG] file header."
            )));
        };

        if raw_line.starts_with('+') {
            return Err(RebarError::InvalidInput(format!(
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
            return Err(RebarError::InvalidInput(format!(
                "MV on line {line_no} requires a destination path."
            )));
        }

        if let Some(rest) = trimmed
            .strip_prefix("CUT ")
            .or_else(|| trimmed.strip_prefix("CUT\t"))
        {
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            if tokens.is_empty() || tokens.len() > 2 {
                return Err(RebarError::InvalidInput(format!(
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
                    return Err(RebarError::InvalidInput(format!(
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
                            | PutTarget::AfterSymbol(_)
                            | PutTarget::BeforeSymbol(_)
                    )
                {
                    return Err(RebarError::InvalidInput(format!(
                        "Insert command '{trimmed}' on line {line_no} has no '+' body lines."
                    )));
                }
                current.ops.push(EditOp::PutInline { target, body });
                continue;
            } else {
                let tokens: Vec<&str> = rest.split_whitespace().collect();
                if tokens.is_empty() || tokens.len() > 2 {
                    return Err(RebarError::InvalidInput(format!(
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

        return Err(RebarError::InvalidInput(format!(
            "Unrecognized edit command on line {line_no}: '{trimmed}'. Body lines after 'PUT ...:' must begin with '+'."
        )));
    }

    if sections.is_empty() {
        return Err(RebarError::InvalidInput(
            "Edit payload contains no [path#TAG] file sections.".to_string(),
        ));
    }

    for section in &sections {
        if section.ops.is_empty() {
            return Err(RebarError::InvalidInput(format!(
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
) -> RebarResult<usize> {
    if start_line == 0 || start_line > lines.len() {
        return Err(RebarError::InvalidInput(format!(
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

fn resolve_markdown_block(lines: &[String], start_line: usize) -> RebarResult<usize> {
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
        return Err(RebarError::InvalidInput(format!(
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
        return Err(RebarError::InvalidInput(format!(
            "Unclosed Markdown fenced code block starting at line {start_line}."
        )));
    }

    Err(RebarError::InvalidInput(format!(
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
    matches!(
        kind,
        "comment" | "line_comment" | "block_comment" | "multiline_comment"
    )
}

fn resolve_ast_block(lang: SupportLang, lines: &[String], start_line: usize) -> RebarResult<usize> {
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
                            attribute_extended_end = Some(
                                attribute_extended_end.map_or(sib_end, |prev| prev.max(sib_end)),
                            );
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

    Err(RebarError::InvalidInput(format!(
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

fn resolve_fallback_block(lines: &[String], start_line: usize) -> RebarResult<usize> {
    let idx = start_line - 1;
    let first = &lines[idx];
    if first.trim().is_empty() {
        return Err(RebarError::InvalidInput(format!(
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
        return Err(RebarError::InvalidInput(format!(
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

    Err(RebarError::InvalidInput(format!(
        "Line {start_line} does not start a multi-line structural block; use PUT {start_line}.={start_line}: for a single line."
    )))
}

// ============================================================================
// Unified AST & Markdown symbol extraction (`:outline` and `block_edit` `sym:`)
// ============================================================================

#[derive(Debug, Clone)]
struct ExtractedSymbol {
    kind_label: &'static str,
    name: String,
    qualified_name: String,
    block_start: usize,
    block_end: usize,
    depth: usize,
    is_public: bool,
    signature: String,
    sym_addressable: bool,
}

#[derive(Debug)]
enum FileSymbolsResult {
    Supported(Vec<ExtractedSymbol>),
    Unsupported,
}

fn infer_edit_lang(path: &Path) -> Option<SupportLang> {
    if let Some(lang) = <SupportLang as Language>::from_path(path) {
        return Some(lang);
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "mts" | "cts" => Some(SupportLang::TypeScript),
        "mjs" | "cjs" | "jsx" => Some(SupportLang::JavaScript),
        "pyi" => Some(SupportLang::Python),
        "zsh" => Some(SupportLang::Bash),
        "kts" => Some(SupportLang::Kotlin),
        "exs" => Some(SupportLang::Elixir),
        "sol" => Some(SupportLang::Solidity),
        "sc" => Some(SupportLang::Scala),
        _ => None,
    }
}

fn is_outline_supported_lang(lang: SupportLang) -> bool {
    !matches!(
        lang,
        SupportLang::Json
            | SupportLang::Yaml
            | SupportLang::Html
            | SupportLang::Css
            | SupportLang::Markdown
    )
}

fn format_outline_signature(line: &str) -> String {
    let trimmed = line.trim();
    let mut chars = trimmed.chars();
    let prefix: String = chars.by_ref().take(MAX_OUTLINE_SIG_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn parse_atx_heading(line: &str) -> Option<(usize, String)> {
    let level = parse_atx_heading_level(line)?;
    let trimmed = line.trim_start();
    let after_hashes = trimmed[level..].trim();
    let stripped = after_hashes.trim_end_matches('#');
    let title = if stripped.len() < after_hashes.len()
        && (stripped.is_empty() || stripped.ends_with([' ', '\t']))
    {
        stripped.trim_end()
    } else {
        after_hashes
    };
    Some((level, title.to_string()))
}

fn markdown_heading_kind(level: usize) -> &'static str {
    match level {
        1 => "h1",
        2 => "h2",
        3 => "h3",
        4 => "h4",
        5 => "h5",
        _ => "h6",
    }
}

fn extract_markdown_symbols(lines: &[String]) -> Vec<ExtractedSymbol> {
    let mut headings: Vec<(usize, usize, String, String)> = Vec::new();
    let mut active_fence: Option<(u8, usize)> = None;

    for (idx, line) in lines.iter().enumerate() {
        if let Some((fc, flen)) = active_fence {
            if is_closing_fence(line, fc, flen) {
                active_fence = None;
            }
            continue;
        }
        if let Some(fence) = parse_fence_marker(line) {
            active_fence = Some(fence);
            continue;
        }
        if let Some((level, title)) = parse_atx_heading(line) {
            headings.push((idx + 1, level, title, format_outline_signature(line)));
        }
    }

    let mut out = Vec::with_capacity(headings.len());
    let mut scope_stack: Vec<(usize, String)> = Vec::new();

    for (i, (start_line, level, title, signature)) in headings.iter().enumerate() {
        let block_end = headings[i + 1..]
            .iter()
            .find(|(_, next_level, _, _)| *next_level <= *level)
            .map(|(next_line, _, _, _)| next_line.saturating_sub(1))
            .unwrap_or(lines.len())
            .max(*start_line);

        while let Some(&(top_level, _)) = scope_stack.last() {
            if top_level >= *level {
                scope_stack.pop();
            } else {
                break;
            }
        }

        let display_title = if title.is_empty() {
            "(untitled)".to_string()
        } else {
            title.clone()
        };
        let qualified_name = if scope_stack.is_empty() {
            display_title.clone()
        } else {
            let mut parts: Vec<&str> = scope_stack.iter().map(|(_, s)| s.as_str()).collect();
            parts.push(&display_title);
            parts.join("::")
        };
        let depth = scope_stack.len();
        let sym_addressable = !title.is_empty()
            && !title.contains(char::is_whitespace)
            && !qualified_name.contains(char::is_whitespace);

        out.push(ExtractedSymbol {
            kind_label: markdown_heading_kind(*level),
            name: display_title.clone(),
            qualified_name,
            block_start: *start_line,
            block_end,
            depth,
            is_public: *level <= 2,
            signature: signature.clone(),
            sym_addressable,
        });

        scope_stack.push((*level, display_title));
    }

    out
}

fn is_outer_attribute_or_decorator_kind(kind: &str) -> bool {
    matches!(
        kind,
        "attribute_item"
            | "attribute"
            | "attribute_list"
            | "decorator"
            | "annotation"
            | "marker_annotation"
    )
}

fn is_standalone_on_line(
    source: &str,
    line_starts: &[usize],
    line_1based: usize,
    byte_start: usize,
) -> bool {
    let Some(&line_byte_start) = line_starts.get(line_1based.saturating_sub(1)) else {
        return false;
    };
    if byte_start < line_byte_start || byte_start > source.len() {
        return false;
    }
    source[line_byte_start..byte_start]
        .chars()
        .all(char::is_whitespace)
}

fn is_excluded_preamble_comment(lang: SupportLang, sib_start: usize, text: &str) -> bool {
    let trimmed = text.trim_start();
    // Never attach Unix shebang (`#!...`) on line 1 to the first declaration.
    if sib_start == 1 && trimmed.starts_with("#!") {
        return true;
    }
    // Never sweep module-level Rust inner doc comments (`//!`, `/*!`) into the first item;
    // allow Doxygen `//!` / `/*!` item docs in C/C++.
    lang == SupportLang::Rust && (trimmed.starts_with("//!") || trimmed.starts_with("/*!"))
}

fn find_attached_attr_start_line<D: ast_grep_core::Doc>(
    lang: SupportLang,
    source: &str,
    line_starts: &[usize],
    siblings: &[ast_grep_core::Node<'_, D>],
    decl_idx: usize,
    decl_start_line: usize,
) -> usize {
    let mut earliest_line = decl_start_line;
    let mut reached_start = true;
    let mut i = decl_idx;
    while i > 0 {
        i -= 1;
        let kind = siblings[i].kind();
        let kind_str = kind.as_ref();
        let sib_range = siblings[i].range();
        let Some((sib_start, sib_end)) = range_to_lines_1(source, line_starts, sib_range.clone())
        else {
            reached_start = false;
            break;
        };

        let standalone = is_standalone_on_line(source, line_starts, sib_start, sib_range.start);
        let preceded_same_line_attachable = !standalone && i > 0 && {
            let pk = siblings[i - 1].kind();
            let pks = pk.as_ref();
            (is_outer_attribute_or_decorator_kind(pks) || is_comment_kind(pks))
                && range_to_lines_1(source, line_starts, siblings[i - 1].range())
                    .is_some_and(|(_, prev_end)| prev_end == sib_start)
        };

        if is_outer_attribute_or_decorator_kind(kind_str) {
            if standalone {
                earliest_line = sib_start;
                continue;
            }
            if preceded_same_line_attachable {
                // Another attribute or comment shares this line before us (e.g. `#[A] #[B]`):
                // defer moving `earliest_line` until the leftmost sibling on this line passes.
                continue;
            }
            reached_start = false;
            break;
        }
        if is_comment_kind(kind_str) {
            if !standalone {
                if preceded_same_line_attachable {
                    // Trailing comment on an attribute line (e.g. `#[allow(...)] // reason`) or
                    // second comment on the same line: keep walking left without moving
                    // `earliest_line` so an earlier attribute still attaches while a preceding
                    // code statement (`const A = 1; // note`) still breaks.
                    continue;
                }
                reached_start = false;
                break;
            }
            if is_excluded_preamble_comment(lang, sib_start, siblings[i].text().as_ref()) {
                reached_start = false;
                break;
            }
            if sib_end.saturating_add(1) >= earliest_line {
                earliest_line = sib_start;
                continue;
            }
            reached_start = false;
            break;
        }
        reached_start = false;
        break;
    }

    // In tree-sitter Python and Ruby, comments immediately before the first member of a class or
    // module body sit as preceding siblings of the body container (`block` / `body_statement`)
    // rather than inside it. Continue upward over those contiguous standalone comments.
    if reached_start && matches!(lang, SupportLang::Python | SupportLang::Ruby) {
        if let Some(body) = siblings.get(decl_idx).and_then(|n| n.parent()) {
            if matches!(body.kind().as_ref(), "block" | "body_statement") {
                let mut cursor = body.prev();
                while let Some(sib) = cursor {
                    cursor = sib.prev();
                    if !sib.is_named() {
                        continue;
                    }
                    let kind = sib.kind();
                    if !is_comment_kind(kind.as_ref()) {
                        break;
                    }
                    let sib_range = sib.range();
                    let Some((sib_start, sib_end)) =
                        range_to_lines_1(source, line_starts, sib_range.clone())
                    else {
                        break;
                    };
                    if !is_standalone_on_line(source, line_starts, sib_start, sib_range.start) {
                        break;
                    }
                    if is_excluded_preamble_comment(lang, sib_start, sib.text().as_ref()) {
                        break;
                    }
                    if sib_end.saturating_add(1) >= earliest_line {
                        earliest_line = sib_start;
                        continue;
                    }
                    break;
                }
            }
        }
    }

    earliest_line
}

fn preceding_attrs_contain<D: ast_grep_core::Doc>(
    siblings: &[ast_grep_core::Node<'_, D>],
    decl_idx: usize,
    needle: &str,
) -> bool {
    let mut i = decl_idx;
    while i > 0 {
        i -= 1;
        let kind = siblings[i].kind();
        let kind_str = kind.as_ref();
        if is_outer_attribute_or_decorator_kind(kind_str) {
            if siblings[i].text().contains(needle) {
                return true;
            }
            continue;
        }
        if is_comment_kind(kind_str) {
            continue;
        }
        break;
    }
    false
}

fn has_child_kind<D: ast_grep_core::Doc>(node: &ast_grep_core::Node<'_, D>, target: &str) -> bool {
    node.named_children().any(|c| c.kind().as_ref() == target)
}

fn field_text<D: ast_grep_core::Doc>(
    node: &ast_grep_core::Node<'_, D>,
    field: &str,
) -> Option<String> {
    let child = node.field(field)?;
    let text = child.text();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn first_child_of_kinds_text<D: ast_grep_core::Doc>(
    node: &ast_grep_core::Node<'_, D>,
    kinds: &[&str],
) -> Option<String> {
    for child in node.named_children() {
        let k = child.kind();
        if kinds.contains(&k.as_ref()) {
            let text = child.text();
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn extract_rust_type_name<D: ast_grep_core::Doc>(
    node: &ast_grep_core::Node<'_, D>,
) -> Option<String> {
    let kind = node.kind();
    match kind.as_ref() {
        "type_identifier" | "primitive_type" => {
            let t = node.text();
            let trimmed = t.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        "generic_type" => node
            .field("type")
            .and_then(|inner| extract_rust_type_name(&inner)),
        "scoped_type_identifier" => node
            .field("name")
            .and_then(|inner| extract_rust_type_name(&inner)),
        "reference_type" | "pointer_type" | "parenthesized_type" => node
            .field("type")
            .and_then(|inner| extract_rust_type_name(&inner))
            .or_else(|| {
                node.named_children()
                    .find(|c| {
                        c.kind().as_ref() != "lifetime" && c.kind().as_ref() != "mutable_specifier"
                    })
                    .and_then(|inner| extract_rust_type_name(&inner))
            }),
        _ => {
            let text = node.text();
            let before_generics = text.split('<').next().unwrap_or(text.as_ref()).trim();
            let cleaned = before_generics
                .trim_start_matches('&')
                .trim_start_matches("mut ")
                .trim_start_matches("dyn ")
                .trim();
            let short = cleaned.rsplit("::").next().unwrap_or(cleaned).trim();
            (!short.is_empty()).then(|| short.to_string())
        }
    }
}

fn extract_go_receiver_type<D: ast_grep_core::Doc>(
    receiver: &ast_grep_core::Node<'_, D>,
) -> Option<String> {
    for node in receiver.dfs() {
        let k = node.kind();
        if k.as_ref() == "type_identifier" {
            let t = node.text();
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn extract_c_declarator_name<D: ast_grep_core::Doc>(
    decl: &ast_grep_core::Node<'_, D>,
) -> Option<(String, Option<String>)> {
    let kind = decl.kind();
    match kind.as_ref() {
        "identifier" | "field_identifier" | "destructor_name" | "operator_name" => {
            let name = decl.text().trim().to_string();
            (!name.is_empty()).then_some((name, None))
        }
        "qualified_identifier" => {
            let full = decl.text().trim().to_string();
            let short = full.rsplit("::").next().unwrap_or(&full).trim().to_string();
            if short.is_empty() {
                None
            } else {
                Some((short, Some(full)))
            }
        }
        "function_declarator"
        | "pointer_declarator"
        | "reference_declarator"
        | "parenthesized_declarator"
        | "array_declarator"
        | "attributed_declarator" => decl
            .field("declarator")
            .and_then(|inner| extract_c_declarator_name(&inner)),
        _ => None,
    }
}

fn ts_method_is_private<D: ast_grep_core::Doc>(
    node: &ast_grep_core::Node<'_, D>,
    name: &str,
) -> bool {
    if name.starts_with('#') {
        return true;
    }
    for child in node.named_children() {
        if child.kind().as_ref() == "accessibility_modifier" {
            let t = child.text();
            if matches!(t.trim(), "private" | "protected") {
                return true;
            }
        }
    }
    false
}

fn modifiers_are_public<D: ast_grep_core::Doc>(node: &ast_grep_core::Node<'_, D>) -> bool {
    for child in node.named_children() {
        let k = child.kind();
        if matches!(
            k.as_ref(),
            "modifiers" | "visibility_modifier" | "modifier" | "access_modifier"
        ) {
            let t = child.text();
            if t.contains("public") || t.contains("open") || t.contains("export") {
                return true;
            }
            if t.contains("private") || t.contains("protected") || t.contains("internal") {
                return false;
            }
        }
    }
    let head = node.text();
    let first_line = head.lines().next().unwrap_or("");
    first_line.contains("public ")
}

struct SymbolExtractor<'a> {
    lang: SupportLang,
    source: &'a str,
    line_starts: Vec<usize>,
    lines: &'a [String],
    scope: Vec<String>,
    out: Vec<ExtractedSymbol>,
}

impl<'a> SymbolExtractor<'a> {
    fn new(lang: SupportLang, source: &'a str, lines: &'a [String]) -> Self {
        Self {
            lang,
            source,
            line_starts: compute_line_starts(source),
            lines,
            scope: Vec::new(),
            out: Vec::new(),
        }
    }

    fn qualify(&self, name: &str) -> String {
        if self.scope.is_empty() {
            name.to_string()
        } else {
            format!("{}::{name}", self.scope.join("::"))
        }
    }

    fn line_range(&self, range: std::ops::Range<usize>) -> Option<(usize, usize)> {
        range_to_lines_1(self.source, &self.line_starts, range)
    }

    fn attached_start_line<D: ast_grep_core::Doc>(
        &self,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        decl_start: usize,
    ) -> usize {
        find_attached_attr_start_line(
            self.lang,
            self.source,
            &self.line_starts,
            siblings,
            idx,
            decl_start,
        )
    }

    fn pick_sig_line(
        &self,
        decl_start: usize,
        name_line: Option<usize>,
        block_end: usize,
    ) -> usize {
        if let Some(line) = self.lines.get(decl_start.saturating_sub(1)) {
            let t = line.trim_start();
            if (t.starts_with('@') || t.starts_with("#[") || t.starts_with('['))
                && name_line.is_some_and(|nl| nl >= decl_start && nl <= block_end)
            {
                if let Some(nl) = name_line {
                    return nl;
                }
            }
        }
        decl_start
    }

    #[allow(clippy::too_many_arguments)]
    fn push_symbol(
        &mut self,
        kind_label: &'static str,
        name: String,
        qualified_name: String,
        block_start: usize,
        block_end: usize,
        sig_line: usize,
        depth: usize,
        is_public: bool,
        sym_addressable: bool,
    ) {
        let signature = self
            .lines
            .get(sig_line.saturating_sub(1))
            .map(|l| format_outline_signature(l))
            .unwrap_or_default();
        self.out.push(ExtractedSymbol {
            kind_label,
            name,
            qualified_name,
            block_start,
            block_end,
            depth,
            is_public,
            signature,
            sym_addressable,
        });
    }

    fn visit_children<D: ast_grep_core::Doc>(
        &mut self,
        parent: &ast_grep_core::Node<'_, D>,
        depth: usize,
        in_trait_impl: bool,
    ) {
        let children: Vec<ast_grep_core::Node<'_, D>> = parent.named_children().collect();
        for (idx, child) in children.iter().enumerate() {
            match self.lang {
                SupportLang::Rust => {
                    self.visit_rust_node(child, &children, idx, depth, in_trait_impl);
                }
                SupportLang::TypeScript | SupportLang::Tsx | SupportLang::JavaScript => {
                    self.visit_ts_node(child, &children, idx, None, false, depth);
                }
                SupportLang::Python => {
                    self.visit_python_node(child, &children, idx, depth);
                }
                SupportLang::Go => {
                    self.visit_go_node(child, &children, idx, depth);
                }
                SupportLang::C | SupportLang::Cpp => {
                    self.visit_c_cpp_node(child, &children, idx, None, depth);
                }
                SupportLang::Java => {
                    self.visit_java_node(child, &children, idx, depth);
                }
                SupportLang::CSharp => {
                    self.visit_csharp_node(child, &children, idx, depth);
                }
                SupportLang::Ruby => {
                    self.visit_ruby_node(child, &children, idx, depth);
                }
                SupportLang::Swift => {
                    self.visit_swift_node(child, &children, idx, depth);
                }
                SupportLang::Kotlin => {
                    self.visit_kotlin_node(child, &children, idx, depth);
                }
                SupportLang::Php => {
                    self.visit_php_node(child, &children, idx, depth);
                }
                _ => {
                    self.visit_generic_node(child, &children, idx, depth);
                }
            }
        }
    }

    fn visit_rust_node<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        depth: usize,
        in_trait_impl: bool,
    ) {
        let kind = node.kind();
        let kind_str = kind.as_ref();
        let Some((decl_start, block_end)) = self.line_range(node.range()) else {
            return;
        };
        let block_start = self.attached_start_line(siblings, idx, decl_start);

        match kind_str {
            "function_item" | "function_signature_item" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let is_public = in_trait_impl
                    || kind_str == "function_signature_item"
                    || has_child_kind(node, "visibility_modifier");
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "fn",
                    name,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
            }
            "struct_item" | "enum_item" | "type_item" | "const_item" | "static_item" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let label = match kind_str {
                    "struct_item" => "struct",
                    "enum_item" => "enum",
                    "type_item" => "type",
                    "const_item" => "const",
                    _ => "static",
                };
                let is_public = in_trait_impl || has_child_kind(node, "visibility_modifier");
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
            }
            "macro_definition" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let is_public = preceding_attrs_contain(siblings, idx, "macro_export");
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "macro",
                    name,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
            }
            "trait_item" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let is_public = has_child_kind(node, "visibility_modifier");
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "trait",
                    name.clone(),
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
                if let Some(body) = node.field("body") {
                    self.scope.push(name);
                    self.visit_children(&body, depth + 1, true);
                    self.scope.pop();
                }
            }
            "mod_item" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let is_public = has_child_kind(node, "visibility_modifier");
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "mod",
                    name.clone(),
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
                if let Some(body) = node.field("body") {
                    self.scope.push(name);
                    self.visit_children(&body, depth + 1, false);
                    self.scope.pop();
                }
            }
            "impl_item" => {
                let Some(type_name) = node.field("type").and_then(|t| extract_rust_type_name(&t))
                else {
                    return;
                };
                let trait_name = node.field("trait").and_then(|t| extract_rust_type_name(&t));
                let label_name = match &trait_name {
                    Some(tr) => format!("{tr} for {type_name}"),
                    None => type_name.clone(),
                };
                let qualified = self.qualify(&label_name);
                self.push_symbol(
                    "impl",
                    label_name,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    trait_name.is_some(),
                    false,
                );
                if let Some(body) = node.field("body") {
                    self.scope.push(type_name);
                    self.visit_children(&body, depth + 1, trait_name.is_some());
                    self.scope.pop();
                }
            }
            _ => {}
        }
    }

    fn visit_ts_node<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        outer_span: Option<(usize, usize)>,
        exported: bool,
        depth: usize,
    ) {
        let kind = node.kind();
        let kind_str = kind.as_ref();
        let Some((decl_start, decl_end)) = self.line_range(node.range()) else {
            return;
        };
        let attached_start = if outer_span.is_none() {
            self.attached_start_line(siblings, idx, decl_start)
        } else {
            decl_start
        };
        let (block_start, block_end) = outer_span.unwrap_or((attached_start, decl_end));

        match kind_str {
            "export_statement" => {
                let inner = node.field("declaration").or_else(|| {
                    node.named_children().find(|c| {
                        matches!(
                            c.kind().as_ref(),
                            "function_declaration"
                                | "generator_function_declaration"
                                | "class_declaration"
                                | "abstract_class_declaration"
                                | "interface_declaration"
                                | "type_alias_declaration"
                                | "enum_declaration"
                                | "lexical_declaration"
                                | "variable_declaration"
                                | "internal_module"
                                | "module"
                                | "ambient_declaration"
                        )
                    })
                });
                if let Some(decl) = inner {
                    self.visit_ts_node(
                        &decl,
                        siblings,
                        idx,
                        Some((block_start, block_end)),
                        true,
                        depth,
                    );
                }
            }
            "ambient_declaration" => {
                if let Some(decl) = node.named_children().find(|c| {
                    matches!(
                        c.kind().as_ref(),
                        "function_declaration"
                            | "class_declaration"
                            | "abstract_class_declaration"
                            | "interface_declaration"
                            | "type_alias_declaration"
                            | "enum_declaration"
                            | "internal_module"
                            | "module"
                    )
                }) {
                    self.visit_ts_node(
                        &decl,
                        siblings,
                        idx,
                        Some((block_start, block_end)),
                        exported,
                        depth,
                    );
                }
            }
            "function_declaration" | "generator_function_declaration" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let name_line = node
                    .field("name")
                    .and_then(|n| self.line_range(n.range()))
                    .map(|(s, _)| s);
                let sig_line = self.pick_sig_line(decl_start, name_line, block_end);
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "fn",
                    name,
                    qualified,
                    block_start,
                    block_end,
                    sig_line,
                    depth,
                    exported,
                    true,
                );
            }
            "class_declaration" | "abstract_class_declaration" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let name_line = node
                    .field("name")
                    .and_then(|n| self.line_range(n.range()))
                    .map(|(s, _)| s);
                let sig_line = self.pick_sig_line(decl_start, name_line, block_end);
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "class",
                    name.clone(),
                    qualified,
                    block_start,
                    block_end,
                    sig_line,
                    depth,
                    exported,
                    true,
                );
                if let Some(body) = node.field("body") {
                    self.scope.push(name);
                    self.visit_children(&body, depth + 1, false);
                    self.scope.pop();
                }
            }
            "interface_declaration" | "type_alias_declaration" | "enum_declaration" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let label = match kind_str {
                    "interface_declaration" => "interface",
                    "type_alias_declaration" => "type",
                    _ => "enum",
                };
                let sig_line = self.pick_sig_line(decl_start, None, block_end);
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name,
                    qualified,
                    block_start,
                    block_end,
                    sig_line,
                    depth,
                    exported,
                    true,
                );
            }
            "internal_module" | "module" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let clean_name = name.trim_matches(['"', '\'']).to_string();
                if clean_name.is_empty() {
                    return;
                }
                let qualified = self.qualify(&clean_name);
                self.push_symbol(
                    "mod",
                    clean_name.clone(),
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    exported,
                    true,
                );
                if let Some(body) = node.field("body") {
                    self.scope.push(clean_name);
                    self.visit_children(&body, depth + 1, false);
                    self.scope.pop();
                }
            }
            "method_definition" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let name_line = node
                    .field("name")
                    .and_then(|n| self.line_range(n.range()))
                    .map(|(s, _)| s);
                let sig_line = self.pick_sig_line(decl_start, name_line, block_end);
                let is_public = !ts_method_is_private(node, &name);
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "method",
                    name,
                    qualified,
                    block_start,
                    block_end,
                    sig_line,
                    depth,
                    is_public,
                    true,
                );
            }
            "public_field_definition" | "field_definition" => {
                let is_fn_val = node.field("value").is_some_and(|v| {
                    matches!(
                        v.kind().as_ref(),
                        "arrow_function" | "function_expression" | "function"
                    )
                });
                if !is_fn_val {
                    return;
                }
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let is_public = !ts_method_is_private(node, &name);
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "method",
                    name,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
            }
            "lexical_declaration" | "variable_declaration" => {
                if !exported && depth > 0 {
                    return;
                }
                let declarators: Vec<ast_grep_core::Node<'_, D>> = node
                    .named_children()
                    .filter(|c| c.kind().as_ref() == "variable_declarator")
                    .collect();
                let single = declarators.len() == 1;
                for decl in declarators {
                    let Some(val) = decl.field("value") else {
                        continue;
                    };
                    if !matches!(
                        val.kind().as_ref(),
                        "arrow_function"
                            | "function_expression"
                            | "function"
                            | "generator_function"
                    ) {
                        continue;
                    }
                    let Some(name_node) = decl.field("name") else {
                        continue;
                    };
                    if name_node.kind().as_ref() != "identifier" {
                        continue;
                    }
                    let name = name_node.text().trim().to_string();
                    if name.is_empty() {
                        continue;
                    }
                    let (s_start, s_end) = if single {
                        (block_start, block_end)
                    } else if let Some(r) = self.line_range(decl.range()) {
                        r
                    } else {
                        continue;
                    };
                    let sig_line = if single { decl_start } else { s_start };
                    let qualified = self.qualify(&name);
                    self.push_symbol(
                        "fn", name, qualified, s_start, s_end, sig_line, depth, exported, true,
                    );
                }
            }
            _ => {}
        }
    }

    fn visit_python_node<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        depth: usize,
    ) {
        let kind = node.kind();
        match kind.as_ref() {
            "decorated_definition" => {
                let Some((outer_start, outer_end)) = self.line_range(node.range()) else {
                    return;
                };
                let block_start = self.attached_start_line(siblings, idx, outer_start);
                let inner = node.field("definition").or_else(|| {
                    node.named_children().find(|c| {
                        matches!(
                            c.kind().as_ref(),
                            "function_definition" | "class_definition"
                        )
                    })
                });
                if let Some(def) = inner {
                    self.visit_python_def(&def, Some((block_start, outer_end)), depth);
                }
            }
            "function_definition" | "class_definition" => {
                let Some((decl_start, decl_end)) = self.line_range(node.range()) else {
                    return;
                };
                let block_start = self.attached_start_line(siblings, idx, decl_start);
                self.visit_python_def(node, Some((block_start, decl_end)), depth);
            }
            _ => {}
        }
    }

    fn visit_python_def<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        outer_span: Option<(usize, usize)>,
        depth: usize,
    ) {
        let Some((decl_start, decl_end)) = self.line_range(node.range()) else {
            return;
        };
        let (block_start, block_end) = outer_span.unwrap_or((decl_start, decl_end));
        let Some(name) = field_text(node, "name") else {
            return;
        };
        let is_public = !name.starts_with('_') || name == "__init__";
        let qualified = self.qualify(&name);

        if node.kind().as_ref() == "class_definition" {
            self.push_symbol(
                "class",
                name.clone(),
                qualified,
                block_start,
                block_end,
                decl_start,
                depth,
                is_public,
                true,
            );
            if let Some(body) = node.field("body") {
                self.scope.push(name);
                self.visit_children(&body, depth + 1, false);
                self.scope.pop();
            }
        } else {
            let label = if self.scope.is_empty() {
                "fn"
            } else {
                "method"
            };
            self.push_symbol(
                label,
                name,
                qualified,
                block_start,
                block_end,
                decl_start,
                depth,
                is_public,
                true,
            );
        }
    }

    fn visit_go_node<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        depth: usize,
    ) {
        let kind = node.kind();
        let Some((decl_start, block_end)) = self.line_range(node.range()) else {
            return;
        };
        let block_start = self.attached_start_line(siblings, idx, decl_start);
        match kind.as_ref() {
            "function_declaration" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let is_public = name.chars().next().is_some_and(char::is_uppercase);
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "fn",
                    name,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
            }
            "method_declaration" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let recv = node
                    .field("receiver")
                    .and_then(|r| extract_go_receiver_type(&r));
                let qualified = match recv {
                    Some(r) => format!("{r}::{name}"),
                    None => self.qualify(&name),
                };
                let is_public = name.chars().next().is_some_and(char::is_uppercase);
                self.push_symbol(
                    "method",
                    name,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
            }
            "type_declaration" => {
                let specs: Vec<ast_grep_core::Node<'_, D>> = node
                    .named_children()
                    .filter(|c| matches!(c.kind().as_ref(), "type_spec" | "type_alias"))
                    .collect();
                let single = specs.len() == 1;
                for spec in specs {
                    let Some(name) = field_text(&spec, "name") else {
                        continue;
                    };
                    let (s_start, s_end, sig_line) = if single {
                        (block_start, block_end, decl_start)
                    } else if let Some((st, en)) = self.line_range(spec.range()) {
                        (st, en, st)
                    } else {
                        continue;
                    };
                    let label = match spec.field("type").map(|t| t.kind().into_owned()).as_deref() {
                        Some("struct_type") => "struct",
                        Some("interface_type") => "interface",
                        _ => "type",
                    };
                    let is_public = name.chars().next().is_some_and(char::is_uppercase);
                    let qualified = self.qualify(&name);
                    self.push_symbol(
                        label, name, qualified, s_start, s_end, sig_line, depth, is_public, true,
                    );
                }
            }
            _ => {}
        }
    }

    fn visit_c_cpp_node<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        outer_span: Option<(usize, usize)>,
        depth: usize,
    ) {
        let kind = node.kind();
        let Some((decl_start, decl_end)) = self.line_range(node.range()) else {
            return;
        };
        let (block_start, block_end) = match outer_span {
            Some(span) => span,
            None => (
                self.attached_start_line(siblings, idx, decl_start),
                decl_end,
            ),
        };

        match kind.as_ref() {
            "template_declaration" => {
                if let Some(inner) = node.named_children().find(|c| {
                    matches!(
                        c.kind().as_ref(),
                        "function_definition"
                            | "class_specifier"
                            | "struct_specifier"
                            | "declaration"
                    )
                }) {
                    self.visit_c_cpp_node(
                        &inner,
                        siblings,
                        idx,
                        Some((block_start, block_end)),
                        depth,
                    );
                }
            }
            "linkage_specification" => {
                if let Some(body) = node.field("body") {
                    self.visit_children(&body, depth, false);
                }
            }
            "namespace_definition" => {
                if let Some(name) = field_text(node, "name") {
                    let qualified = self.qualify(&name);
                    self.push_symbol(
                        "mod",
                        name.clone(),
                        qualified,
                        block_start,
                        block_end,
                        decl_start,
                        depth,
                        true,
                        true,
                    );
                    if let Some(body) = node.field("body") {
                        self.scope.push(name);
                        self.visit_children(&body, depth + 1, false);
                        self.scope.pop();
                    }
                } else if let Some(body) = node.field("body") {
                    self.visit_children(&body, depth, false);
                }
            }
            "struct_specifier" | "class_specifier" => {
                let (Some(name), Some(body)) = (field_text(node, "name"), node.field("body"))
                else {
                    return;
                };
                let label = if kind.as_ref() == "class_specifier" {
                    "class"
                } else {
                    "struct"
                };
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name.clone(),
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    true,
                    true,
                );
                self.scope.push(name);
                self.visit_children(&body, depth + 1, false);
                self.scope.pop();
            }
            "enum_specifier" => {
                if node.field("body").is_none() {
                    return;
                }
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "enum",
                    name,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    true,
                    true,
                );
            }
            "function_definition" => {
                let Some(declarator) = node.field("declarator") else {
                    return;
                };
                let Some((short, explicit_qual)) = extract_c_declarator_name(&declarator) else {
                    return;
                };
                let qualified = match explicit_qual {
                    Some(q) => self.qualify(&q),
                    None => self.qualify(&short),
                };
                let label = if !self.scope.is_empty() || qualified.contains("::") {
                    "method"
                } else {
                    "fn"
                };
                let is_public = !self
                    .lines
                    .get(decl_start.saturating_sub(1))
                    .is_some_and(|l| l.trim_start().starts_with("static "));
                self.push_symbol(
                    label,
                    short,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
            }
            _ => {}
        }
    }

    fn visit_java_node<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        depth: usize,
    ) {
        let kind = node.kind();
        let Some((decl_start, block_end)) = self.line_range(node.range()) else {
            return;
        };
        let block_start = self.attached_start_line(siblings, idx, decl_start);
        let name_line = node
            .field("name")
            .and_then(|n| self.line_range(n.range()))
            .map(|(s, _)| s);
        let sig_line = self.pick_sig_line(decl_start, name_line, block_end);

        match kind.as_ref() {
            "class_declaration"
            | "record_declaration"
            | "interface_declaration"
            | "annotation_type_declaration"
            | "enum_declaration" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let label = match kind.as_ref() {
                    "interface_declaration" | "annotation_type_declaration" => "interface",
                    "enum_declaration" => "enum",
                    _ => "class",
                };
                let is_public = modifiers_are_public(node);
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name.clone(),
                    qualified,
                    block_start,
                    block_end,
                    sig_line,
                    depth,
                    is_public,
                    true,
                );
                if let Some(body) = node.field("body") {
                    self.scope.push(name);
                    self.visit_children(&body, depth + 1, false);
                    self.scope.pop();
                }
            }
            "method_declaration" | "constructor_declaration" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let is_public = modifiers_are_public(node);
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "method",
                    name,
                    qualified,
                    block_start,
                    block_end,
                    sig_line,
                    depth,
                    is_public,
                    true,
                );
            }
            _ => {}
        }
    }

    fn visit_csharp_node<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        depth: usize,
    ) {
        let kind = node.kind();
        let Some((decl_start, block_end)) = self.line_range(node.range()) else {
            return;
        };
        let block_start = self.attached_start_line(siblings, idx, decl_start);
        let name_line = node
            .field("name")
            .and_then(|n| self.line_range(n.range()))
            .map(|(s, _)| s);
        let sig_line = self.pick_sig_line(decl_start, name_line, block_end);

        match kind.as_ref() {
            "namespace_declaration" | "file_scoped_namespace_declaration" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "mod",
                    name.clone(),
                    qualified,
                    block_start,
                    block_end,
                    sig_line,
                    depth,
                    true,
                    true,
                );
                if let Some(body) = node.field("body") {
                    self.scope.push(name);
                    self.visit_children(&body, depth + 1, false);
                    self.scope.pop();
                }
            }
            "class_declaration"
            | "record_declaration"
            | "struct_declaration"
            | "interface_declaration"
            | "enum_declaration" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let label = match kind.as_ref() {
                    "struct_declaration" => "struct",
                    "interface_declaration" => "interface",
                    "enum_declaration" => "enum",
                    _ => "class",
                };
                let is_public = modifiers_are_public(node);
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name.clone(),
                    qualified,
                    block_start,
                    block_end,
                    sig_line,
                    depth,
                    is_public,
                    true,
                );
                if let Some(body) = node.field("body") {
                    self.scope.push(name);
                    self.visit_children(&body, depth + 1, false);
                    self.scope.pop();
                }
            }
            "method_declaration" | "constructor_declaration" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let is_public = modifiers_are_public(node);
                let qualified = self.qualify(&name);
                self.push_symbol(
                    "method",
                    name,
                    qualified,
                    block_start,
                    block_end,
                    sig_line,
                    depth,
                    is_public,
                    true,
                );
            }
            _ => {}
        }
    }

    fn visit_ruby_node<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        depth: usize,
    ) {
        let kind = node.kind();
        let Some((decl_start, block_end)) = self.line_range(node.range()) else {
            return;
        };
        let block_start = self.attached_start_line(siblings, idx, decl_start);
        match kind.as_ref() {
            "module" | "class" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let label = if kind.as_ref() == "module" {
                    "mod"
                } else {
                    "class"
                };
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name.clone(),
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    true,
                    true,
                );
                if let Some(body) = node.field("body") {
                    self.scope.push(name);
                    self.visit_children(&body, depth + 1, false);
                    self.scope.pop();
                }
            }
            "method" | "singleton_method" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let label = if self.scope.is_empty() {
                    "fn"
                } else {
                    "method"
                };
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    true,
                    true,
                );
            }
            _ => {}
        }
    }

    fn visit_swift_node<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        depth: usize,
    ) {
        let kind = node.kind();
        let Some((decl_start, block_end)) = self.line_range(node.range()) else {
            return;
        };
        let block_start = self.attached_start_line(siblings, idx, decl_start);
        match kind.as_ref() {
            "class_declaration" | "protocol_declaration" => {
                let Some(name) = field_text(node, "name")
                    .or_else(|| first_child_of_kinds_text(node, &["type_identifier", "user_type"]))
                else {
                    return;
                };
                let first_line = self
                    .lines
                    .get(decl_start.saturating_sub(1))
                    .map(|l| l.trim())
                    .unwrap_or("");
                let (label, sym_addr) = if kind.as_ref() == "protocol_declaration" {
                    ("interface", true)
                } else if first_line.contains("struct ") {
                    ("struct", true)
                } else if first_line.contains("enum ") {
                    ("enum", true)
                } else if first_line.contains("extension ") {
                    ("impl", false)
                } else {
                    ("class", true)
                };
                let is_public = first_line.contains("public ") || first_line.contains("open ");
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name.clone(),
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    sym_addr,
                );
                let body = node.field("body").or_else(|| {
                    node.named_children().find(|c| {
                        matches!(
                            c.kind().as_ref(),
                            "class_body" | "enum_class_body" | "protocol_body"
                        )
                    })
                });
                if let Some(body) = body {
                    self.scope.push(name);
                    self.visit_children(&body, depth + 1, false);
                    self.scope.pop();
                }
            }
            "function_declaration" => {
                let Some(name) = field_text(node, "name")
                    .or_else(|| first_child_of_kinds_text(node, &["simple_identifier"]))
                else {
                    return;
                };
                let label = if self.scope.is_empty() {
                    "fn"
                } else {
                    "method"
                };
                let is_public = modifiers_are_public(node);
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
            }
            _ => {}
        }
    }

    fn visit_kotlin_node<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        depth: usize,
    ) {
        let kind = node.kind();
        let Some((decl_start, block_end)) = self.line_range(node.range()) else {
            return;
        };
        let block_start = self.attached_start_line(siblings, idx, decl_start);
        match kind.as_ref() {
            "class_declaration" | "object_declaration" => {
                let Some(name) = field_text(node, "name").or_else(|| {
                    first_child_of_kinds_text(node, &["type_identifier", "simple_identifier"])
                }) else {
                    return;
                };
                let first_line = self
                    .lines
                    .get(decl_start.saturating_sub(1))
                    .map(|l| l.trim())
                    .unwrap_or("");
                let label = if first_line.contains("interface ") {
                    "interface"
                } else {
                    "class"
                };
                let is_public =
                    !first_line.contains("private ") && !first_line.contains("internal ");
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name.clone(),
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
                let body = node.field("body").or_else(|| {
                    node.named_children()
                        .find(|c| matches!(c.kind().as_ref(), "class_body" | "enum_class_body"))
                });
                if let Some(body) = body {
                    self.scope.push(name);
                    self.visit_children(&body, depth + 1, false);
                    self.scope.pop();
                }
            }
            "function_declaration" => {
                let Some(name) = field_text(node, "name")
                    .or_else(|| first_child_of_kinds_text(node, &["simple_identifier"]))
                else {
                    return;
                };
                let label = if self.scope.is_empty() {
                    "fn"
                } else {
                    "method"
                };
                let first_line = self
                    .lines
                    .get(decl_start.saturating_sub(1))
                    .map(|l| l.trim())
                    .unwrap_or("");
                let is_public =
                    !first_line.contains("private ") && !first_line.contains("internal ");
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
            }
            _ => {}
        }
    }

    fn visit_php_node<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        depth: usize,
    ) {
        let kind = node.kind();
        let Some((decl_start, block_end)) = self.line_range(node.range()) else {
            return;
        };
        let block_start = self.attached_start_line(siblings, idx, decl_start);
        match kind.as_ref() {
            "namespace_definition" => {
                if let Some(name) = field_text(node, "name") {
                    let qualified = self.qualify(&name);
                    self.push_symbol(
                        "mod",
                        name.clone(),
                        qualified,
                        block_start,
                        block_end,
                        decl_start,
                        depth,
                        true,
                        true,
                    );
                    if let Some(body) = node.field("body") {
                        self.scope.push(name);
                        self.visit_children(&body, depth + 1, false);
                        self.scope.pop();
                    }
                }
            }
            "class_declaration"
            | "interface_declaration"
            | "trait_declaration"
            | "enum_declaration" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let label = match kind.as_ref() {
                    "interface_declaration" => "interface",
                    "trait_declaration" => "trait",
                    "enum_declaration" => "enum",
                    _ => "class",
                };
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name.clone(),
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    true,
                    true,
                );
                if let Some(body) = node.field("body") {
                    self.scope.push(name);
                    self.visit_children(&body, depth + 1, false);
                    self.scope.pop();
                }
            }
            "function_definition" | "method_declaration" => {
                let Some(name) = field_text(node, "name") else {
                    return;
                };
                let label = if kind.as_ref() == "method_declaration" || !self.scope.is_empty() {
                    "method"
                } else {
                    "fn"
                };
                let is_public =
                    kind.as_ref() == "function_definition" || modifiers_are_public(node);
                let qualified = self.qualify(&name);
                self.push_symbol(
                    label,
                    name,
                    qualified,
                    block_start,
                    block_end,
                    decl_start,
                    depth,
                    is_public,
                    true,
                );
            }
            _ => {}
        }
    }

    fn visit_generic_node<D: ast_grep_core::Doc>(
        &mut self,
        node: &ast_grep_core::Node<'_, D>,
        siblings: &[ast_grep_core::Node<'_, D>],
        idx: usize,
        depth: usize,
    ) {
        let kind = node.kind();
        let Some((decl_start, block_end)) = self.line_range(node.range()) else {
            return;
        };
        let block_start = self.attached_start_line(siblings, idx, decl_start);
        let label = match kind.as_ref() {
            "function_declaration" | "function_definition" | "function_item" => Some("fn"),
            "method_declaration" | "method_definition" => Some("method"),
            "class_declaration" | "class_definition" => Some("class"),
            "struct_declaration" | "struct_definition" | "struct_item" => Some("struct"),
            "interface_declaration" | "interface_definition" => Some("interface"),
            "trait_declaration" | "trait_definition" => Some("trait"),
            "enum_declaration" | "enum_definition" => Some("enum"),
            "module_declaration" | "module_definition" | "object_definition" => Some("mod"),
            _ => None,
        };
        let Some(label) = label else {
            return;
        };
        let Some(name) = field_text(node, "name")
            .or_else(|| first_child_of_kinds_text(node, &["identifier", "type_identifier"]))
        else {
            return;
        };
        let qualified = self.qualify(&name);
        self.push_symbol(
            label,
            name.clone(),
            qualified,
            block_start,
            block_end,
            decl_start,
            depth,
            true,
            true,
        );
        if matches!(label, "class" | "struct" | "interface" | "trait" | "mod") {
            if let Some(body) = node.field("body") {
                self.scope.push(name);
                self.visit_children(&body, depth + 1, false);
                self.scope.pop();
            }
        }
    }
}

fn extract_ast_symbols(lang: SupportLang, lines: &[String]) -> Vec<ExtractedSymbol> {
    if lines.is_empty() {
        return Vec::new();
    }
    let source = lines.join("\n");
    let grep = LanguageExt::ast_grep(&lang, &source);
    let root = grep.root();
    let mut extractor = SymbolExtractor::new(lang, &source, lines);
    extractor.visit_children(&root, 0, false);
    extractor.out
}

fn extract_file_symbols(path: &Path, lines: &[String]) -> FileSymbolsResult {
    if is_markdown_path(path) {
        return FileSymbolsResult::Supported(extract_markdown_symbols(lines));
    }
    if let Some(lang) = infer_edit_lang(path).filter(|&l| is_outline_supported_lang(l)) {
        return FileSymbolsResult::Supported(extract_ast_symbols(lang, lines));
    }
    FileSymbolsResult::Unsupported
}

fn format_outline_entry(sym: &ExtractedSymbol) -> String {
    let indent = "  ".repeat(sym.depth.min(4));
    let line_count = sym.block_end.saturating_sub(sym.block_start) + 1;
    let range_part = if sym.block_start == sym.block_end {
        format!("L{} (1 line)", sym.block_start)
    } else {
        format!(
            "L{}-L{} ({line_count} lines)",
            sym.block_start, sym.block_end
        )
    };
    if sym.signature.is_empty() {
        format!(
            "{indent}{range_part} [{}] {}",
            sym.kind_label, sym.qualified_name
        )
    } else {
        format!(
            "{indent}{range_part} [{}] {} — {}",
            sym.kind_label, sym.qualified_name, sym.signature
        )
    }
}

fn outline_priority_tier(sym: &ExtractedSymbol) -> u8 {
    match (sym.depth == 0, sym.is_public, sym.kind_label == "impl") {
        (true, true, false) => 0,
        (true, _, true) => 1,
        (true, false, false) => 2,
        (false, true, _) => 3,
        (false, false, _) => 4,
    }
}

fn render_file_outline(
    canonical_file: &Path,
    display_path: &str,
    parsed: &ParsedFile,
    budget: Option<usize>,
) -> String {
    let total_lines = parsed.lines.len();
    let symbols = match extract_file_symbols(canonical_file, &parsed.lines) {
        FileSymbolsResult::Supported(syms) => syms,
        FileSymbolsResult::Unsupported => {
            if total_lines == 0 {
                return format!(
                    "[{display_path}#{}] (outline unavailable: empty file, 0 total lines)",
                    parsed.tag
                );
            }
            let hint_end = total_lines.min(DEFAULT_READ_LIMIT);
            return format!(
                "[{display_path}#{}] (outline unavailable: unsupported language, {total_lines} total lines)\nRead body: snapshot_read(path: \"{display_path}:1-{hint_end}\")",
                parsed.tag
            );
        }
    };

    let header = format!(
        "[{display_path}#{}] (outline: {} symbols, {total_lines} total lines)",
        parsed.tag,
        symbols.len()
    );
    if symbols.is_empty() {
        if total_lines == 0 {
            return header;
        }
        let hint_end = total_lines.min(DEFAULT_READ_LIMIT);
        return format!(
            "{header}\nRead body: snapshot_read(path: \"{display_path}:1-{hint_end}\")"
        );
    }

    let hint_sym = symbols
        .iter()
        .find(|s| s.block_end > s.block_start)
        .unwrap_or(&symbols[0]);
    let unfold_hint = if hint_sym.block_start == hint_sym.block_end {
        format!(
            "Read body: snapshot_read(path: \"{display_path}:{}\")",
            hint_sym.block_start
        )
    } else {
        format!(
            "Read body: snapshot_read(path: \"{display_path}:{}-{}\")",
            hint_sym.block_start, hint_sym.block_end
        )
    };

    let rendered: Vec<String> = symbols.iter().map(format_outline_entry).collect();
    let full_bytes: usize = header.len()
        + rendered.iter().map(|line| 1 + line.len()).sum::<usize>()
        + 1
        + unfold_hint.len();

    let Some(max_bytes) = budget else {
        let mut lines = Vec::with_capacity(rendered.len() + 2);
        lines.push(header);
        lines.extend(rendered);
        lines.push(unfold_hint);
        return lines.join("\n");
    };

    if full_bytes <= max_bytes {
        let mut lines = Vec::with_capacity(rendered.len() + 2);
        lines.push(header);
        lines.extend(rendered);
        lines.push(unfold_hint);
        return lines.join("\n");
    }

    // Rank symbols before emitting so high-signal top-level/public declarations survive budget caps.
    let mut ranked_indices: Vec<usize> = (0..symbols.len()).collect();
    ranked_indices.sort_by_key(|&i| (outline_priority_tier(&symbols[i]), i));

    let worst_omission = format!(
        "... (omitted={} symbols due to budget={max_bytes})",
        symbols.len()
    );
    let reserved = header.len() + 1 + worst_omission.len() + 1 + unfold_hint.len();
    let mut used = reserved;
    let mut selected: Vec<usize> = Vec::new();

    for idx in ranked_indices {
        let line_cost = 1 + rendered[idx].len();
        if used.saturating_add(line_cost) <= max_bytes {
            used += line_cost;
            selected.push(idx);
        }
    }

    // Restore original source order for readability.
    selected.sort_unstable();
    let omitted = symbols.len().saturating_sub(selected.len());

    let mut lines = Vec::with_capacity(selected.len() + 3);
    lines.push(header);
    for idx in selected {
        lines.push(rendered[idx].clone());
    }
    lines.push(format!(
        "... (omitted={omitted} symbols due to budget={max_bytes})"
    ));
    lines.push(unfold_hint);
    lines.join("\n")
}

fn normalize_sym_query(raw: &str) -> String {
    raw.replace('.', "::")
}

fn resolve_symbol_block(
    canonical_file: &Path,
    display_path: &str,
    orig_lines: &[String],
    query: &str,
    cached_symbols: &mut Option<Vec<ExtractedSymbol>>,
) -> RebarResult<(usize, usize)> {
    let symbols = cached_symbols.get_or_insert_with(|| {
        match extract_file_symbols(canonical_file, orig_lines) {
            FileSymbolsResult::Supported(syms) => syms,
            FileSymbolsResult::Unsupported => Vec::new(),
        }
    });

    let addressable: Vec<&ExtractedSymbol> = symbols.iter().filter(|s| s.sym_addressable).collect();
    let norm_query = normalize_sym_query(query);

    let exact_qualified: Vec<&ExtractedSymbol> = addressable
        .iter()
        .copied()
        .filter(|s| normalize_sym_query(&s.qualified_name) == norm_query)
        .collect();

    let matches = if !exact_qualified.is_empty() {
        exact_qualified
    } else if !norm_query.contains("::") {
        addressable
            .iter()
            .copied()
            .filter(|s| s.name == norm_query)
            .collect()
    } else {
        Vec::new()
    };

    match matches.as_slice() {
        [only] => Ok((only.block_start, only.block_end)),
        [] => {
            if addressable.is_empty() {
                Err(RebarError::InvalidInput(format!(
                    "Symbol '{query}' not found in '{display_path}' (no named symbols extracted). Use line anchors like PUT N*: or PUT N.=M:."
                )))
            } else {
                let preview: Vec<&str> = addressable
                    .iter()
                    .map(|s| s.qualified_name.as_str())
                    .take(MAX_AVAILABLE_SYMBOLS_HINT)
                    .collect();
                let more = if addressable.len() > MAX_AVAILABLE_SYMBOLS_HINT {
                    format!(
                        " (and {} more)",
                        addressable.len() - MAX_AVAILABLE_SYMBOLS_HINT
                    )
                } else {
                    String::new()
                };
                Err(RebarError::InvalidInput(format!(
                    "Symbol '{query}' not found in '{display_path}'. Available symbols: {}{more}.",
                    preview.join(", ")
                )))
            }
        }
        many => {
            let candidates: Vec<String> = many
                .iter()
                .map(|s| format!("{} (L{}-L{})", s.qualified_name, s.block_start, s.block_end))
                .collect();
            let first = many[0];
            let all_same_qualified = many
                .iter()
                .all(|s| s.qualified_name == first.qualified_name);
            if all_same_qualified {
                Err(RebarError::InvalidInput(format!(
                    "Ambiguous symbol '{query}' in {display_path}; candidates: {}. Use a line anchor (PUT {}*:).",
                    candidates.join(", "),
                    first.block_start
                )))
            } else {
                Err(RebarError::InvalidInput(format!(
                    "Ambiguous symbol '{query}' in {display_path}; candidates: {}. Use a qualified name (sym:{}) or line anchor (PUT {}*:).",
                    candidates.join(", "),
                    first.qualified_name,
                    first.block_start
                )))
            }
        }
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HunkOutput {
    /// Newly inserted or replaced 1-based inclusive line span in `new_lines`.
    Edited { start: usize, end: usize },
    /// Deletion or cut seam anchored at the 1-based line position in `new_lines`
    /// where the removed lines began (equals `new_lines.len() + 1` when deleted at EOF).
    Deleted { at_line: usize },
}

fn ensure_lines_seen(
    snap: &FileSnapshot,
    display_path: &str,
    start: usize,
    end: usize,
) -> RebarResult<()> {
    let unseen: Vec<usize> = (start..=end)
        .filter(|line_no| !snap.seen_lines.contains(line_no))
        .collect();
    if unseen.is_empty() {
        return Ok(());
    }
    Err(RebarError::InvalidInput(format!(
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
) -> RebarResult<(Vec<String>, HashSet<usize>, Vec<HunkOutput>)> {
    let total = orig_lines.len();

    // Sort spans and reject overlaps.
    spans.sort_by_key(|s| (s.start, s.end));
    for pair in spans.windows(2) {
        if pair[0].end >= pair[1].start {
            return Err(RebarError::InvalidInput(format!(
                "Overlapping edit hunks: lines {}-{} overlap with {}-{}.",
                pair[0].start, pair[0].end, pair[1].start, pair[1].end
            )));
        }
    }

    // Reject gap inserts that fall strictly inside a replaced/cut span.
    for ins in &inserts {
        for span in &spans {
            if ins.gap >= span.start && ins.gap < span.end {
                return Err(RebarError::InvalidInput(format!(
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
                hunks.push(HunkOutput::Edited {
                    start: start_new,
                    end: new_lines.len(),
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
                hunks.push(HunkOutput::Edited {
                    start: start_new,
                    end: new_lines.len(),
                });
            } else {
                hunks.push(HunkOutput::Deleted { at_line: start_new });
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
            hunks.push(HunkOutput::Edited {
                start: start_new,
                end: new_lines.len(),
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
        out.push(format!(
            "[{display_path}#{new_tag}] (moved from {old_path})"
        ));
    } else {
        out.push(format!("[{display_path}#{new_tag}]"));
    }

    for note in cut_notes {
        out.push(note.clone());
    }

    if !hunks.is_empty() && !new_lines.is_empty() {
        let total = new_lines.len();
        let mut edited_ranges: Vec<(usize, usize)> = Vec::new();
        let mut display_ranges: Vec<(usize, usize)> = Vec::new();

        for &hunk in hunks {
            match hunk {
                HunkOutput::Edited { start, end } if start >= 1 && end >= start => {
                    let clamped_end = end.min(total);
                    if start <= clamped_end {
                        edited_ranges.push((start, clamped_end));
                        let ctx_start = start.saturating_sub(HUNK_CONTEXT_LINES).max(1);
                        let ctx_end = clamped_end.saturating_add(HUNK_CONTEXT_LINES).min(total);
                        display_ranges.push((ctx_start, ctx_end));
                    }
                }
                HunkOutput::Deleted { at_line } => {
                    let ctx_start = at_line.saturating_sub(HUNK_CONTEXT_LINES).max(1);
                    let ctx_end = at_line
                        .saturating_add(HUNK_CONTEXT_LINES.saturating_sub(1))
                        .min(total);
                    if ctx_start <= ctx_end {
                        display_ranges.push((ctx_start, ctx_end));
                    }
                }
                HunkOutput::Edited { .. } => {}
            }
        }

        display_ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (s, e) in display_ranges {
            if let Some(last) = merged.last_mut() {
                if s <= last.1 + 1 {
                    last.1 = last.1.max(e);
                    continue;
                }
            }
            merged.push((s, e));
        }

        let format_line = |line_no: usize| -> String {
            let is_edited = edited_ranges
                .iter()
                .any(|&(s, e)| line_no >= s && line_no <= e);
            let sep = if is_edited { ':' } else { '|' };
            format!("{line_no}{sep}{}", new_lines[line_no - 1])
        };

        for (idx, (s, e)) in merged.iter().enumerate() {
            if idx > 0 {
                out.push("...".to_string());
            }
            let count = e - s + 1;
            if count <= MAX_HUNK_PREVIEW_LINES {
                for line_no in *s..=*e {
                    out.push(format_line(line_no));
                }
            } else {
                let head = MAX_HUNK_PREVIEW_LINES / 2;
                let tail = MAX_HUNK_PREVIEW_LINES - head;
                for line_no in *s..(*s + head) {
                    out.push(format_line(line_no));
                }
                out.push(format!(
                    "... ({} lines omitted)",
                    count - MAX_HUNK_PREVIEW_LINES
                ));
                for line_no in (*e - tail + 1)..=*e {
                    out.push(format_line(line_no));
                }
            }
        }
    } else if cut_notes.is_empty() && moved_from.is_none() {
        out.push(format!("({} lines)", new_lines.len()));
    }

    out.join("\n")
}

async fn write_new_destination(src: &Path, dest: &Path, content: &[u8]) -> RebarResult<()> {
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
        return Err(RebarError::Io(err));
    }
    if let Err(err) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(dest).await;
        return Err(RebarError::Io(err));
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
) -> RebarResult<BlockEditOutcome> {
    if args.input.trim().is_empty() {
        return Err(RebarError::InvalidInput(
            "input must be non-empty.".to_string(),
        ));
    }
    if cancel.is_cancelled() {
        return Err(RebarError::Cancelled("edit cancelled.".to_string()));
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
            return Err(RebarError::Cancelled("edit cancelled.".to_string()));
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
            return Err(RebarError::InvalidInput(format!(
                "Duplicate file section for '{display_path}' in the same edit payload; combine operations into one section."
            )));
        }

        let disk_parsed = ParsedFile::from_content(&disk_content);
        if disk_parsed.tag != section.tag {
            return Err(RebarError::StaleSnapshot(format!(
                "File '{display_path}' has changed on disk since snapshot #{} (current tag is #{}); snapshot is stale — please re-read with snapshot_read before editing.",
                section.tag, disk_parsed.tag
            )));
        }

        let Some(snap) = store.get_snapshot(&canonical_file) else {
            return Err(RebarError::InvalidInput(format!(
                "No snapshot recorded for '{display_path}#{}'. Run snapshot_read (without :raw) before editing.",
                section.tag
            )));
        };
        if snap.tag != section.tag
            || snap.lines != disk_parsed.lines
            || snap.trailing_newline != disk_parsed.trailing_newline
        {
            return Err(RebarError::StaleSnapshot(format!(
                "File '{display_path}' has changed since snapshot #{} (snapshot is stale); please re-read with snapshot_read before editing.",
                section.tag
            )));
        }

        let orig_lines = &snap.lines;
        let total = orig_lines.len();
        let mut spans: Vec<ReplaceSpan> = Vec::new();
        let mut inserts: Vec<GapInsert> = Vec::new();
        let mut cut_notes: Vec<String> = Vec::new();
        let mut cached_symbols: Option<Vec<ExtractedSymbol>> = None;
        let mut has_rem = false;
        let mut has_put = false;
        let mut move_dest: Option<PathBuf> = None;

        for (op_order, op) in section.ops.into_iter().enumerate() {
            match op {
                EditOp::Rem => {
                    if has_rem {
                        return Err(RebarError::InvalidInput(format!(
                            "Duplicate REM command in '{display_path}'."
                        )));
                    }
                    has_rem = true;
                }
                EditOp::Mv { dest } => {
                    if move_dest.is_some() {
                        return Err(RebarError::InvalidInput(format!(
                            "Duplicate MV command in '{display_path}'."
                        )));
                    }
                    let dest_path = normalize_destination_path(&canonical_cwd, &dest);
                    if dest_path.exists() {
                        let dest_canon = tokio::fs::canonicalize(&dest_path).await?;
                        if dest_canon != canonical_file {
                            if dest_path.is_dir() {
                                return Err(RebarError::InvalidInput(format!(
                                    "MV destination '{dest}' is an existing directory; specify the full destination file path."
                                )));
                            }
                            return Err(RebarError::InvalidInput(format!(
                                "MV destination '{dest}' already exists."
                            )));
                        }
                    }
                    if !planned_move_dests.insert(dest_path.clone()) {
                        return Err(RebarError::InvalidInput(format!(
                            "Duplicate MV destination '{dest}' in the same edit payload."
                        )));
                    }
                    move_dest = Some(dest_path);
                }
                EditOp::Cut { target, register } => {
                    let (start, end) = match target {
                        CutTarget::Range(s, e) => {
                            if e > total {
                                return Err(RebarError::InvalidInput(format!(
                                    "CUT range {s}.={e} exceeds '{display_path}' length ({total} lines)."
                                )));
                            }
                            (s, e)
                        }
                        CutTarget::Block(s) => {
                            let e = resolve_structural_block(&canonical_file, orig_lines, s)?;
                            (s, e)
                        }
                        CutTarget::Symbol(sym) => resolve_symbol_block(
                            &canonical_file,
                            &display_path,
                            orig_lines,
                            &sym,
                            &mut cached_symbols,
                        )?,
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
                        &mut cached_symbols,
                    )?;
                }
                EditOp::PutRegister { target, register } => {
                    has_put = true;
                    let Some(reg_text) = sim_registers.get(&register) else {
                        return Err(RebarError::InvalidInput(format!(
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
                        &mut cached_symbols,
                    )?;
                }
            }
        }

        if has_rem && (has_put || move_dest.is_some()) {
            return Err(RebarError::InvalidInput(format!(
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
        return Err(RebarError::Cancelled("edit cancelled.".to_string()));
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
                    return Err(RebarError::Io(err));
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
                    emitted_lines: HashSet::new(),
                    emitted_empty: false,
                };

                if let Some(dest_path) = move_dest {
                    let is_same = tokio::fs::canonicalize(&dest_path)
                        .await
                        .map(|c| c == canonical_src)
                        .unwrap_or(false);
                    if is_same {
                        if let Err(err) =
                            tokio::fs::write(&canonical_src, rendered.as_bytes()).await
                        {
                            let _ = tokio::fs::write(&canonical_src, &original_bytes).await;
                            rollback_mutations(rollback_log).await;
                            return Err(RebarError::Io(err));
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
                            return Err(RebarError::Io(err));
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
                                return Err(RebarError::Io(err));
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
                        return Err(RebarError::Io(err));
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
) -> RebarResult<ToolResult> {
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
    cached_symbols: &mut Option<Vec<ExtractedSymbol>>,
) -> RebarResult<()> {
    let total = orig_lines.len();
    match target {
        PutTarget::Range(start, end) => {
            if end > total {
                return Err(RebarError::InvalidInput(format!(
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
        PutTarget::Symbol(sym) => {
            let (start, end) = resolve_symbol_block(
                canonical_file,
                display_path,
                orig_lines,
                &sym,
                cached_symbols,
            )?;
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
                return Err(RebarError::InvalidInput(format!(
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
                return Err(RebarError::InvalidInput(format!(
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
        PutTarget::AfterSymbol(sym) => {
            let (start, end) = resolve_symbol_block(
                canonical_file,
                display_path,
                orig_lines,
                &sym,
                cached_symbols,
            )?;
            ensure_lines_seen(snap, display_path, start, start)?;
            inserts.push(GapInsert {
                gap: end,
                op_order,
                lines: body,
            });
        }
        PutTarget::BeforeSymbol(sym) => {
            let (start, _end) = resolve_symbol_block(
                canonical_file,
                display_path,
                orig_lines,
                &sym,
                cached_symbols,
            )?;
            ensure_lines_seen(snap, display_path, start, start)?;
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

    async fn edit_err(cwd: &Path, store: &EditStore, input: &str) -> RebarError {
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

        // Tail :-3 covers lines 8-10, already read above by :8-, so session dedup triggers.
        let dedup = read_ok(dir.path(), &store, "sample.txt:-3").await;
        assert_eq!(
            dedup,
            format!(
                "{header} lines 8-10 unchanged since earlier read in this session (pass \"sample.txt:8-10:full\" or \":raw\" to re-emit)."
            )
        );
        // :full bypasses dedup and re-emits full lines 8-10.
        let out = read_ok(dir.path(), &store, "sample.txt:-3:full").await;
        assert_eq!(out, format!("{header}\n8:line 8\n9:line 9\n10:line 10"));

        // Multi-range :1-2,9-10 (line 1 was unseen so full range is emitted)
        let out = read_ok(dir.path(), &store, "sample.txt:1-2,9-10").await;
        assert_eq!(
            out,
            format!("{header}\n1:line 1\n2:line 2\n...\n9:line 9\n10:line 10")
        );

        // Explicit offset & limit emits truncation note + exact next-range continuation hint.
        let trunc_store = EditStore::new();
        let limited = run_read(
            dir.path(),
            &trunc_store,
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
        assert!(limited.contains("Next: snapshot_read(path: \"sample.txt:5-7\")"));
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

        let patch = format!("{header}\nPUT <1:\n+header\n+\nPUT 2.=2:\n+bravo\nPUT >$:\n+footer");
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
            &format!("{md_header}\nPUT 3*:\n+## Install\n+cargo install rebar-mcp"),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&md_path).await.unwrap(),
            "# Guide\nintro\n## Install\ncargo install rebar-mcp\n## Usage\nrun it\n"
        );

        // Single-line non-block must be rejected cleanly.
        let ts_header2 = extract_header(&read_ok(dir.path(), &store, "greeter.ts:full").await);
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
        tokio::fs::write(&src_c, "// top\n// bottom\n")
            .await
            .unwrap();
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
        tokio::fs::write(
            &file2,
            "export function count(n: number) { return n + 1; }\n",
        )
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
        assert!(matches!(err, RebarError::StaleSnapshot(_)));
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

        let unseen_err = edit_err(dir.path(), &store, &format!("{tag}\nPUT 4.=4:\n+edited")).await;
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
        assert!(matches!(err, RebarError::Io(_)));

        // Section 1 must be rolled back on disk, Section 2 untouched, and store still accepts tag_a.
        assert_eq!(
            tokio::fs::read_to_string(&file_a).await.unwrap(),
            "orig a\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(&file_b).await.unwrap(),
            "orig b\n"
        );

        edit_ok(dir.path(), &store, &format!("{tag_a}\nPUT 1.=1:\n+final a")).await;
        assert_eq!(
            tokio::fs::read_to_string(&file_a).await.unwrap(),
            "final a\n"
        );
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

    async fn read_err(cwd: &Path, store: &EditStore, path: &str) -> RebarError {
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
        .expect_err("run_read should fail")
    }

    #[tokio::test]
    async fn outline_rust_typescript_python_go_markdown_and_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let store = EditStore::new();

        // 1. Rust: inner attribute, attributed struct, enum, trait, inherent & trait impls, mod, type/const/static/macro.
        let rs_src = [
            "#![allow(dead_code)]",
            "",
            "#[derive(Debug)]",
            "pub struct Foo {",
            "    val: i32,",
            "}",
            "",
            "pub enum Mode {",
            "    Fast,",
            "    Safe,",
            "}",
            "",
            "pub trait Runner {",
            "    fn run(&self) -> i32;",
            "}",
            "",
            "impl Foo {",
            "    pub async fn bar(&self, x: usize) -> usize {",
            "        x + 1",
            "    }",
            "}",
            "",
            "impl Runner for Foo {",
            "    fn run(&self) -> i32 {",
            "        self.val",
            "    }",
            "}",
            "",
            "mod inner {",
            "    pub fn x() -> i32 {",
            "        42",
            "    }",
            "}",
            "",
            "pub type Alias = Foo;",
            "pub const LIMIT: usize = 10;",
            "static COUNTER: usize = 0;",
            "macro_rules! ping {",
            "    () => { 1 };",
            "}",
            "",
        ]
        .join("\n");
        tokio::fs::write(dir.path().join("lib.rs"), &rs_src)
            .await
            .unwrap();

        let rs_out = read_ok(dir.path(), &store, "lib.rs:outline").await;
        assert!(
            rs_out.contains("(outline:") && rs_out.contains("40 total lines)"),
            "unexpected rust outline:\n{rs_out}"
        );
        // Attributed struct starts at line 3 (`#[derive(Debug)]`), NOT line 1 (`#![allow(dead_code)]`),
        // and displays `pub struct Foo {` as its signature.
        assert!(
            rs_out.contains("L3-L6 (4 lines) [struct] Foo — pub struct Foo {"),
            "missing attributed struct in outline:\n{rs_out}"
        );
        assert!(rs_out.contains("[enum] Mode"), "{rs_out}");
        assert!(rs_out.contains("[trait] Runner"), "{rs_out}");
        assert!(rs_out.contains("[fn] Runner::run"), "{rs_out}");
        assert!(
            rs_out.contains("[fn] Foo::bar — pub async fn bar(&self, x: usize) -> usize {"),
            "{rs_out}"
        );
        assert!(rs_out.contains("[fn] Foo::run"), "{rs_out}");
        assert!(rs_out.contains("[mod] inner"), "{rs_out}");
        assert!(rs_out.contains("[fn] inner::x"), "{rs_out}");
        assert!(rs_out.contains("[type] Alias"), "{rs_out}");
        assert!(rs_out.contains("[const] LIMIT"), "{rs_out}");
        assert!(rs_out.contains("[static] COUNTER"), "{rs_out}");
        assert!(rs_out.contains("[macro] ping"), "{rs_out}");
        assert!(
            rs_out.contains("Read body: snapshot_read(path: \"lib.rs:3-6\")"),
            "{rs_out}"
        );

        // Safety: `:outline` records the tag, but does NOT mark symbol bodies seen, so
        // `block_edit` refuses overwriting unread lines and unfolding is NOT falsely deduplicated.
        let rs_tag = rs_out
            .split_whitespace()
            .next()
            .expect("outline must start with [path#TAG]");
        let unseen = edit_err(
            dir.path(),
            &store,
            &format!("{rs_tag}\nPUT sym:Foo:\n+pub struct Foo;"),
        )
        .await;
        assert!(
            unseen.to_string().contains("unseen"),
            "outline must not mark unread body seen, got: {unseen}"
        );
        let unfold = read_ok(dir.path(), &store, "lib.rs:3-6").await;
        assert!(unfold.contains("3:#[derive(Debug)]"));
        assert!(unfold.contains("4:pub struct Foo {"));

        // 2. TypeScript: exported declarations, class methods, arrow/function consts.
        let ts_src = [
            "export interface Config {",
            "  port: number;",
            "}",
            "export type Id = string;",
            "export enum Status { Ok, Err }",
            "export class Service {",
            "  run(x: number): number {",
            "    return x * 2;",
            "  }",
            "}",
            "export const compute = (n: number) => {",
            "  return n + 1;",
            "};",
            "const localHelper = function() {",
            "  return 0;",
            "};",
            "export const VERSION = 1;",
            "",
        ]
        .join("\n");
        tokio::fs::write(dir.path().join("service.ts"), &ts_src)
            .await
            .unwrap();
        let ts_out = read_ok(dir.path(), &store, "service.ts:outline").await;
        assert!(ts_out.contains("[interface] Config"), "{ts_out}");
        assert!(ts_out.contains("[type] Id"), "{ts_out}");
        assert!(ts_out.contains("[enum] Status"), "{ts_out}");
        assert!(ts_out.contains("[class] Service"), "{ts_out}");
        assert!(ts_out.contains("[method] Service::run"), "{ts_out}");
        assert!(ts_out.contains("[fn] compute"), "{ts_out}");
        assert!(ts_out.contains("[fn] localHelper"), "{ts_out}");
        assert!(!ts_out.contains("VERSION"), "{ts_out}");

        // 3. Python: class + method + decorated function (single entry covering decorator).
        let py_src = [
            "class Calc:",
            "    def add(self, a, b):",
            "        return a + b",
            "",
            "@cache",
            "def double(x):",
            "    return x * 2",
            "",
        ]
        .join("\n");
        tokio::fs::write(dir.path().join("app.py"), &py_src)
            .await
            .unwrap();
        let py_out = read_ok(dir.path(), &store, "app.py:outline").await;
        assert!(
            py_out.contains("(outline: 3 symbols, 7 total lines)"),
            "{py_out}"
        );
        assert!(py_out.contains("[class] Calc"), "{py_out}");
        assert!(py_out.contains("[method] Calc::add"), "{py_out}");
        assert!(
            py_out.contains("L5-L7 (3 lines) [fn] double — def double(x):"),
            "{py_out}"
        );

        // 4. Go: struct, interface, function, method with pointer receiver.
        let go_src = [
            "package main",
            "",
            "type Server struct {",
            "    Port int",
            "}",
            "",
            "func NewServer() *Server {",
            "    return &Server{Port: 8080}",
            "}",
            "",
            "func (s *Server) Start() error {",
            "    return nil",
            "}",
            "",
        ]
        .join("\n");
        tokio::fs::write(dir.path().join("server.go"), &go_src)
            .await
            .unwrap();
        let go_out = read_ok(dir.path(), &store, "server.go:outline").await;
        assert!(go_out.contains("[struct] Server"), "{go_out}");
        assert!(go_out.contains("[fn] NewServer"), "{go_out}");
        assert!(go_out.contains("[method] Server::Start"), "{go_out}");

        // 5. Markdown: ATX headings with fence awareness.
        let md_src = "# Guide\nintro\n## Install\n```sh\n# ignored\necho hi\n```\n### macOS\nbrew\n## Usage\nrun\n";
        tokio::fs::write(dir.path().join("README.md"), md_src)
            .await
            .unwrap();
        let md_out = read_ok(dir.path(), &store, "README.md:outline").await;
        assert!(
            md_out.contains("(outline: 4 symbols, 11 total lines)"),
            "{md_out}"
        );
        assert!(md_out.contains("[h1] Guide"), "{md_out}");
        assert!(md_out.contains("[h2] Guide::Install"), "{md_out}");
        assert!(md_out.contains("[h3] Guide::Install::macOS"), "{md_out}");
        assert!(md_out.contains("[h2] Guide::Usage"), "{md_out}");
        assert!(!md_out.contains("ignored"), "{md_out}");

        // 6. Unsupported plain-text fallback.
        tokio::fs::write(dir.path().join("notes.txt"), "one\ntwo\nthree\n")
            .await
            .unwrap();
        let txt_out = read_ok(dir.path(), &store, "notes.txt:outline").await;
        assert!(txt_out.contains("outline unavailable: unsupported language, 3 total lines"));
        assert!(txt_out.contains("snapshot_read(path: \"notes.txt:1-3\")"));

        // 7. Conflicting and invalid selector combinations fail cleanly with InvalidInput.
        for bad in [
            "lib.rs:outline:raw",
            "lib.rs:raw:outline",
            "lib.rs:outline:full",
            "lib.rs:1-5:outline",
            "lib.rs:outline:1-5",
            "lib.rs:1-5:outline:budget=1000",
            "lib.rs:budget=1000",
            "lib.rs:outline:budget=100",
            "lib.rs:outline:budget=abc",
            "lib.rs:raw:full",
        ] {
            let err = read_err(dir.path(), &store, bad).await;
            assert!(
                matches!(err, RebarError::InvalidInput(_)),
                "expected InvalidInput for '{bad}', got: {err:?}"
            );
        }
        let offset_err = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "lib.rs:outline".to_string(),
                offset: Some(1),
                limit: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("outline with offset must fail");
        assert!(matches!(offset_err, RebarError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn outline_budget_prioritizes_public_toplevel_and_discloses_omitted() {
        let dir = tempfile::tempdir().unwrap();
        let mut src = String::new();
        src.push_str("pub struct PublicApi {\n    value: usize,\n}\n\n");
        src.push_str("pub fn primary_entry(x: usize) -> usize {\n    x + 1\n}\n\n");
        src.push_str("impl PublicApi {\n");
        for i in 0..20 {
            src.push_str(&format!(
                "    fn internal_helper_{i}(&self, arg_value: usize) -> usize {{\n        self.value + arg_value + {i}\n    }}\n"
            ));
        }
        src.push_str("}\n");
        tokio::fs::write(dir.path().join("big.rs"), &src)
            .await
            .unwrap();

        let store = EditStore::new();
        let full_outline = read_ok(dir.path(), &store, "big.rs:outline").await;
        assert!(full_outline.len() > 1000, "full outline should be > 1KB");

        let budgeted = read_ok(dir.path(), &store, "big.rs:outline:budget=420").await;
        assert!(
            budgeted.len() <= 420,
            "budgeted outline ({} bytes) exceeded budget=420:\n{budgeted}",
            budgeted.len()
        );
        assert!(
            budgeted.contains("[struct] PublicApi"),
            "top-level pub struct must be prioritized:\n{budgeted}"
        );
        assert!(
            budgeted.contains("[fn] primary_entry"),
            "top-level pub fn must be prioritized:\n{budgeted}"
        );
        assert!(
            budgeted.contains("omitted=") && budgeted.contains("symbols due to budget=420)"),
            "must honestly disclose omitted count:\n{budgeted}"
        );
        assert!(budgeted.contains("Read body: snapshot_read(path: \"big.rs:"));
    }

    #[tokio::test]
    async fn session_dedup_full_raw_disk_change_new_range_and_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.rs");
        let lines: String = (1..=20).map(|i| format!("// line {i}\n")).collect();
        tokio::fs::write(&file, &lines).await.unwrap();

        let store = EditStore::new();

        // 1. First read emits full content.
        let first = read_ok(dir.path(), &store, "sample.rs:1-10").await;
        let header = extract_header(&first);
        assert!(first.contains("1:// line 1"));
        assert!(first.contains("10:// line 10"));

        // 2. Repeat read of identical or subset unchanged range returns compact 1-line dedup stub.
        let repeat = read_ok(dir.path(), &store, "sample.rs:1-10").await;
        assert_eq!(
            repeat,
            format!(
                "{header} lines 1-10 unchanged since earlier read in this session (pass \"sample.rs:1-10:full\" or \":raw\" to re-emit)."
            )
        );
        let subset = read_ok(dir.path(), &store, "sample.rs:3-5").await;
        assert_eq!(
            subset,
            format!(
                "{header} lines 3-5 unchanged since earlier read in this session (pass \"sample.rs:3-5:full\" or \":raw\" to re-emit)."
            )
        );

        // 3. `:full` forces full re-emission.
        let forced = read_ok(dir.path(), &store, "sample.rs:1-10:full").await;
        assert_eq!(forced, first);

        // 4. `:raw` bypasses dedup and omits headers/line numbers.
        let raw = read_ok(dir.path(), &store, "sample.rs:1-3:raw").await;
        assert_eq!(raw, "// line 1\n// line 2\n// line 3");

        // 5. Reading a range containing unseen lines (1-20 after 1-10) emits the full requested range.
        let expanded = read_ok(dir.path(), &store, "sample.rs:1-20").await;
        assert!(expanded.contains("1:// line 1"));
        assert!(expanded.contains("20:// line 20"));
        // Multi-range repeat after all lines are seen deduplicates cleanly.
        let multi_dedup = read_ok(dir.path(), &store, "sample.rs:1-2,19-20").await;
        assert_eq!(
            multi_dedup,
            format!(
                "{header} lines 1-2,19-20 unchanged since earlier read in this session (pass \"sample.rs:1-2,19-20:full\" or \":raw\" to re-emit)."
            )
        );

        // 6. Modifying file on disk invalidates dedup and emits a fresh tag + content.
        let modified: String = (1..=20).map(|i| format!("// updated {i}\n")).collect();
        tokio::fs::write(&file, &modified).await.unwrap();
        let fresh = read_ok(dir.path(), &store, "sample.rs:1-5").await;
        let new_header = extract_header(&fresh);
        assert_ne!(new_header, header);
        assert!(fresh.contains("1:// updated 1"));
        assert!(fresh.contains("5:// updated 5"));

        // 7. Empty file dedup: `:outline` does not trigger dedup on first read, second read deduplicates, `:full` re-emits.
        let empty_file = dir.path().join("empty.txt");
        tokio::fs::write(&empty_file, "").await.unwrap();
        let _ = read_ok(dir.path(), &store, "empty.txt:outline").await;
        let empty_first = read_ok(dir.path(), &store, "empty.txt").await;
        let empty_header = extract_header(&empty_first);
        assert_eq!(empty_first, empty_header);
        let empty_second = read_ok(dir.path(), &store, "empty.txt").await;
        assert_eq!(
            empty_second,
            format!(
                "{empty_header} (empty file, unchanged since earlier read in this session; pass \"empty.txt:full\" to re-emit)."
            )
        );
        let empty_full = read_ok(dir.path(), &store, "empty.txt:full").await;
        assert_eq!(empty_full, empty_header);
    }

    #[tokio::test]
    async fn block_edit_sym_put_cut_insert_qualified_dot_attributes_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let store = EditStore::new();

        // 1. Rust: attributed struct, impl methods, ambiguous unqualified name, insert before/after, cut/paste register.
        let rs_path = dir.path().join("lib.rs");
        let rs_initial = [
            "#[derive(Debug)]",
            "pub struct Item {",
            "    id: u32,",
            "}",
            "",
            "impl Item {",
            "    pub fn new(id: u32) -> Self {",
            "        Self { id }",
            "    }",
            "",
            "    pub fn get(&self) -> u32 {",
            "        self.id",
            "    }",
            "}",
            "",
            "pub struct Other;",
            "",
            "impl Other {",
            "    pub fn new() -> Self {",
            "        Self",
            "    }",
            "}",
            "",
        ]
        .join("\n");
        tokio::fs::write(&rs_path, &rs_initial).await.unwrap();
        let rs_tag = extract_header(&read_ok(dir.path(), &store, "lib.rs").await);

        // Ambiguous unqualified `new` must list both qualified candidates with 1-based line ranges.
        let ambig = edit_err(
            dir.path(),
            &store,
            &format!("{rs_tag}\nPUT sym:new:\n+    pub fn new() -> Self {{ Self }}"),
        )
        .await;
        let ambig_msg = ambig.to_string();
        assert!(ambig_msg.contains("Ambiguous symbol 'new'"), "{ambig_msg}");
        assert!(ambig_msg.contains("Item::new (L7-L9)"), "{ambig_msg}");
        assert!(ambig_msg.contains("Other::new (L19-L21)"), "{ambig_msg}");
        assert!(ambig_msg.contains("sym:Item::new"), "{ambig_msg}");

        // Missing symbol error must name the missing symbol and list available symbols.
        let missing = edit_err(
            dir.path(),
            &store,
            &format!("{rs_tag}\nPUT sym:missing_fn:\n+fn x() {{}}"),
        )
        .await;
        let missing_msg = missing.to_string();
        assert!(missing_msg.contains("missing_fn"), "{missing_msg}");
        assert!(missing_msg.contains("Available symbols:"), "{missing_msg}");
        assert!(missing_msg.contains("Item::new"), "{missing_msg}");

        // Replace attributed struct via `PUT sym:Item:` (must include `#[derive(Debug)]` and not clash with `impl Item`),
        // replace method using `.` normalization (`PUT sym:Item.get:`),
        // insert after `Item::new` (`PUT >sym:Item::new:`), and insert before `Other::new` (`PUT <sym:Other::new:`).
        let edit1_out = edit_ok(
            dir.path(),
            &store,
            &format!(
                "{rs_tag}\nPUT sym:Item:\n+#[derive(Debug, Clone)]\n+pub struct Item {{\n+    pub id: u64,\n+}}\nPUT >sym:Item::new:\n+    pub fn zero() -> Self {{\n+        Self {{ id: 0 }}\n+    }}\nPUT sym:Item.get:\n+    pub fn get(&self) -> u64 {{\n+        self.id\n+    }}\nPUT <sym:Other::new:\n+    // constructor"
            ),
        )
        .await;
        let rs_tag2 = extract_header(&edit1_out);
        let after1 = tokio::fs::read_to_string(&rs_path).await.unwrap();
        assert!(
            after1.starts_with("#[derive(Debug, Clone)]\npub struct Item {\n    pub id: u64,\n}")
        );
        assert!(after1.contains("pub fn zero() -> Self {"));
        assert!(after1.contains("pub fn get(&self) -> u64 {"));
        assert!(after1.contains("    // constructor\n    pub fn new() -> Self {"));

        // CUT sym:Item::zero @moved and paste after Other::new via register.
        edit_ok(
            dir.path(),
            &store,
            &format!("{rs_tag2}\nCUT sym:Item::zero @moved\nPUT >sym:Other::new @moved"),
        )
        .await;
        let after2 = tokio::fs::read_to_string(&rs_path).await.unwrap();
        assert!(
            after2.contains(
                "    pub fn new() -> Self {\n        Self\n    }\n    pub fn zero() -> Self {"
            ),
            "CUT/PUT register via sym: failed:\n{after2}"
        );
        assert_eq!(after2.matches("pub fn zero()").count(), 1);

        // 2. Python: `@cache` decorator is replaced with `PUT sym:double:`, and `.` works for `Service.run`.
        let py_path = dir.path().join("app.py");
        tokio::fs::write(
            &py_path,
            "@cache\ndef double(x):\n    return x * 2\n\nclass Service:\n    def run(self):\n        return 1\n",
        )
        .await
        .unwrap();
        let py_tag = extract_header(&read_ok(dir.path(), &store, "app.py").await);
        edit_ok(
            dir.path(),
            &store,
            &format!(
                "{py_tag}\nPUT sym:double:\n+@lru_cache\n+def double(x):\n+    return x + x\nPUT sym:Service.run:\n+    def run(self):\n+        return 2"
            ),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&py_path).await.unwrap(),
            "@lru_cache\ndef double(x):\n    return x + x\n\nclass Service:\n    def run(self):\n        return 2\n"
        );

        // 3. TypeScript: class method + exported arrow const cut/paste.
        let ts_path = dir.path().join("mod.ts");
        tokio::fs::write(
            &ts_path,
            "export class Api {\n  fetch() {\n    return 1;\n  }\n}\n\nexport const compute = (n: number) => {\n  return n + 1;\n};\n",
        )
        .await
        .unwrap();
        let ts_tag = extract_header(&read_ok(dir.path(), &store, "mod.ts").await);
        edit_ok(
            dir.path(),
            &store,
            &format!(
                "{ts_tag}\nPUT sym:Api::fetch:\n+  fetch() {{\n+    return 42;\n+  }}\nPUT sym:compute:\n+export const compute = (n: number) => n * 10;"
            ),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&ts_path).await.unwrap(),
            "export class Api {\n  fetch() {\n    return 42;\n  }\n}\n\nexport const compute = (n: number) => n * 10;\n"
        );

        // 4. Markdown: `PUT sym:Install:` replaces section cleanly.
        let md_path = dir.path().join("doc.md");
        tokio::fs::write(
            &md_path,
            "# Guide\nintro\n## Install\nold step\n## Usage\nrun it\n",
        )
        .await
        .unwrap();
        let md_tag = extract_header(&read_ok(dir.path(), &store, "doc.md").await);
        edit_ok(
            dir.path(),
            &store,
            &format!("{md_tag}\nPUT sym:Install:\n+## Install\n+cargo install rebar-mcp"),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&md_path).await.unwrap(),
            "# Guide\nintro\n## Install\ncargo install rebar-mcp\n## Usage\nrun it\n"
        );
    }

    #[tokio::test]
    async fn truncated_snapshot_read_emits_exact_next_range_continuation_hint() {
        let dir = tempfile::tempdir().unwrap();
        let store = EditStore::new();

        // 1000-line file truncated at DEFAULT_READ_LIMIT (800) clamps next range to 801-1000.
        let content_1000: String = (1..=1000).map(|i| format!("line {i}\n")).collect();
        tokio::fs::write(dir.path().join("big.txt"), &content_1000)
            .await
            .unwrap();
        let out = read_ok(dir.path(), &store, "big.txt").await;
        assert!(out.contains("200 more lines; showing 1-800 of 1000"));
        assert!(
            out.contains("Next: snapshot_read(path: \"big.txt:801-1000\")"),
            "missing exact next-range hint:\n{}",
            out.lines().rev().take(4).collect::<Vec<_>>().join("\n")
        );

        // Follow-up using the exact hinted range works and reads lines 801-1000.
        let next = read_ok(dir.path(), &store, "big.txt:801-1000").await;
        assert!(next.contains("801:line 801"));
        assert!(next.contains("1000:line 1000"));

        // 2000-line file hints 801-1600.
        let content_2000: String = (1..=2000).map(|i| format!("row {i}\n")).collect();
        tokio::fs::write(dir.path().join("huge.txt"), &content_2000)
            .await
            .unwrap();
        let out_huge = read_ok(dir.path(), &store, "huge.txt").await;
        assert!(out_huge.contains("Next: snapshot_read(path: \"huge.txt:801-1600\")"));

        // Explicit offset & limit emits exact next window.
        let custom_store = EditStore::new();
        let out_custom = run_read(
            dir.path(),
            &custom_store,
            ReadArgs {
                path: "big.txt".to_string(),
                offset: Some(10),
                limit: Some(25),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .plain_text();
        assert!(out_custom.contains("Next: snapshot_read(path: \"big.txt:35-59\")"));
    }

    #[tokio::test]
    async fn outline_and_sym_additional_languages_and_register_edge_cases() {
        let dir = tempfile::tempdir().unwrap();
        let store = EditStore::new();

        // C++: namespace, class, method, standalone fn
        tokio::fs::write(
            dir.path().join("demo.cpp"),
            "namespace net {\nclass Client {\npublic:\n    int send(int x) {\n        return x;\n    }\n};\n}\nint top_fn() {\n    return 0;\n}\n",
        )
        .await
        .unwrap();
        let cpp_out = read_ok(dir.path(), &store, "demo.cpp:outline").await;
        assert!(cpp_out.contains("[mod] net"), "{cpp_out}");
        assert!(cpp_out.contains("[class] net::Client"), "{cpp_out}");
        assert!(cpp_out.contains("net::Client::send"), "{cpp_out}");
        assert!(cpp_out.contains("[fn] top_fn"), "{cpp_out}");

        // Java: class + annotated method (signature line skips `@Override`, block includes it)
        tokio::fs::write(
            dir.path().join("Service.java"),
            "public class Service {\n    @Override\n    public int run(int x) {\n        return x + 1;\n    }\n}\n",
        )
        .await
        .unwrap();
        let java_out = read_ok(dir.path(), &store, "Service.java:outline").await;
        assert!(java_out.contains("[class] Service"), "{java_out}");
        assert!(
            java_out.contains("L2-L5 (4 lines) [method] Service::run — public int run(int x) {"),
            "{java_out}"
        );

        // C#: namespace + class + method
        tokio::fs::write(
            dir.path().join("Worker.cs"),
            "namespace App {\n    public class Worker {\n        public void Execute() {\n        }\n    }\n}\n",
        )
        .await
        .unwrap();
        let cs_out = read_ok(dir.path(), &store, "Worker.cs:outline").await;
        assert!(cs_out.contains("[mod] App"), "{cs_out}");
        assert!(cs_out.contains("[class] App::Worker"), "{cs_out}");
        assert!(cs_out.contains("[method] App::Worker::Execute"), "{cs_out}");

        // Ruby: module + class + method
        tokio::fs::write(
            dir.path().join("greeter.rb"),
            "module Core\n  class Greeter\n    def hello\n      'hi'\n    end\n  end\nend\n",
        )
        .await
        .unwrap();
        let rb_out = read_ok(dir.path(), &store, "greeter.rb:outline").await;
        assert!(rb_out.contains("[mod] Core"), "{rb_out}");
        assert!(rb_out.contains("[class] Core::Greeter"), "{rb_out}");
        assert!(rb_out.contains("[method] Core::Greeter::hello"), "{rb_out}");

        // Swift: struct + func
        tokio::fs::write(
            dir.path().join("point.swift"),
            "public struct Point {\n    public func norm() -> Int {\n        return 0\n    }\n}\n",
        )
        .await
        .unwrap();
        let swift_out = read_ok(dir.path(), &store, "point.swift:outline").await;
        assert!(swift_out.contains("[struct] Point"), "{swift_out}");
        assert!(swift_out.contains("[method] Point::norm"), "{swift_out}");

        // Kotlin: class + fun
        tokio::fs::write(
            dir.path().join("Engine.kt"),
            "class Engine {\n    fun start(): Int {\n        return 1\n    }\n}\n",
        )
        .await
        .unwrap();
        let kt_out = read_ok(dir.path(), &store, "Engine.kt:outline").await;
        assert!(kt_out.contains("[class] Engine"), "{kt_out}");
        assert!(kt_out.contains("[method] Engine::start"), "{kt_out}");

        // PHP: class + method + top-level function
        tokio::fs::write(
            dir.path().join("app.php"),
            "<?php\nclass Router {\n    public function dispatch() {\n        return true;\n    }\n}\nfunction boot() {\n    return 1;\n}\n",
        )
        .await
        .unwrap();
        let php_out = read_ok(dir.path(), &store, "app.php:outline").await;
        assert!(php_out.contains("[class] Router"), "{php_out}");
        assert!(php_out.contains("[method] Router::dispatch"), "{php_out}");
        assert!(php_out.contains("[fn] boot"), "{php_out}");

        // Empty and comment-only supported source files.
        tokio::fs::write(dir.path().join("empty.rs"), "")
            .await
            .unwrap();
        let empty_rs = read_ok(dir.path(), &store, "empty.rs:outline").await;
        assert!(
            empty_rs.contains("(outline: 0 symbols, 0 total lines)"),
            "{empty_rs}"
        );
        tokio::fs::write(dir.path().join("comments.rs"), "// just a comment\n")
            .await
            .unwrap();
        let comments_rs = read_ok(dir.path(), &store, "comments.rs:outline").await;
        assert!(
            comments_rs.contains("(outline: 0 symbols, 1 total lines)"),
            "{comments_rs}"
        );

        // Anonymous register CUT sym: + PUT sym: overwrite + PUT <sym: @reg + single-line sym edit.
        let rs_path = dir.path().join("reg.rs");
        tokio::fs::write(
            &rs_path,
            "pub const VERSION: usize = 1;\n\npub fn alpha() -> i32 {\n    1\n}\n\npub fn beta() -> i32 {\n    2\n}\n",
        )
        .await
        .unwrap();
        let tag = extract_header(&read_ok(dir.path(), &store, "reg.rs").await);
        edit_ok(
            dir.path(),
            &store,
            &format!(
                "{tag}\nPUT sym:VERSION:\n+pub const VERSION: usize = 2;\nCUT sym:alpha\nPUT sym:beta"
            ),
        )
        .await;
        assert_eq!(
            tokio::fs::read_to_string(&rs_path).await.unwrap(),
            "pub const VERSION: usize = 2;\n\n\npub fn alpha() -> i32 {\n    1\n}\n"
        );
    }

    #[tokio::test]
    async fn dedup_resets_after_block_edit_and_eval_bridge_is_isolated_from_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let store = EditStore::new();

        // D2 regression: reading lines 1-40 then inserting 3 lines after line 5 must NOT cause
        // a subsequent `snapshot_read a.txt:20-30` to return a false "unchanged" dedup stub.
        let file_a = dir.path().join("a.txt");
        let initial: Vec<String> = (1..=40).map(|i| format!("orig-{i}")).collect();
        tokio::fs::write(&file_a, format!("{}\n", initial.join("\n")))
            .await
            .unwrap();

        let first = read_ok(dir.path(), &store, "a.txt:1-40").await;
        let tag1 = extract_header(&first);
        edit_ok(
            dir.path(),
            &store,
            &format!("{tag1}\nPUT >5:\n+ins-1\n+ins-2\n+ins-3"),
        )
        .await;

        let after_edit = read_ok(dir.path(), &store, "a.txt:20-30").await;
        assert!(
            !after_edit.contains("unchanged since earlier read"),
            "post-edit read must emit shifted lines under new tag, got: {after_edit}"
        );
        assert!(after_edit.contains("20:orig-17"), "{after_edit}");
        assert!(after_edit.contains("25:orig-22"), "{after_edit}");

        // Now repeating the exact same unchanged read under the newly emitted tag DOES dedup.
        let repeat = read_ok(dir.path(), &store, "a.txt:20-30").await;
        assert!(repeat.contains("unchanged since earlier read"), "{repeat}");

        // D3 regression (model -> bridge): eval bridge read still returns full content, never stub.
        let bridge_read_a = run_read_for_caller(
            dir.path(),
            &store,
            ReadArgs {
                path: "a.txt:20-22".to_string(),
                offset: None,
                limit: None,
            },
            ReadCaller::EvalBridge,
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .plain_text();
        assert!(
            !bridge_read_a.contains("unchanged since earlier read"),
            "eval bridge read must never return dedup stub: {bridge_read_a}"
        );
        assert!(bridge_read_a.contains("20:orig-17"), "{bridge_read_a}");

        // D3 regression (bridge -> model): eval bridge read on b.txt must NOT suppress model's first read.
        let file_b = dir.path().join("b.txt");
        tokio::fs::write(&file_b, "one\ntwo\nthree\n")
            .await
            .unwrap();

        let bridge_read_b = run_read_for_caller(
            dir.path(),
            &store,
            ReadArgs {
                path: "b.txt".to_string(),
                offset: None,
                limit: None,
            },
            ReadCaller::EvalBridge,
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .plain_text();
        assert!(bridge_read_b.contains("1:one"), "{bridge_read_b}");

        let model_first_b = read_ok(dir.path(), &store, "b.txt").await;
        assert!(
            !model_first_b.contains("unchanged since earlier read"),
            "model's first read must not be suppressed by eval bridge read: {model_first_b}"
        );
        assert!(model_first_b.contains("1:one"), "{model_first_b}");
    }

    #[tokio::test]
    async fn sym_includes_contiguous_doc_comments_and_respects_blank_lines_and_same_qualified_ambiguity(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = EditStore::new();
        let path = dir.path().join("docs.rs");
        tokio::fs::write(
            &path,
            concat!(
                "//! Module doc stays at top.\n",
                "\n",
                "// Section banner separated by blank line\n",
                "\n",
                "/// Adds one.\n",
                "/// Second doc line.\n",
                "#[inline]\n",
                "pub fn add_one(x: i32) -> i32 {\n",
                "    x + 1\n",
                "}\n",
                "\n",
                "/// Doubles.\n",
                "pub fn double(x: i32) -> i32 {\n",
                "    x * 2\n",
                "}\n",
            ),
        )
        .await
        .unwrap();

        let tag = extract_header(&read_ok(dir.path(), &store, "docs.rs").await);
        edit_ok(
            dir.path(),
            &store,
            &format!("{tag}\nCUT sym:add_one @r\nPUT >sym:double @r"),
        )
        .await;
        let result = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(result.starts_with(
            "//! Module doc stays at top.\n\n// Section banner separated by blank line\n"
        ));
        // Doc comments moved with `add_one`, NOT stranded above `/// Doubles.`.
        let doubles_idx = result.find("/// Doubles.").unwrap();
        let adds_idx = result.find("/// Adds one.").unwrap();
        assert!(
            adds_idx > doubles_idx,
            "add_one doc comment should have moved after double:\n{result}"
        );
        assert!(
            !result[..doubles_idx].contains("Adds one"),
            "add_one doc comment must not remain before double:\n{result}"
        );

        // N8: two methods sharing identical qualified name (`Foo::fmt`) omit futile `sym:Foo::fmt` suggestion.
        let dup_path = dir.path().join("dup.rs");
        tokio::fs::write(
            &dup_path,
            "struct Foo;\nimpl std::fmt::Debug for Foo {\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) }\n}\nimpl std::fmt::Display for Foo {\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) }\n}\n",
        )
        .await
        .unwrap();
        let dup_tag = extract_header(&read_ok(dir.path(), &store, "dup.rs").await);
        let err = run_edit(
            dir.path(),
            &store,
            EditArgs {
                input: format!("{dup_tag}\nPUT sym:Foo::fmt:\n+    fn fmt() {{}}"),
                diagnostics: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("Ambiguous symbol 'Foo::fmt'"), "{err}");
        assert!(
            !err.contains("Use a qualified name (sym:Foo::fmt)"),
            "must not suggest already-ambiguous qualified name: {err}"
        );
        assert!(err.contains("Use a line anchor (PUT "), "{err}");
    }

    #[tokio::test]
    async fn trailing_comments_never_pull_preceding_decl_and_go_c_ruby_python_attach_docs() {
        let dir = tempfile::tempdir().unwrap();
        let store = EditStore::new();

        // R2-D1 regression (TS): trailing comment on line 1 must NOT be pulled into `afterTrailing`.
        let ts_path = dir.path().join("trailing.ts");
        tokio::fs::write(
            &ts_path,
            "export const A = 1; // trailing note\nexport function afterTrailing() {\n  return A;\n}\n",
        )
        .await
        .unwrap();
        let ts_outline = read_ok(dir.path(), &store, "trailing.ts:outline").await;
        assert!(ts_outline.contains("L2-L4"), "{ts_outline}");
        let ts_tag = extract_header(&read_ok(dir.path(), &store, "trailing.ts").await);
        edit_ok(
            dir.path(),
            &store,
            &format!("{ts_tag}\nPUT sym:afterTrailing:\n+export function afterTrailing() {{\n+  return A + 1;\n+}}"),
        )
        .await;
        let ts_after = tokio::fs::read_to_string(&ts_path).await.unwrap();
        assert!(
            ts_after.contains("export const A = 1; // trailing note\n"),
            "trailing comment must not cause preceding decl to be deleted:\n{ts_after}"
        );
        assert!(ts_after.contains("return A + 1;"), "{ts_after}");

        // R2-D1 regression (Rust): trailing comment on `pub const A` must NOT be pulled into `after_trailing`.
        let rs_path = dir.path().join("trailing.rs");
        tokio::fs::write(
            &rs_path,
            "pub const A: u8 = 1; // note\npub fn after_trailing() -> u8 {\n    A\n}\n",
        )
        .await
        .unwrap();
        let rs_tag = extract_header(&read_ok(dir.path(), &store, "trailing.rs").await);
        edit_ok(
            dir.path(),
            &store,
            &format!("{rs_tag}\nPUT sym:after_trailing:\n+pub fn after_trailing() -> u8 {{\n+    A + 1\n+}}"),
        )
        .await;
        let rs_after = tokio::fs::read_to_string(&rs_path).await.unwrap();
        assert!(
            rs_after.contains("pub const A: u8 = 1; // note\n"),
            "{rs_after}"
        );

        // R2-D1 regression (Java): trailing comment on field must NOT be pulled into method.
        let java_path = dir.path().join("Trailing.java");
        tokio::fs::write(
            &java_path,
            "public class Trailing {\n    int a = 1; // field note\n    public int afterTrailing() {\n        return a;\n    }\n}\n",
        )
        .await
        .unwrap();
        let java_outline = read_ok(dir.path(), &store, "Trailing.java:outline").await;
        assert!(
            java_outline.contains("L3-L5 (3 lines) [method] Trailing::afterTrailing"),
            "{java_outline}"
        );

        // R2-D3 regression (Go): `CUT sym:First` -> `PUT >sym:Second` moves contiguous doc comment with `First`.
        let go_path = dir.path().join("ops.go");
        tokio::fs::write(
            &go_path,
            "package ops\n\n// First does one.\nfunc First() int {\n\treturn 1\n}\n\n// Second does two.\nfunc Second() int {\n\treturn 2\n}\n",
        )
        .await
        .unwrap();
        let go_tag = extract_header(&read_ok(dir.path(), &store, "ops.go").await);
        edit_ok(
            dir.path(),
            &store,
            &format!("{go_tag}\nCUT sym:First @g\nPUT >sym:Second @g"),
        )
        .await;
        let go_after = tokio::fs::read_to_string(&go_path).await.unwrap();
        let second_idx = go_after.find("// Second does two.").unwrap();
        let first_doc_idx = go_after.find("// First does one.").unwrap();
        assert!(
            first_doc_idx > second_idx,
            "Go doc comment should move with First:\n{go_after}"
        );

        // R2-D3 regression (C Doxygen `//!`, Ruby `#`, Python `#`): doc comments included in outline range.
        let c_path = dir.path().join("math.c");
        tokio::fs::write(
            &c_path,
            "//! Doxygen item doc\nint first(void) {\n    return 1;\n}\n",
        )
        .await
        .unwrap();
        let c_outline = read_ok(dir.path(), &store, "math.c:outline").await;
        assert!(
            c_outline.contains("L1-L4 (4 lines) [fn] first"),
            "{c_outline}"
        );

        let rb_path = dir.path().join("ops.rb");
        tokio::fs::write(&rb_path, "# Greets user.\ndef greet\n  'hi'\nend\n")
            .await
            .unwrap();
        let rb_outline = read_ok(dir.path(), &store, "ops.rb:outline").await;
        assert!(
            rb_outline.contains("L1-L4 (4 lines) [fn] greet"),
            "{rb_outline}"
        );

        let py_path = dir.path().join("ops.py");
        tokio::fs::write(&py_path, "# Helper doc.\ndef helper():\n    return 1\n")
            .await
            .unwrap();
        let py_outline = read_ok(dir.path(), &store, "ops.py:outline").await;
        assert!(
            py_outline.contains("L1-L3 (3 lines) [fn] helper"),
            "{py_outline}"
        );

        // R3-D1 regression: `#[attr] // reason`, `#[A] #[B]` on one line, and TS `@D() // reason`
        // or `@A() @B()` keep their attributes and doc comments attached during CUT/PUT sym:.
        let rs_attr_comment = dir.path().join("attr_comment.rs");
        tokio::fs::write(
            &rs_attr_comment,
            concat!(
                "/// Doc for one.\n",
                "#[allow(dead_code)] // used by tests only\n",
                "fn one() {}\n",
                "\n",
                "fn two() {}\n",
                "\n",
                "#[derive(Debug)] #[repr(C)]\n",
                "pub struct Stacked;\n",
                "\n",
                "pub struct Plain;\n",
            ),
        )
        .await
        .unwrap();
        let rs_ac_outline = read_ok(dir.path(), &store, "attr_comment.rs:outline").await;
        assert!(
            rs_ac_outline.contains("L1-L3 (3 lines) [fn] one"),
            "{rs_ac_outline}"
        );
        assert!(
            rs_ac_outline.contains("L7-L8 (2 lines) [struct] Stacked"),
            "{rs_ac_outline}"
        );
        let rs_ac_tag = extract_header(&read_ok(dir.path(), &store, "attr_comment.rs").await);
        edit_ok(
            dir.path(),
            &store,
            &format!("{rs_ac_tag}\nCUT sym:one @a\nPUT >sym:Plain @a"),
        )
        .await;
        let rs_ac_after = tokio::fs::read_to_string(&rs_attr_comment).await.unwrap();
        let two_idx = rs_ac_after.find("fn two()").unwrap();
        assert!(
            !rs_ac_after[..two_idx].contains("allow(dead_code)")
                && !rs_ac_after[..two_idx].contains("Doc for one"),
            "doc comment and attributed line must move with `one`, not remain above `two`:\n{rs_ac_after}"
        );

        let ts_dec = dir.path().join("dec.ts");
        tokio::fs::write(
            &ts_dec,
            "class Svc {\n  // doc\n  @D() // why\n  first() {}\n  @A() @B()\n  second() {}\n}\n",
        )
        .await
        .unwrap();
        let ts_dec_outline = read_ok(dir.path(), &store, "dec.ts:outline").await;
        assert!(
            ts_dec_outline.contains("L2-L4 (3 lines) [method] Svc::first"),
            "{ts_dec_outline}"
        );
        assert!(
            ts_dec_outline.contains("L5-L6 (2 lines) [method] Svc::second"),
            "{ts_dec_outline}"
        );

        // R3-D2 regression: first documented method of a Ruby or Python class/module attaches its comment.
        let rb_cls = dir.path().join("cls.rb");
        tokio::fs::write(
            &rb_cls,
            "class F\n  # doc first\n  def first\n    1\n  end\n\n  # doc second\n  def second\n    2\n  end\nend\n",
        )
        .await
        .unwrap();
        let rb_cls_outline = read_ok(dir.path(), &store, "cls.rb:outline").await;
        assert!(
            rb_cls_outline.contains("L2-L5 (4 lines) [method] F::first"),
            "{rb_cls_outline}"
        );
        let rb_cls_tag = extract_header(&read_ok(dir.path(), &store, "cls.rb").await);
        edit_ok(
            dir.path(),
            &store,
            &format!("{rb_cls_tag}\nCUT sym:F::first @m\nPUT >sym:F::second @m"),
        )
        .await;
        let rb_cls_after = tokio::fs::read_to_string(&rb_cls).await.unwrap();
        let rb_second_idx = rb_cls_after.find("# doc second").unwrap();
        assert!(
            !rb_cls_after[..rb_second_idx].contains("# doc first"),
            "Ruby first method doc should move with F::first:\n{rb_cls_after}"
        );

        let py_cls = dir.path().join("cls.py");
        tokio::fs::write(
            &py_cls,
            "#!/usr/bin/env python3\nclass F:\n    # doc first\n    def first(self):\n        return 1\n\n    # doc second\n    def second(self):\n        return 2\n",
        )
        .await
        .unwrap();
        let py_cls_outline = read_ok(dir.path(), &store, "cls.py:outline").await;
        assert!(
            py_cls_outline.contains("L2-L9 (8 lines) [class] F"),
            "shebang on L1 must not attach to class F:\n{py_cls_outline}"
        );
        assert!(
            py_cls_outline.contains("L3-L5 (3 lines) [method] F::first"),
            "Python first method doc must attach to F::first:\n{py_cls_outline}"
        );

        // R3-D3 regression: Kotlin KDoc (`/** ... */`) and Swift block doc comments attach cleanly.
        let kt_path = dir.path().join("Doc.kt");
        tokio::fs::write(
            &kt_path,
            "/**\n * KDoc for top.\n */\nfun top(): Int {\n    return 1\n}\n",
        )
        .await
        .unwrap();
        let kt_outline = read_ok(dir.path(), &store, "Doc.kt:outline").await;
        assert!(
            kt_outline.contains("L1-L6 (6 lines) [fn] top"),
            "{kt_outline}"
        );

        let swift_path = dir.path().join("Doc.swift");
        tokio::fs::write(
            &swift_path,
            "/** Swift block doc */\npublic func top() -> Int {\n    return 1\n}\n",
        )
        .await
        .unwrap();
        let swift_outline = read_ok(dir.path(), &store, "Doc.swift:outline").await;
        assert!(
            swift_outline.contains("L1-L4 (4 lines) [fn] top"),
            "{swift_outline}"
        );
    }

    #[tokio::test]
    async fn snapshot_read_tolerates_redundant_offset_limit_with_inline_range_and_rejects_conflicts(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        tokio::fs::write(&file, "l1\nl2\nl3\nl4\nl5\nl6\n")
            .await
            .unwrap();

        let store = EditStore::new();

        // Exact redundant limit matching inline range (`:1-3:full` + `limit: 3`) succeeds.
        let ok_exact = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "notes.md:1-3:full".to_string(),
                offset: None,
                limit: Some(3),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .plain_text();
        assert!(ok_exact.contains("1:l1"), "{ok_exact}");
        assert!(ok_exact.contains("3:l3"), "{ok_exact}");
        assert!(!ok_exact.contains("4:l4"), "{ok_exact}");

        // Matching offset + generous non-truncating limit also succeeds.
        let ok_match = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "notes.md:2-4:full".to_string(),
                offset: Some(2),
                limit: Some(20),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .plain_text();
        assert!(ok_match.contains("2:l2"), "{ok_match}");
        assert!(ok_match.contains("4:l4"), "{ok_match}");

        // Multi-range + non-truncating limit succeeds; multi-range + offset fails.
        let ok_multi = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "notes.md:1-2,5-6:full".to_string(),
                offset: None,
                limit: Some(4),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .plain_text();
        assert!(
            ok_multi.contains("1:l1") && ok_multi.contains("6:l6"),
            "{ok_multi}"
        );

        let err_multi_offset = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "notes.md:1-2,5-6:full".to_string(),
                offset: Some(1),
                limit: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            err_multi_offset.to_string().contains("conflicting offset"),
            "{err_multi_offset}"
        );

        // Smaller (truncating) limit is rejected rather than silently truncating the inline range.
        let err_small = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "notes.md:2-5:full".to_string(),
                offset: None,
                limit: Some(2),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            err_small.to_string().contains("smaller limit"),
            "{err_small}"
        );

        // Conflicting offset is rejected.
        let err_offset = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "notes.md:2-4:full".to_string(),
                offset: Some(1),
                limit: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            err_offset.to_string().contains("conflicting offset"),
            "{err_offset}"
        );

        // :outline + offset/limit and 0 values remain rejected.
        let err_outline = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "notes.md:outline".to_string(),
                offset: None,
                limit: Some(10),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            err_outline.to_string().contains(":outline"),
            "{err_outline}"
        );

        let err_zero = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "notes.md:1-3".to_string(),
                offset: None,
                limit: Some(0),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(err_zero.to_string().contains(">= 1"), "{err_zero}");
    }

    #[tokio::test]
    async fn block_edit_echoes_two_lines_of_surrounding_context_for_edits_and_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.ts");
        let initial = (1..=10)
            .map(|i| format!("const line{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        tokio::fs::write(&file, initial).await.unwrap();

        let store = EditStore::new();
        let tag1 = extract_header(&read_ok(dir.path(), &store, "sample.ts").await);

        // Replacing lines 5-6 echoes lines 3-4 (`|`), 5-6 (`:`), and 7-8 (`|`).
        let out1 = edit_ok(
            dir.path(),
            &store,
            &format!("{tag1}\nPUT 5.=6:\n+const line5 = 50;\n+const line6 = 60;"),
        )
        .await;
        assert!(out1.contains("3|const line3 = 3;"), "{out1}");
        assert!(out1.contains("4|const line4 = 4;"), "{out1}");
        assert!(out1.contains("5:const line5 = 50;"), "{out1}");
        assert!(out1.contains("6:const line6 = 60;"), "{out1}");
        assert!(out1.contains("7|const line7 = 7;"), "{out1}");
        assert!(out1.contains("8|const line8 = 8;"), "{out1}");
        assert!(!out1.contains("2|"), "{out1}");
        assert!(!out1.contains("9|"), "{out1}");

        // Deleting lines 5-6 echoes the 2 lines before and 2 lines after the deletion seam.
        let tag2 = extract_header(&out1);
        let out2 = edit_ok(dir.path(), &store, &format!("{tag2}\nCUT 5.=6")).await;
        assert!(out2.contains("3|const line3 = 3;"), "{out2}");
        assert!(out2.contains("4|const line4 = 4;"), "{out2}");
        assert!(out2.contains("5|const line7 = 7;"), "{out2}");
        assert!(out2.contains("6|const line8 = 8;"), "{out2}");
        assert!(!out2.contains("2|"), "{out2}");
        assert!(!out2.contains("7|"), "{out2}");

        // Boundary edits at BOF and EOF clamp cleanly without panicking.
        let tag3 = extract_header(&out2);
        let out3 = edit_ok(
            dir.path(),
            &store,
            &format!("{tag3}\nPUT 1.=1:\n+const first = 1;\nPUT 8.=8:\n+const last = 10;"),
        )
        .await;
        assert!(out3.contains("1:const first = 1;"), "{out3}");
        assert!(out3.contains("2|const line2 = 2;"), "{out3}");
        assert!(out3.contains("7|const line9 = 9;"), "{out3}");
        assert!(out3.contains("8:const last = 10;"), "{out3}");
    }

    #[tokio::test]
    async fn snapshot_read_supports_inline_mode_in_multirange_selectors_and_clarifies_outline_budget_units(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.ts");
        let body = (1..=20)
            .map(|i| format!("export const v{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        tokio::fs::write(&file, &body).await.unwrap();

        let store = EditStore::new();
        // Prime dedup cache by reading lines 1-20 once.
        let _ = read_ok(dir.path(), &store, "big.ts").await;

        // Per-range `:full` placement in comma-separated multi-range selectors works without FileNotFound.
        let r1 = read_ok(dir.path(), &store, "big.ts:2-3:full,18-19:full").await;
        assert!(r1.contains("2:export const v2 = 2;"), "{r1}");
        assert!(r1.contains("19:export const v19 = 19;"), "{r1}");

        let r2 = read_ok(dir.path(), &store, "big.ts:4-5:full,16-17").await;
        assert!(r2.contains("4:export const v4 = 4;"), "{r2}");
        assert!(r2.contains("17:export const v17 = 17;"), "{r2}");

        let r3 = read_ok(dir.path(), &store, "big.ts:2-3:raw,18-19:raw").await;
        assert!(!r3.starts_with("[big.ts#"), "{r3}");
        assert!(r3.contains("export const v2 = 2;"), "{r3}");
        assert!(r3.contains("export const v19 = 19;"), "{r3}");

        // Conflicting inline modes and duplicate standalone `:full` are still rejected cleanly.
        let conflict = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "big.ts:2-3:full,18-19:raw".to_string(),
                offset: None,
                limit: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            conflict
                .to_string()
                .contains("Cannot combine :raw with :full"),
            "{conflict}"
        );

        let outline_conflict = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "big.ts:2-3:outline,18-19".to_string(),
                offset: None,
                limit: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            outline_conflict
                .to_string()
                .contains("Cannot combine :outline with explicit line range selectors"),
            "{outline_conflict}"
        );

        let dup_full = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "big.ts:full:full".to_string(),
                offset: None,
                limit: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            dup_full.to_string().contains("Duplicate :full"),
            "{dup_full}"
        );

        // `extract_read_selector_path` strips inline-mode multi-range selectors for workspace inference.
        assert_eq!(
            extract_read_selector_path("apps/server/Orchestrator.ts:8855-8910:full,17335-17396"),
            "apps/server/Orchestrator.ts"
        );
        assert_eq!(
            extract_read_selector_path("C:\\repo\\file.ts:10-20:full,30-40:full"),
            "C:\\repo\\file.ts"
        );

        // Small outline budget clarifies that budget is in bytes (not lines) with an example.
        let small_budget = run_read(
            dir.path(),
            &store,
            ReadArgs {
                path: "big.ts:outline:budget=200".to_string(),
                offset: None,
                limit: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        let msg = small_budget.to_string();
        assert!(msg.contains("bytes (not lines)"), "{msg}");
        assert!(msg.contains(":outline:budget=4000"), "{msg}");
    }
}
