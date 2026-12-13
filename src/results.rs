//! Workspace-scoped structured result store (`res_N`) for large tool outputs.
//!
//! Persists complete structured payloads (`res_N.json`) and full text (`res_N.txt`) under
//! `<artifacts_dir>/results/` so `ast_grep` and `lsp` calls can return concise previews
//! while Python/JS `eval` cells inspect, filter, or group the complete dataset via
//! `tool.result(...)` and `tool.results()`.

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use regex::RegexBuilder;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::types::{RebarError, RebarResult};

/// Default number of items shown inline in a tool preview before truncation.
pub const DEFAULT_PREVIEW_ITEMS: usize = 50;

/// Default maximum byte budget for an inline tool preview.
pub const DEFAULT_PREVIEW_BYTES: usize = 12_288;

/// Maximum inline preview byte budget for Google Antigravity clients, staying safely
/// below Antigravity's ~10 KiB tool-output spill threshold.
pub const ANTIGRAVITY_PREVIEW_BYTES: usize = 8_192;

/// Regex compilation memory limit (1 MiB) for user-supplied `ResultQueryArgs::query` patterns.
const QUERY_REGEX_SIZE_LIMIT: usize = 1 << 20;

/// Okapi BM25 term-frequency saturation parameter for multi-term ranked result search.
const BM25_K1: f64 = 1.2;

/// Okapi BM25 document-length normalization parameter for multi-term ranked result search.
const BM25_B: f64 = 0.75;

/// Additive score bonus when the full lowercased query phrase appears verbatim in an item.
const BM25_PHRASE_BONUS: f64 = 0.5;

/// Bytes reserved for the trailing handle footer when spilling oversized `eval` output.
const EVAL_FOOTER_RESERVE_BYTES: usize = 240;

/// Return the inline preview byte budget tailored for an MCP client.
///
/// Clients whose name contains `"antigravity"` (ASCII case-insensitive) use
/// [`ANTIGRAVITY_PREVIEW_BYTES`] (`8_192`); all other clients use [`DEFAULT_PREVIEW_BYTES`].
#[must_use]
pub fn preview_bytes_for_client(client_name: Option<&str>) -> usize {
    match client_name {
        Some(name) if name.to_ascii_lowercase().contains("antigravity") => {
            ANTIGRAVITY_PREVIEW_BYTES
        }
        _ => DEFAULT_PREVIEW_BYTES,
    }
}

/// Maximum serialized JSON file size (256 KiB) inlined directly in an unfiltered
/// [`ResultStore::query_json`] envelope; larger payloads omit inline `items` so eval
/// runners hydrate directly from `path` on local disk.
pub const MAX_INLINE_RESULT_BYTES: usize = 256 * 1024;

/// Metadata describing one stored workspace result handle (`res_N`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultMeta {
    pub id: String,
    pub tool: String,
    pub summary: String,
    pub total: usize,
    pub shown: usize,
    pub truncated: bool,
    /// Optional 0-based index of the first omitted item in `items`, used when the inline
    /// preview is non-contiguous (e.g. head+tail `eval` previews or static+cochange `impact`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    #[serde(rename = "path", alias = "json_path")]
    pub json_path: PathBuf,
    pub text_path: PathBuf,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

/// Query arguments accepted by the eval bridge's `result` tool (`tool.result(...)`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResultQueryArgs {
    /// Result handle ID (`"res_1"`, `"latest"`, or `None` for the most recent result).
    #[serde(default)]
    pub id: Option<String>,
    /// Optional search query applied to each serialized item.
    ///
    /// - When `regex` is `true`, compiled as a case-insensitive regular expression.
    /// - When `regex` is `false` and the query has one token, performs case-insensitive
    ///   substring matching in original order.
    /// - When `regex` is `false` and the query has multiple whitespace-separated tokens,
    ///   requires all tokens (case-insensitive AND) and ranks matches via BM25 scoring.
    #[serde(default)]
    pub query: Option<String>,
    /// Interpret `query` as a case-insensitive regular expression instead of substring / BM25 search.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub regex: bool,
    /// Starting item offset for pagination (defaults to `0`).
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub offset: usize,
    /// Optional maximum number of items to return.
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Default)]
struct ResultStoreInner {
    next_id: u64,
    results: Vec<ResultMeta>,
}

/// Thread-safe per-workspace store for saved structured tool results (`res_1`, `res_2`, ...).
#[derive(Debug)]
pub struct ResultStore {
    artifacts_dir: PathBuf,
    inner: Mutex<ResultStoreInner>,
}

impl ResultStore {
    /// Create a new result store rooted under `artifacts_dir` (writes into `<artifacts_dir>/results`).
    pub fn new(artifacts_dir: PathBuf) -> Self {
        Self {
            artifacts_dir,
            inner: Mutex::new(ResultStoreInner::default()),
        }
    }

    /// Persist a tool result's full text and structured JSON items atomically as `res_N.{txt,json}`.
    #[allow(clippy::too_many_arguments)]
    pub fn save(
        &self,
        tool: impl Into<String>,
        summary: impl Into<String>,
        total: usize,
        shown: usize,
        truncated: bool,
        full_text: &str,
        items: Value,
    ) -> RebarResult<ResultMeta> {
        self.save_with_next_offset(
            tool, summary, total, shown, truncated, None, full_text, items,
        )
    }

    /// Persist a tool result with an explicit `next_offset` pointing to the first omitted item
    /// when the inline preview is non-contiguous (head+tail eval or static+cochange impact).
    #[allow(clippy::too_many_arguments)]
    pub fn save_with_next_offset(
        &self,
        tool: impl Into<String>,
        summary: impl Into<String>,
        total: usize,
        shown: usize,
        truncated: bool,
        next_offset: Option<usize>,
        full_text: &str,
        items: Value,
    ) -> RebarResult<ResultMeta> {
        let tool = tool.into();
        let summary = summary.into();

        let id = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.next_id += 1;
            format!("res_{}", inner.next_id)
        };

