//! Workspace-scoped structured result store (`res_N`) for large tool outputs.
//!
//! Persists complete structured payloads (`res_N.json`) and full text (`res_N.txt`) under
//! `<artifacts_dir>/results/` so `ast_grep` and `lsp` calls can return concise previews
//! while Python/JS `eval` cells inspect, filter, or group the complete dataset via
//! `tool.result(...)` and `tool.results()`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::types::{DevkitError, DevkitResult};

/// Default number of items shown inline in a tool preview before truncation.
pub const DEFAULT_PREVIEW_ITEMS: usize = 50;

/// Default maximum byte budget for an inline tool preview.
pub const DEFAULT_PREVIEW_BYTES: usize = 12_288;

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
    /// Optional case-insensitive substring filter applied to each serialized item.
    #[serde(default)]
    pub query: Option<String>,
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
    ) -> DevkitResult<ResultMeta> {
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
    pub fn get(&self, id: Option<&str>) -> DevkitResult<ResultMeta> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        match id.map(str::trim) {
            None | Some("") | Some("latest") => inner.results.last().cloned().ok_or_else(|| {
                DevkitError::NotFound("No stored tool results in this workspace yet.".to_string())
            }),
            Some(target_id) => inner
                .results
                .iter()
                .rev()
                .find(|meta| meta.id == target_id)
                .cloned()
                .ok_or_else(|| {
                    DevkitError::NotFound(format!(
                        "Result '{target_id}' not found in workspace result store."
                    ))
                }),
        }
    }

    /// Query a stored result and return a JSON envelope suitable for the eval bridge (`tool.result`).
    ///
    /// - When no `query`, `offset`, or `limit` is provided, returns metadata plus `path` and
    ///   `text_path`, inlining `items` only when the JSON file is at most 256 KiB.
    /// - When `query`, `offset`, or `limit` is provided, filters `items` case-insensitively
    ///   and slices `[offset..offset + limit]`.
    pub fn query_json(&self, args: &ResultQueryArgs) -> DevkitResult<Value> {
        let meta = self.get(args.id.as_deref())?;

        if args.query.is_none() && args.offset == 0 && args.limit.is_none() {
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
            Some(q) if !q.is_empty() => {
                let needle = q.to_lowercase();
                let mut out = Vec::new();
                for item in all_items {
                    let matches = match &item {
                        Value::String(s) => s.to_lowercase().contains(&needle),
                        other => serde_json::to_string(other)?
                            .to_lowercase()
                            .contains(&needle),
                    };
                    if matches {
                        out.push(item);
                    }
                }
                out
            }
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

    /// Format the trailing handle hint appended to tool output.
    pub fn format_footer(meta: &ResultMeta) -> String {
        if meta.truncated {
            format!(
                "[Full result saved as {} ({} total, showing {}). Inspect all items in eval via `await tool.result(\"{}\")`]",
                meta.id, meta.total, meta.shown, meta.id
            )
        } else {
            format!(
                "[Result handle: {} ({} items) — reusable in eval via `await tool.result(\"{}\")`]",
                meta.id, meta.total, meta.id
            )
        }
    }
}

fn write_atomic(target: &Path, bytes: &[u8]) -> DevkitResult<()> {
    let parent = target.parent().ok_or_else(|| {
        DevkitError::Internal(format!(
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
        return Err(DevkitError::Io(err));
    }
    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(DevkitError::Io(err));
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
    }

    #[test]
    fn save_list_get_latest_and_footer_formatting() {
        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::new(dir.path().to_path_buf());

        // Empty store returns NotFound for latest and explicit IDs.
        assert!(store.list().is_empty());
        assert!(matches!(store.get(None), Err(DevkitError::NotFound(_))));
        assert!(matches!(
            store.get(Some("latest")),
            Err(DevkitError::NotFound(_))
        ));
        assert!(matches!(
            store.get(Some("res_1")),
            Err(DevkitError::NotFound(_))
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
            "[Result handle: res_1 (3 items) — reusable in eval via `await tool.result(\"res_1\")`]"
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
        assert_eq!(
            ResultStore::format_footer(&m2),
            "[Full result saved as res_2 (120 total, showing 50). Inspect all items in eval via `await tool.result(\"res_2\")`]"
        );

        // List is newest-first.
        let listed = store.list();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "res_2");
        assert_eq!(listed[1].id, "res_1");

        // `get(None)` and `get(Some("latest"))` resolve to res_2.
        assert_eq!(store.get(None).unwrap().id, "res_2");
        assert_eq!(store.get(Some("latest")).unwrap().id, "res_2");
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
                offset: usize::MAX,
                limit: Some(10),
            })
            .unwrap();
        assert_eq!(empty_page["matched"], 5);
        assert_eq!(empty_page["returned"], 0);
        assert!(empty_page["items"].as_array().unwrap().is_empty());

        // ResultQueryArgs accepts explicit null offset.
        let parsed: ResultQueryArgs = serde_json::from_str(
            r#"{"id": "res_1", "query": null, "offset": null, "limit": null}"#,
        )
        .unwrap();
        assert_eq!(parsed.offset, 0);
        assert!(parsed.limit.is_none());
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
        let on_disk: Value =
            serde_json::from_slice(&fs::read(&meta.json_path).unwrap()).unwrap();
        assert_eq!(on_disk["items"].as_array().unwrap().len(), 1_200);

        // Filtered query against the large file still works and returns matching slice.
        let subset = store
            .query_json(&ResultQueryArgs {
                id: Some("res_1".to_string()),
                query: Some("file_999.rs".to_string()),
                offset: 0,
                limit: Some(5),
            })
            .unwrap();
        assert_eq!(subset["matched"], 1);
        assert_eq!(subset["returned"], 1);
        assert_eq!(subset["items"][0]["index"], 999);
    }
}