        let results_dir = self.artifacts_dir.join("results");
        fs::create_dir_all(&results_dir)?;
        let results_dir = fs::canonicalize(&results_dir).unwrap_or(results_dir);

        let json_path = results_dir.join(format!("{id}.json"));
        let text_path = results_dir.join(format!("{id}.txt"));

        let payload = json!({
            "id": id,
            "tool": tool,
            "summary": summary,
            "total": total,
            "shown": shown,
            "truncated": truncated,
            "path": json_path,
            "text_path": text_path,
            "items": items,
        });
        let json_bytes = serde_json::to_vec(&payload)?;

        write_atomic(&text_path, full_text.as_bytes())?;
        if let Err(err) = write_atomic(&json_path, &json_bytes) {
            let _ = fs::remove_file(&text_path);
            return Err(err);
        }

        let meta = ResultMeta {
            id,
            tool,
            summary,
            total,
            shown,
            truncated,
            next_offset,
            json_path,
            text_path,
        };

        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.results.push(meta.clone());
        Ok(meta)
    }

    /// Return all stored result metadata handles, newest first.
    pub fn list(&self) -> Vec<ResultMeta> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.results.iter().rev().cloned().collect()
    }

    /// Look up metadata for a specific result ID, or the latest saved result when `id` is
    /// `None` or `Some("latest")`.
    pub fn get(&self, id: Option<&str>) -> RebarResult<ResultMeta> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        match id.map(str::trim) {
            None | Some("") | Some("latest") => inner.results.last().cloned().ok_or_else(|| {
                RebarError::NotFound("No stored tool results in this workspace yet.".to_string())
            }),
            Some(target_id) => inner
                .results
                .iter()
                .rev()
                .find(|meta| meta.id == target_id)
                .cloned()
                .ok_or_else(|| {
                    RebarError::NotFound(format!(
                        "Result '{target_id}' not found in workspace result store."
                    ))
                }),
        }
    }

    /// Query a stored result and return a JSON envelope suitable for the eval bridge (`tool.result`).
    ///
    /// - When no `query`, `regex`, `offset`, or `limit` is provided, returns metadata plus `path`
    ///   and `text_path`, inlining `items` only when the JSON file is at most 256 KiB.
    /// - When `query` is provided with `regex: true`, filters `items` using a case-insensitive
    ///   regular expression (returning [`RebarError::InvalidInput`] on invalid patterns).
    /// - When `query` is provided with `regex: false`:
    ///   - A single-token query filters by case-insensitive substring in original order.
    ///   - A multi-token query requires all whitespace-separated tokens (case-insensitive AND)
    ///     and ranks matches via BM25 scoring with deterministic index tie-breaking.
    /// - Slices results to `[offset..offset + limit]`.
    pub fn query_json(&self, args: &ResultQueryArgs) -> RebarResult<Value> {
        let meta = self.get(args.id.as_deref())?;

        if args.query.is_none() && !args.regex && args.offset == 0 && args.limit.is_none() {
            let file_len = fs::metadata(&meta.json_path)?.len();
            let mut obj = Map::new();
            obj.insert("id".to_string(), json!(meta.id));
            obj.insert("tool".to_string(), json!(meta.tool));
            obj.insert("summary".to_string(), json!(meta.summary));
            obj.insert("total".to_string(), json!(meta.total));
            obj.insert("shown".to_string(), json!(meta.shown));
            obj.insert("truncated".to_string(), json!(meta.truncated));
            obj.insert("path".to_string(), json!(meta.json_path));
            obj.insert("text_path".to_string(), json!(meta.text_path));

            if file_len <= MAX_INLINE_RESULT_BYTES as u64 {
                let raw = fs::read(&meta.json_path)?;
                let mut payload: Value = serde_json::from_slice(&raw)?;
                if let Some(items) = payload.as_object_mut().and_then(|m| m.remove("items")) {
                    obj.insert("items".to_string(), items);
                }
            }

            return Ok(Value::Object(obj));
        }

        let raw = fs::read(&meta.json_path)?;
        let mut payload: Value = serde_json::from_slice(&raw)?;
        let all_items = match payload.as_object_mut().and_then(|m| m.remove("items")) {
            Some(Value::Array(arr)) => arr,
            Some(Value::Null) | None => Vec::new(),
            Some(other) => vec![other],
        };

        let filtered: Vec<Value> = match args.query.as_deref() {
            Some(q) if !q.is_empty() && args.regex => filter_items_regex(all_items, q)?,
            Some(q) if !q.is_empty() => filter_items_text(all_items, q)?,
            _ => all_items,
        };

        let matched = filtered.len();
        let start = args.offset.min(matched);
        let end = match args.limit {
            Some(lim) => start.saturating_add(lim).min(matched),
            None => matched,
        };
        let page: Vec<Value> = filtered.into_iter().skip(start).take(end - start).collect();
        let returned = page.len();

        Ok(json!({
            "id": meta.id,
            "tool": meta.tool,
            "summary": meta.summary,
            "total": meta.total,
            "shown": meta.shown,
            "truncated": meta.truncated,
            "matched": matched,
            "offset": args.offset,
            "returned": returned,
            "path": meta.json_path,
            "text_path": meta.text_path,
            "items": page,
        }))
    }

    /// Spill oversized `eval` cell output into the workspace result store as line items and
    /// return a head+tail preview with a continuation footer.
    ///
    /// When `full_text.len() <= preview_bytes`, returns `(full_text.to_string(), None)` without
    /// writing any files to disk.
    pub fn save_eval_output(
        &self,
        language: &str,
        full_text: &str,
        preview_bytes: usize,
    ) -> RebarResult<(String, Option<ResultMeta>)> {
        if full_text.len() <= preview_bytes {
            return Ok((full_text.to_string(), None));
        }

        let items: Vec<Value> = full_text
            .lines()
            .enumerate()
            .map(|(idx, line)| json!({ "line": idx + 1, "text": line }))
            .collect();
        let total_lines = items.len();

        let body_budget = preview_bytes.saturating_sub(EVAL_FOOTER_RESERVE_BYTES);
        let mut preview = format_head_tail_preview_inner(full_text, body_budget);
        let shown_lines = preview.shown_lines.min(total_lines);
        let first_omitted_offset = preview.head_lines.min(total_lines);

        let meta = self.save_with_next_offset(
            "eval",
            format!(
                "{language} eval output ({} bytes, {} lines)",
                full_text.len(),
                total_lines
            ),
            total_lines,
            shown_lines,
            true,
            Some(first_omitted_offset),
            full_text,
            Value::Array(items),
        )?;

        let mut footer = format_eval_footer(language, &meta);
        if preview_bytes > footer.len() + 1 && preview.text.len() + 1 + footer.len() > preview_bytes
        {
            preview = format_head_tail_preview_inner(full_text, preview_bytes - footer.len() - 1);
            let revised_meta = ResultMeta {
                shown: preview.shown_lines.min(total_lines),
                next_offset: Some(preview.head_lines.min(total_lines)),
                ..meta.clone()
            };
            footer = format_eval_footer(language, &revised_meta);
        }

        let preview_with_footer = if preview.text.is_empty() {
            footer
        } else if preview.text.ends_with('\n') {
            format!("{}{footer}", preview.text)
        } else {
            format!("{}\n{footer}", preview.text)
        };

        Ok((preview_with_footer, Some(meta)))
    }

    /// Format the trailing handle hint appended to tool output.
    pub fn format_footer(meta: &ResultMeta) -> String {
        if meta.truncated {
            let next_offset = meta.next_offset.unwrap_or(meta.shown);
            let next_limit = meta
                .total
                .saturating_sub(meta.shown)
                .clamp(1, DEFAULT_PREVIEW_ITEMS);
            format!(
                "[Full result saved as {} ({} total, showing {}). Page via result_read (id, offset={next_offset}). In eval use `await tool.result(\"{}\")`; next page: JS `await tool.result(\"{}\", {{ offset: {}, limit: {} }})` / Py `await tool.result(\"{}\", offset={}, limit={})` (also supports query/regex)]",
                meta.id, meta.total, meta.shown, meta.id, meta.id, next_offset, next_limit, meta.id, next_offset, next_limit
            )
        } else {
            format!(
                "[Result handle: {} ({} items) — use result_read or eval via `await tool.result(\"{}\")`]",
                meta.id, meta.total, meta.id
            )
        }
    }
}

/// Format a UTF-8 safe head (~65%) + omission banner + tail (~35%) preview bounded to `max_bytes`.
///
/// Returns `(preview, truncated)`. When `full_text.len() <= max_bytes`, returns the original text
/// unchanged with `truncated = false`.
#[must_use]
pub fn format_head_tail_preview(full_text: &str, max_bytes: usize) -> (String, bool) {
    let preview = format_head_tail_preview_inner(full_text, max_bytes);
    (preview.text, preview.truncated)
}

struct HeadTailPreview {
    text: String,
    truncated: bool,
    shown_lines: usize,
    head_lines: usize,
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn prefix_fallback(full_text: &str, max_bytes: usize) -> HeadTailPreview {
    if max_bytes == 0 {
        return HeadTailPreview {
            text: String::new(),
            truncated: true,
            shown_lines: 0,
            head_lines: 0,
        };
    }
    let (cut, text) = if max_bytes >= 3 {
        let cut = floor_char_boundary(full_text, max_bytes - 3);
        (cut, format!("{}...", &full_text[..cut]))
    } else {
        let cut = floor_char_boundary(full_text, max_bytes);
        (cut, full_text[..cut].to_string())
    };
    let prefix = &full_text[..cut];
    let at_line_end = cut == full_text.len()
        || full_text.as_bytes()[cut] == b'\n'
        || full_text[cut..].starts_with("\r\n");
    let complete_lines = if at_line_end {
        prefix.lines().count()
    } else {
        prefix.lines().count().saturating_sub(1)
    };
    HeadTailPreview {
        text,
        truncated: true,
        shown_lines: complete_lines,
        head_lines: complete_lines,
    }
}

fn format_head_tail_preview_inner(full_text: &str, max_bytes: usize) -> HeadTailPreview {
    if full_text.len() <= max_bytes {
        let lines = full_text.lines().count();
        return HeadTailPreview {
            text: full_text.to_string(),
            truncated: false,
            shown_lines: lines,
            head_lines: lines,
        };
    }
    if max_bytes == 0 {
        return HeadTailPreview {
            text: String::new(),
            truncated: true,
            shown_lines: 0,
            head_lines: 0,
        };
    }

    let max_lines = full_text.bytes().filter(|&b| b == b'\n').count() + 1;
    let worst_sep_len = format!(
        "\n... [omitted {} bytes / {} lines] ...\n",
        full_text.len(),
        max_lines
    )
    .len();
    let available = max_bytes.saturating_sub(worst_sep_len);
    if available < 2 {
        return prefix_fallback(full_text, max_bytes);
    }

    let head_budget = ((available * 65) / 100).max(1);
    let tail_budget = available.saturating_sub(head_budget);

    let mut head_end = floor_char_boundary(full_text, head_budget);
    if head_end > 0 {
        if let Some(nl) = full_text[..head_end].rfind('\n') {
            if nl > 0 && nl >= head_end / 2 {
                head_end = nl;
            }
        }
    }

    let tail_target = full_text.len().saturating_sub(tail_budget).max(head_end);
    let mut tail_start = ceil_char_boundary(full_text, tail_target);
    if tail_start < full_text.len() {
        if let Some(rel_nl) = full_text[tail_start..].find('\n') {
            let candidate = tail_start + rel_nl + 1;
            let orig_tail = full_text.len().saturating_sub(tail_start);
            let snapped_tail = full_text.len().saturating_sub(candidate);
            if snapped_tail > 0 && snapped_tail >= orig_tail / 2 {
                tail_start = candidate;
            }
        }
    }

    if tail_start <= head_end || (head_end == 0 && tail_start == full_text.len()) {
        return prefix_fallback(full_text, max_bytes);
    }

    let head = &full_text[..head_end];
    let omitted = &full_text[head_end..tail_start];
    let tail = &full_text[tail_start..];

    let omitted_bytes = omitted.len();
    let omitted_lines = omitted
        .strip_prefix("\r\n")
        .or_else(|| omitted.strip_prefix('\n'))
        .unwrap_or(omitted)
        .lines()
        .count()
        .max(usize::from(omitted_bytes > 0));

    let sep = format!("\n... [omitted {omitted_bytes} bytes / {omitted_lines} lines] ...\n");
    let mut preview = String::with_capacity(head.len() + sep.len() + tail.len());
    preview.push_str(head);
    preview.push_str(&sep);
    preview.push_str(tail);

    if preview.len() > max_bytes {
        return prefix_fallback(full_text, max_bytes);
    }

    // Count only completely shown lines so a mid-line cut on giant single lines never causes
    // the continuation `offset` to skip the truncated remainder of the head line.
    let head_at_line_end = head_end == full_text.len()
        || full_text.as_bytes()[head_end] == b'\n'
        || full_text[head_end..].starts_with("\r\n");
    let head_lines = if head_at_line_end {
        head.lines().count()
    } else {
        head.lines().count().saturating_sub(1)
    };
    let tail_at_line_start = tail_start == 0 || full_text.as_bytes()[tail_start - 1] == b'\n';
    let tail_lines = if tail_at_line_start {
        tail.lines().count()
    } else {
        tail.lines().count().saturating_sub(1)
    };
    let shown_lines = head_lines + tail_lines;
    HeadTailPreview {
        text: preview,
        truncated: true,
        shown_lines,
        head_lines,
    }
}

fn format_eval_footer(language: &str, meta: &ResultMeta) -> String {
    let next_offset = meta.next_offset.unwrap_or(meta.shown);
    let next_limit = meta
        .total
        .saturating_sub(meta.shown)
        .clamp(1, DEFAULT_PREVIEW_ITEMS);
    if language.eq_ignore_ascii_case("py") {
        format!(
            "[Full result saved as {} ({} total, showing {}). Next omitted lines: `await tool.result(\"{}\", offset={}, limit={})`, filter with `query=\"...\", regex=True`, or read `.text`]",
            meta.id, meta.total, meta.shown, meta.id, next_offset, next_limit
        )
    } else {
        format!(
            "[Full result saved as {} ({} total, showing {}). Next omitted lines: `await tool.result(\"{}\", {{ offset: {}, limit: {} }})`, filter with `{{ query: \"...\", regex: true }}`, or read `.text`]",
            meta.id, meta.total, meta.shown, meta.id, next_offset, next_limit
        )
    }
}

fn item_search_text(item: &Value) -> RebarResult<Cow<'_, str>> {
    match item {
        Value::String(s) => Ok(Cow::Borrowed(s.as_str())),
        other => Ok(Cow::Owned(serde_json::to_string(other)?)),
    }
}

fn item_matches_regex(item: &Value, re: &regex::Regex) -> RebarResult<bool> {
    if let Value::Object(map) = item {
        if map
            .values()
            .any(|v| v.as_str().is_some_and(|s| re.is_match(s)))
        {
            return Ok(true);
        }
    }
    let text = item_search_text(item)?;
    Ok(re.is_match(text.as_ref()))
}

fn filter_items_regex(all_items: Vec<Value>, pattern: &str) -> RebarResult<Vec<Value>> {
    let re = RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(QUERY_REGEX_SIZE_LIMIT)
        .build()
        .map_err(|err| {
            RebarError::InvalidInput(format!("Invalid regex query {pattern:?}: {err}"))
        })?;
    let mut out = Vec::new();
    for item in all_items {
        if item_matches_regex(&item, &re)? {
            out.push(item);
        }
    }
    Ok(out)
}

fn filter_items_text(all_items: Vec<Value>, query: &str) -> RebarResult<Vec<Value>> {
    let tokens: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if tokens.len() <= 1 {
        let needle = query.to_lowercase();
        let mut out = Vec::new();
        for item in all_items {
            let text = item_search_text(&item)?;
            if text.to_lowercase().contains(&needle) {
                out.push(item);
            }
        }
        return Ok(out);
    }

    if all_items.is_empty() {
        return Ok(Vec::new());
    }

    // Deduplicate query terms in first-seen order so repeated words do not skew BM25 weights.
    let mut unique_tokens: Vec<String> = Vec::with_capacity(tokens.len());
    for token in tokens {
        if !unique_tokens.contains(&token) {
            unique_tokens.push(token);
        }
    }

    let full_phrase = query.to_lowercase();
    let corpus_len = all_items.len();
    let mut doc_freq = vec![0usize; unique_tokens.len()];
    let mut total_doc_len: usize = 0;

    struct MatchedDoc {
        orig_idx: usize,
        item: Value,
        doc_len: usize,
        term_freqs: Vec<usize>,
        has_phrase: bool,
    }

    let mut matched_docs: Vec<MatchedDoc> = Vec::new();
    for (orig_idx, item) in all_items.into_iter().enumerate() {
        let lower = item_search_text(&item)?.to_lowercase();
        let doc_len = lower.len().max(1);
        total_doc_len = total_doc_len.saturating_add(doc_len);

        let mut term_freqs = Vec::with_capacity(unique_tokens.len());
        let mut all_present = true;
        for (t_idx, token) in unique_tokens.iter().enumerate() {
            let tf = lower.matches(token.as_str()).count();
            if tf > 0 {
                doc_freq[t_idx] += 1;
            } else {
                all_present = false;
            }
            term_freqs.push(tf);
        }

        if all_present {
            let has_phrase = lower.contains(&full_phrase);
            matched_docs.push(MatchedDoc {
                orig_idx,
                item,
                doc_len,
                term_freqs,
                has_phrase,
            });
        }
    }

    if matched_docs.is_empty() {
        return Ok(Vec::new());
    }

    let n = corpus_len as f64;
    let avg_dl = (total_doc_len as f64) / n;
    let idf: Vec<f64> = doc_freq
        .iter()
        .map(|&df| {
            let df_f = df as f64;
            (((n - df_f + 0.5) / (df_f + 0.5)) + 1.0).ln()
        })
        .collect();

    let mut scored: Vec<(f64, usize, Value)> = matched_docs
        .into_iter()
        .map(|doc| {
            let norm = 1.0 - BM25_B + BM25_B * ((doc.doc_len as f64) / avg_dl);
            let mut score = 0.0_f64;
            for (t_idx, &tf_count) in doc.term_freqs.iter().enumerate() {
                let tf = tf_count as f64;
                score += idf[t_idx] * (tf * (BM25_K1 + 1.0)) / (tf + BM25_K1 * norm);
            }
            if doc.has_phrase {
                score += BM25_PHRASE_BONUS;
            }
            (score, doc.orig_idx, doc.item)
        })
        .collect();

    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(scored.into_iter().map(|(_, _, item)| item).collect())
}

fn write_atomic(target: &Path, bytes: &[u8]) -> RebarResult<()> {
    let parent = target.parent().ok_or_else(|| {
        RebarError::Internal(format!(
            "Target path has no parent directory: {}",
            target.display()
        ))
    })?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("result");
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));

    if let Err(err) = fs::write(&tmp_path, bytes) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RebarError::Io(err));
    }
    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RebarError::Io(err));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn store_is_send_sync_and_constants_match_contract() {
        assert_send_sync::<ResultStore>();
        assert_eq!(DEFAULT_PREVIEW_ITEMS, 50);
        assert_eq!(DEFAULT_PREVIEW_BYTES, 12_288);
        assert_eq!(ANTIGRAVITY_PREVIEW_BYTES, 8_192);
    }

    #[test]
    fn preview_bytes_for_client_adapts_for_antigravity() {
        assert_eq!(preview_bytes_for_client(None), DEFAULT_PREVIEW_BYTES);
        assert_eq!(
            preview_bytes_for_client(Some("claude-code")),
            DEFAULT_PREVIEW_BYTES
        );
        assert_eq!(
            preview_bytes_for_client(Some("codex")),
            DEFAULT_PREVIEW_BYTES
        );
        assert_eq!(
            preview_bytes_for_client(Some("antigravity-acp")),
            ANTIGRAVITY_PREVIEW_BYTES
        );
        assert_eq!(
            preview_bytes_for_client(Some("Google Antigravity IDE")),
            ANTIGRAVITY_PREVIEW_BYTES
        );
        assert_eq!(
            preview_bytes_for_client(Some("ANTIGRAVITY")),
            ANTIGRAVITY_PREVIEW_BYTES
        );
    }

    #[test]
    fn save_list_get_latest_and_footer_formatting() {
        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::new(dir.path().to_path_buf());

        // Empty store returns NotFound for latest and explicit IDs.
        assert!(store.list().is_empty());
        assert!(matches!(store.get(None), Err(RebarError::NotFound(_))));
        assert!(matches!(
            store.get(Some("latest")),
            Err(RebarError::NotFound(_))
        ));
        assert!(matches!(
            store.get(Some("res_1")),
            Err(RebarError::NotFound(_))
        ));

        let m1 = store
            .save(
                "ast_grep",
                "3 matches for console.log($X)",
                3,
                3,
                false,
                "a.ts:1\nb.ts:2\nc.ts:3\n",
                json!([
                    {"path": "a.ts", "line": 1, "text": "console.log(1)"},
                    {"path": "b.ts", "line": 2, "text": "console.log(2)"},
                    {"path": "c.ts", "line": 3, "text": "console.log(3)"}
                ]),
            )
            .unwrap();
        assert_eq!(m1.id, "res_1");
        assert!(m1.json_path.exists());
        assert!(m1.text_path.exists());
        assert_eq!(
            fs::read_to_string(&m1.text_path).unwrap(),
            "a.ts:1\nb.ts:2\nc.ts:3\n"
        );
        assert_eq!(
            ResultStore::format_footer(&m1),
            "[Result handle: res_1 (3 items) — use result_read or eval via `await tool.result(\"res_1\")`]"
        );

        let m2 = store
            .save(
                "lsp",
                "120 references to render()",
                120,
                50,
                true,
                "full text here",
                json!([{"path": "ui.ts", "line": 10}]),
            )
            .unwrap();
        assert_eq!(m2.id, "res_2");
        let footer2 = ResultStore::format_footer(&m2);
        assert!(footer2.contains("[Full result saved as res_2 (120 total, showing 50)."));
        assert!(footer2.contains("await tool.result(\"res_2\")"));
        assert!(footer2.contains("await tool.result(\"res_2\", { offset: 50, limit: 50 })"));
        assert!(footer2.contains("await tool.result(\"res_2\", offset=50, limit=50)"));

        // When fewer than DEFAULT_PREVIEW_ITEMS remain, next limit reflects exact remaining count.
        let m3 = store
            .save(
                "ast_grep",
                "65 matches",
                65,
                50,
                true,
                "full text",
                json!([{"path": "x.ts", "line": 1}]),
            )
            .unwrap();
        let footer3 = ResultStore::format_footer(&m3);
        assert!(footer3.contains("[Full result saved as res_3 (65 total, showing 50)."));
        assert!(footer3.contains("await tool.result(\"res_3\", { offset: 50, limit: 15 })"));
        assert!(footer3.contains("await tool.result(\"res_3\", offset=50, limit=15)"));

        // Custom `next_offset` overrides `shown` when preview is non-contiguous (e.g. impact).
        let m4 = store
            .save_with_next_offset(
                "lsp",
                "70 callers + 2 co-change",
                72,
                52,
                true,
                Some(50),
                "full text",
                json!([{"path": "a.rs", "line": 1}]),
            )
            .unwrap();
        let footer4 = ResultStore::format_footer(&m4);
        assert!(footer4.contains("offset: 50, limit: 20"));
        assert!(footer4.contains("offset=50, limit=20"));

        // List is newest-first.
        let listed = store.list();
        assert_eq!(listed.len(), 4);
        assert_eq!(listed[0].id, "res_4");
        assert_eq!(listed[1].id, "res_3");
        assert_eq!(listed[2].id, "res_2");
        assert_eq!(listed[3].id, "res_1");

        // `get(None)` and `get(Some("latest"))` resolve to res_4.
        assert_eq!(store.get(None).unwrap().id, "res_4");
        assert_eq!(store.get(Some("latest")).unwrap().id, "res_4");
        assert_eq!(store.get(Some("res_1")).unwrap().id, "res_1");

        // Serialized ResultMeta uses `"path"` key matching eval runner contract,
        // and deserializes both `"path"` and `"json_path"`.
        let serialized = serde_json::to_value(&m1).unwrap();
        assert_eq!(serialized["path"], json!(m1.json_path));
        assert_eq!(serialized["text_path"], json!(m1.text_path));
        let roundtrip: ResultMeta = serde_json::from_value(serialized).unwrap();
        assert_eq!(roundtrip, m1);

        // No leftover `.tmp` files in `<artifacts_dir>/results`.
        let entries: Vec<_> = fs::read_dir(dir.path().join("results"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert!(entries.iter().all(|name| !name.ends_with(".tmp")));
    }

    #[test]
    fn query_json_inlines_small_results_and_filters_with_pagination() {
        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::new(dir.path().to_path_buf());

        store
            .save(
                "ast_grep",
                "5 matches",
                5,
                5,
                false,
                "lines",
                json!([
                    {"path": "src/Alpha.rs", "line": 1, "code": "foo_bar()"},
                    {"path": "src/beta.rs", "line": 2, "code": "baz()"},
                    {"path": "src/gamma.rs", "line": 3, "code": "FOO_QUX()"},
                    {"path": "src/delta.rs", "line": 4, "code": "foo_last()"},
                    {"path": "src/epsilon.rs", "line": 5, "code": "other()"}
                ]),
            )
            .unwrap();

        // Unfiltered small result includes inline items + path + text_path.
        let full = store.query_json(&ResultQueryArgs::default()).unwrap();
        assert_eq!(full["id"], "res_1");
        assert!(full["path"].as_str().unwrap().ends_with("res_1.json"));
        assert!(full["text_path"].as_str().unwrap().ends_with("res_1.txt"));
        assert_eq!(full["items"].as_array().unwrap().len(), 5);

        // Case-insensitive query + offset + limit.
        let filtered = store
            .query_json(&ResultQueryArgs {
                id: Some("res_1".to_string()),
                query: Some("FOO".to_string()),
                regex: false,
                offset: 1,
                limit: Some(1),
            })
            .unwrap();
        assert_eq!(filtered["total"], 5);
        assert_eq!(filtered["matched"], 3);
        assert_eq!(filtered["offset"], 1);
        assert_eq!(filtered["returned"], 1);
        let page = filtered["items"].as_array().unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0]["path"], "src/gamma.rs");

        // Huge offset saturates cleanly without panicking.
        let empty_page = store
            .query_json(&ResultQueryArgs {
                id: Some("latest".to_string()),
                query: None,
                regex: false,
                offset: usize::MAX,
                limit: Some(10),
            })
            .unwrap();
        assert_eq!(empty_page["matched"], 5);
        assert_eq!(empty_page["returned"], 0);
        assert!(empty_page["items"].as_array().unwrap().is_empty());

        // ResultQueryArgs accepts explicit null offset and regex.
        let parsed: ResultQueryArgs = serde_json::from_str(
            r#"{"id": "res_1", "query": null, "regex": null, "offset": null, "limit": null}"#,
        )
        .unwrap();
        assert_eq!(parsed.offset, 0);
        assert!(!parsed.regex);
        assert!(parsed.limit.is_none());
    }

    #[test]
    fn query_json_supports_regex_filtering_and_rejects_invalid_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::new(dir.path().to_path_buf());

        store
            .save(
                "eval",
                "5 lines",
                5,
                5,
                false,
                "lines",
                json!([
                    {"line": 1, "text": "INFO startup complete"},
                    {"line": 2, "text": "ERR_404 not found"},
                    {"line": 3, "text": "err_500 internal error"},
                    {"line": 4, "text": "WARN retrying request"},
                    {"line": 5, "text": "ERR_abc ignored"}
                ]),
            )
            .unwrap();

        let matched = store
            .query_json(&ResultQueryArgs {
                id: Some("res_1".to_string()),
                query: Some(r"err_\d{3}".to_string()),
                regex: true,
                offset: 0,
                limit: None,
            })
            .unwrap();
        assert_eq!(matched["matched"], 2);
        let items = matched["items"].as_array().unwrap();
        assert_eq!(items[0]["line"], 2);
        assert_eq!(items[1]["line"], 3);

        // Invalid regex returns InvalidInput cleanly.
        let err = store
            .query_json(&ResultQueryArgs {
                id: Some("res_1".to_string()),
                query: Some("[unclosed(".to_string()),
                regex: true,
                offset: 0,
                limit: None,
            })
            .unwrap_err();
        assert!(matches!(err, RebarError::InvalidInput(_)));
    }

    #[test]
    fn query_json_multi_term_and_bm25_ranking_is_relevant_and_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::new(dir.path().to_path_buf());

        let filler = "unrelated_padding_text ".repeat(20);
        store
            .save(
                "lsp",
                "6 items",
                6,
                6,
                false,
                "items",
                json!([
                    // Only contains one of the two query terms -> excluded by AND.
                    {"id": "only_auth", "text": "auth middleware check"},
                    // Long doc mentioning both terms once, separated.
                    {"id": "long_both", "text": format!("auth {filler} token")},
                    // Concise doc with high TF + exact phrase match -> should rank #1.
                    {"id": "dense_phrase", "text": "auth token auth token verify token"},
                    // Tie-breaker test pair: identical content, different original index.
                    {"id": "tie_first", "text": "verify auth and token"},
                    {"id": "tie_second", "text": "verify auth and token"},
                    // Concise exact phrase match with TF=1.
                    {"id": "short_phrase", "text": "auth token check"}
                ]),
            )
            .unwrap();

        let ranked = store
            .query_json(&ResultQueryArgs {
                id: Some("res_1".to_string()),
                query: Some("auth token".to_string()),
                regex: false,
                offset: 0,
                limit: None,
            })
            .unwrap();
        assert_eq!(ranked["matched"], 5);
        let ids: Vec<&str> = ranked["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_str().unwrap())
            .collect();

        // Exact phrase + high TF ranks ahead of long separated doc; only_auth excluded.
        assert!(!ids.contains(&"only_auth"));
        assert_eq!(ids[0], "dense_phrase");
        assert_eq!(ids[1], "short_phrase");
        assert_eq!(*ids.last().unwrap(), "long_both");

        // Equal-score ties preserve original item index order deterministically.
        let pos_first = ids.iter().position(|&id| id == "tie_first").unwrap();
        let pos_second = ids.iter().position(|&id| id == "tie_second").unwrap();
        assert!(pos_first < pos_second);

        // Repeat query yields byte-for-byte identical order.
        let ranked_again = store
            .query_json(&ResultQueryArgs {
                id: Some("res_1".to_string()),
                query: Some("AUTH TOKEN".to_string()),
                regex: false,
                offset: 0,
                limit: None,
            })
            .unwrap();
        assert_eq!(ranked["items"], ranked_again["items"]);
    }

    #[test]
    fn format_head_tail_preview_handles_utf8_newlines_and_tiny_budgets() {
        // Fits within budget -> unchanged, truncated = false.
        let short = "hello\nworld";
        let (preview, truncated) = format_head_tail_preview(short, short.len());
        assert_eq!(preview, short);
        assert!(!truncated);

        // Multi-line text produces head (~65%) + omission banner + tail (~35%) within budget.
        let lines: Vec<String> = (1..=200)
            .map(|i| format!("line_{i:03}: payload value for row {i}"))
            .collect();
        let full = lines.join("\n");
        let (preview, truncated) = format_head_tail_preview(&full, 600);
        assert!(truncated);
        assert!(preview.len() <= 600, "len={}", preview.len());
        assert!(preview.starts_with("line_001:"));
        assert!(preview.contains("... [omitted "));
        assert!(preview.contains("bytes / "));
        assert!(preview.contains("lines] ..."));
        assert!(preview.ends_with("row 200"));

        // Multibyte UTF-8 (emoji + CJK) never panics or splits code points across any budget.
        let utf8_lines: Vec<String> = (1..=60)
            .map(|i| format!("行{i:02}: 🦀 café 日本語 — テスト"))
            .collect();
        let utf8_full = utf8_lines.join("\n");
        for budget in [0, 1, 2, 3, 4, 10, 40, 80, 120, 250, 500] {
            let (out, trunc) = format_head_tail_preview(&utf8_full, budget);
            assert!(trunc, "expected truncated for budget={budget}");
            assert!(
                out.len() <= budget,
                "preview len {} exceeded budget {budget}",
                out.len()
            );
        }

        // Single huge minified line with multibyte chars also stays within budget.
        let minified = "🦀中".repeat(200);
        let (out, trunc) = format_head_tail_preview(&minified, 150);
        assert!(trunc);
        assert!(out.len() <= 150);
        assert!(out.contains("... [omitted "));
    }

    #[test]
    fn save_eval_output_spills_oversized_text_and_supports_result_queries() {
        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::new(dir.path().to_path_buf());

        // Small output returns verbatim with no spill.
        let (inline, meta_none) = store.save_eval_output("py", "short output", 512).unwrap();
        assert_eq!(inline, "short output");
        assert!(meta_none.is_none());
        assert!(store.list().is_empty());

        // Oversized output with empty lines spills cleanly, stays under budget, and is queryable.
        let mut lines = Vec::new();
        for i in 1..=300 {
            if i == 150 {
                lines.push(String::new());
            } else if i == 151 {
                lines.push("TARGET_NEEDLE_42: auth token failure in worker".to_string());
            } else {
                lines.push(format!("log line {i:03}: routine output entry number {i}"));
            }
        }
        let full_output = lines.join("\n");
        assert!(full_output.len() > ANTIGRAVITY_PREVIEW_BYTES);

        let (preview, meta_opt) = store
            .save_eval_output("py", &full_output, ANTIGRAVITY_PREVIEW_BYTES)
            .unwrap();
        let meta = meta_opt.expect("expected spilled ResultMeta");
        assert_eq!(meta.id, "res_1");
        assert_eq!(meta.tool, "eval");
        assert_eq!(meta.total, 300);
        assert!(meta.truncated);
        assert!(meta.shown > 0 && meta.shown < meta.total);
        assert!(
            preview.len() <= ANTIGRAVITY_PREVIEW_BYTES,
            "preview len {} exceeded budget {}",
            preview.len(),
            ANTIGRAVITY_PREVIEW_BYTES
        );
        assert!(preview.contains("[Full result saved as res_1 (300 total, showing "));
        assert!(preview.contains("await tool.result(\"res_1\", offset="));
        assert!(preview.contains("regex=True"));
        assert!(!preview.contains("{ offset:"));
        assert!(preview.contains(".text"));
        assert_eq!(fs::read_to_string(&meta.text_path).unwrap(), full_output);

        // Following `meta.next_offset` starts at the exact first omitted line right after the head block.
        let next_off = meta
            .next_offset
            .expect("eval spill must record head_lines offset");
        assert!(
            next_off < meta.shown,
            "head offset ({next_off}) must be smaller than total shown ({}) so middle lines are not skipped",
            meta.shown
        );
        let head_part = preview.split("\n... [omitted ").next().unwrap();
        let last_head_line = head_part.lines().last().unwrap();
        assert!(
            last_head_line.starts_with(&format!("log line {next_off:03}:")),
            "expected head to end at line {next_off}, got: {last_head_line}"
        );
        let next_page = store
            .query_json(&ResultQueryArgs {
                id: Some("res_1".to_string()),
                query: None,
                regex: false,
                offset: next_off,
                limit: Some(1),
            })
            .unwrap();
        assert_eq!(next_page["items"][0]["line"], next_off + 1);

        // JS eval spill uses valid JS object literal syntax.
        let (js_preview, _) = store
            .save_eval_output("js", &full_output, ANTIGRAVITY_PREVIEW_BYTES)
            .unwrap();
        assert!(js_preview.contains("{ offset:"));
        assert!(js_preview.contains("regex: true"));

        // Query spilled lines via anchored regex matching the `text` field and verify empty line at 150.
        let needle = store
            .query_json(&ResultQueryArgs {
                id: Some("res_1".to_string()),
                query: Some(r"^target_needle_\d+:.*worker$".to_string()),
                regex: true,
                offset: 0,
                limit: Some(5),
            })
            .unwrap();
        assert_eq!(needle["matched"], 1);
        assert_eq!(needle["items"][0]["line"], 151);

        let blank_slice = store
            .query_json(&ResultQueryArgs {
                id: Some("res_1".to_string()),
                query: None,
                regex: false,
                offset: 149,
                limit: Some(2),
            })
            .unwrap();
        assert_eq!(blank_slice["items"][0]["line"], 150);
        assert_eq!(blank_slice["items"][0]["text"], "");
        assert_eq!(blank_slice["items"][1]["line"], 151);
    }

    #[test]
    fn query_json_omits_inline_items_above_256kb_threshold_while_supporting_filtered_queries() {
        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::new(dir.path().to_path_buf());

        // Construct > 256 KiB of structured items.
        let payload_chunk = "x".repeat(256);
        let items: Vec<Value> = (0..1_200)
            .map(|i| {
                json!({
                    "index": i,
                    "path": format!("pkg_{}/file_{i}.rs", i % 10),
                    "snippet": format!("match_{i}_{payload_chunk}")
                })
            })
            .collect();

        let meta = store
            .save(
                "ast_grep",
                "1200 matches across 10 packages",
                items.len(),
                DEFAULT_PREVIEW_ITEMS,
                true,
                "full text summary",
                Value::Array(items),
            )
            .unwrap();

        let disk_size = fs::metadata(&meta.json_path).unwrap().len();
        assert!(
            disk_size > MAX_INLINE_RESULT_BYTES as u64,
            "expected JSON file > 256 KiB, got {disk_size}"
        );

        // Unfiltered envelope omits inline `items` so runners hydrate from `path` on disk.
        let envelope = store.query_json(&ResultQueryArgs::default()).unwrap();
        assert_eq!(envelope["id"], "res_1");
        assert_eq!(envelope["total"], 1_200);
        assert_eq!(envelope["shown"], DEFAULT_PREVIEW_ITEMS);
        assert_eq!(envelope["truncated"].as_bool(), Some(true));
        assert!(envelope.get("items").is_none());
        assert_eq!(envelope["path"], json!(meta.json_path));
        assert_eq!(envelope["text_path"], json!(meta.text_path));

        // Reading directly from `path` yields all 1,200 items intact.
        let on_disk: Value = serde_json::from_slice(&fs::read(&meta.json_path).unwrap()).unwrap();
        assert_eq!(on_disk["items"].as_array().unwrap().len(), 1_200);

        // Filtered query against the large file still works and returns matching slice.
        let subset = store
            .query_json(&ResultQueryArgs {
                id: Some("res_1".to_string()),
                query: Some("file_999.rs".to_string()),
                regex: false,
                offset: 0,
                limit: Some(5),
            })
            .unwrap();
        assert_eq!(subset["matched"], 1);
        assert_eq!(subset["returned"], 1);
        assert_eq!(subset["items"][0]["index"], 999);
    }

    #[test]
    fn save_eval_output_midline_cut_offset_does_not_skip_truncated_head_line() {
        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::new(dir.path().to_path_buf());

        // R2-D4 regression: 4 multi-kilobyte lines (~6 KiB each) under 8 KiB budget cut mid-line
        // inside line 1 and inside line 4; `shown` must count only completely shown lines (0),
        // `next_offset` must be 0, and `limit` must cover all 4 lines so nothing is skipped!
        let big_lines: Vec<String> = (1..=4)
            .map(|i| format!("ROW_{i}_START:{}", "x".repeat(6_000)))
            .collect();
        let full = big_lines.join("\n");
        let (preview, meta_opt) = store
            .save_eval_output("py", &full, ANTIGRAVITY_PREVIEW_BYTES)
            .unwrap();
        let meta = meta_opt.expect("must spill");
        assert_eq!(meta.total, 4);
        assert_eq!(meta.shown, 0);
        assert_eq!(meta.next_offset, Some(0));
        assert!(
            preview.contains("offset=0, limit=4"),
            "expected offset=0, limit=4 in footer:\n{preview}"
        );

        let page = store
            .query_json(&ResultQueryArgs {
                id: Some(meta.id),
                query: None,
                regex: false,
                offset: 0,
                limit: Some(4),
            })
            .unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 4);
        assert_eq!(page["items"][0]["line"], 1);
        assert_eq!(page["items"][3]["line"], 4);
    }
}
