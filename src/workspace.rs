use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::ast::{self, AstEditArgs, AstGrepArgs};
use crate::edit::{self, EditArgs, EditStore, ReadArgs};
use crate::eval::{self, BridgeFuture, EvalArgs, EvalLanguage, EvalManager, ToolBridge};
use crate::journal::{self, EditJournal, FileMutation, UndoArgs};
use crate::lsp::{self, LspArgs, LspManager, LspRenameArgs};
use crate::results::{ResultQueryArgs, ResultStore, DEFAULT_PREVIEW_BYTES};
use crate::types::{ContentItem, RebarError, RebarResult, ToolResult};

/// Configuration options when opening a [`WorkspaceScope`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceOptions {
    /// Maximum inline preview byte budget for large tool outputs (`ast_grep`, `ast_edit`, `lsp`, `eval`).
    pub preview_bytes: usize,
    /// When `true`, persist the workspace [`EditJournal`] to disk under [`journal::default_journal_dir`].
    pub persist_journal: bool,
}

impl Default for WorkspaceOptions {
    fn default() -> Self {
        Self {
            preview_bytes: DEFAULT_PREVIEW_BYTES,
            persist_journal: false,
        }
    }
}

/// Shared per-workspace state accessible both to serialized tool calls and to
/// in-cell `eval` bridge invocations (`tool.snapshot_read` / `tool.read`,
/// `tool.ast_grep`, `tool.lsp`, `tool.result`, `tool.results`).
pub struct WorkspaceState {
    pub id: String,
    pub cwd: PathBuf,
    pub artifacts_dir: PathBuf,
    pub preview_bytes: usize,
    next_artifact: AtomicU64,
    pub edit_store: EditStore,
    pub eval_manager: EvalManager,
    pub lsp_manager: Arc<LspManager>,
    pub journal: EditJournal,
    pub results: Arc<ResultStore>,
    pub cancel: CancellationToken,
}

impl WorkspaceState {
    /// Allocate a unique output log artifact path under this workspace's temporary directory.
    pub fn allocate_output_artifact(&self) -> (String, PathBuf) {
        let idx = self.next_artifact.fetch_add(1, Ordering::Relaxed) + 1;
        let id = idx.to_string();
        let path = self.artifacts_dir.join(format!("{id}.log"));
        (id, path)
    }
}

/// Eval-cell bridge exposing only read-only workspace tools (`snapshot_read` / `read`,
/// `ast_grep`, `lsp`, `result`, `results`) without re-acquiring [`WorkspaceScope`]'s
/// serialization lock.
struct WorkspaceToolBridge {
    state: Arc<WorkspaceState>,
}

impl ToolBridge for WorkspaceToolBridge {
    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        cancel: CancellationToken,
    ) -> BridgeFuture<'a> {
        let state = Arc::clone(&self.state);
        Box::pin(async move { dispatch_bridge_tool(&state, name, args, cancel).await })
    }
}

/// Isolated workspace handle bound to one canonical project directory.
///
/// Tool calls against the same handle are serialized via an async mutex, while
/// distinct handles (even on the same checkout) keep independent snapshots,
/// eval kernels, and temporary artifact directories.
pub struct WorkspaceScope {
    state: Arc<WorkspaceState>,
    exec_lock: Mutex<()>,
}

impl WorkspaceScope {
    /// Open a new workspace handle for an absolute directory path using default options
    /// (in-memory journal and [`DEFAULT_PREVIEW_BYTES`]).
    pub async fn open(path: &str, lsp_manager: Arc<LspManager>) -> RebarResult<Self> {
        Self::open_with_options(path, lsp_manager, WorkspaceOptions::default()).await
    }

    /// Open a new workspace handle with explicit preview byte budget and journal persistence options.
    pub async fn open_with_options(
        path: &str,
        lsp_manager: Arc<LspManager>,
        options: WorkspaceOptions,
    ) -> RebarResult<Self> {
        let raw_path = Path::new(path);
        if !raw_path.is_absolute() {
            return Err(RebarError::InvalidInput(
                "Use the absolute workspace directory.".to_string(),
            ));
        }

        let cwd = tokio::fs::canonicalize(raw_path).await.map_err(|err| {
            RebarError::NotFound(format!("Cannot open workspace '{path}': {err}"))
        })?;
        let meta = tokio::fs::metadata(&cwd).await?;
        if !meta.is_dir() {
            return Err(RebarError::InvalidInput(
                "Workspace is not a directory.".to_string(),
            ));
        }

        let id = Uuid::new_v4().to_string();
        let artifacts_dir = std::env::temp_dir().join(format!("rebar-{id}"));
        tokio::fs::create_dir_all(&artifacts_dir).await?;

        let journal = if options.persist_journal {
            match journal::default_journal_dir(&cwd) {
                Some(journal_dir) => match EditJournal::with_persistence(journal_dir.clone()) {
                    Ok(persistent) => persistent,
                    Err(err) => {
                        eprintln!(
                            "rebar: failed to open persisted journal at {}: {err}; falling back to in-memory journal",
                            journal_dir.display()
                        );
                        EditJournal::new()
                    }
                },
                None => EditJournal::new(),
            }
        } else {
            EditJournal::new()
        };

        let results = Arc::new(ResultStore::new(artifacts_dir.clone()));
        let state = Arc::new(WorkspaceState {
            id,
            cwd,
            artifacts_dir,
            preview_bytes: options.preview_bytes,
            next_artifact: AtomicU64::new(0),
            edit_store: EditStore::new(),
            eval_manager: EvalManager::new(),
            lsp_manager,
            journal,
            results,
            cancel: CancellationToken::new(),
        });

        Ok(Self {
            state,
            exec_lock: Mutex::new(()),
        })
    }

    pub fn id(&self) -> &str {
        &self.state.id
    }

    pub fn cwd(&self) -> &Path {
        &self.state.cwd
    }

    pub fn artifacts_dir(&self) -> &Path {
        &self.state.artifacts_dir
    }

    /// Execute one workspace-scoped tool serially on this handle.
    pub async fn call(
        &self,
        name: &str,
        args: Value,
        request_cancel: CancellationToken,
    ) -> RebarResult<ToolResult> {
        let (combined, _guard) = combine_tokens(self.state.cancel.clone(), request_cancel);

        let _exec_guard = tokio::select! {
            biased;
            _ = combined.cancelled() => {
                return Err(RebarError::Cancelled("Tool call cancelled.".to_string()));
            }
            guard = self.exec_lock.lock() => guard,
        };

        if combined.is_cancelled() {
            return Err(RebarError::Cancelled("Tool call cancelled.".to_string()));
        }

        dispatch_tool(&self.state, name, args, combined).await
    }

    /// Cancel in-flight work, wait for the execution queue to drain, dispose eval kernels,
    /// and remove the temporary artifacts directory.
    pub async fn close(&self) {
        self.state.cancel.cancel();
        let _exec_guard = self.exec_lock.lock().await;
        self.state.eval_manager.dispose().await;
        if let Err(err) = tokio::fs::remove_dir_all(&self.state.artifacts_dir).await {
            if err.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "rebar: failed to clean up artifacts dir {}: {err}",
                    self.state.artifacts_dir.display()
                );
            }
        }
    }
}

/// Append a trailing footer line to the last text content block of `result`,
/// or push a new text content block when none exists.
fn append_footer(result: &mut ToolResult, footer: String) {
    if footer.is_empty() {
        return;
    }
    if let Some(last_text) = result
        .content
        .iter_mut()
        .rev()
        .find(|item| item.kind == "text")
    {
        match &mut last_text.text {
            Some(text) if !text.is_empty() => {
                text.push('\n');
                text.push_str(&footer);
            }
            Some(text) => {
                *text = footer;
            }
            None => {
                last_text.text = Some(footer);
            }
        }
    } else {
        result.content.push(ContentItem::text(footer));
    }
}

fn compact_summary_fragment(raw: &str, max_chars: usize) -> String {
    let single_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// Dispatch strictly read-only tools permitted inside `eval` cells (`snapshot_read`,
/// `read` alias, `ast_grep`, `lsp`, `result`, `results`). Kept separate from
/// [`dispatch_tool`] to prevent recursive `async fn` cycles and enforce the bridge
/// allowlist structurally.
async fn dispatch_bridge_tool(
    state: &Arc<WorkspaceState>,
    name: &str,
    args: Value,
    cancel: CancellationToken,
) -> RebarResult<ToolResult> {
    match name {
        "snapshot_read" | "read" => {
            let parsed: ReadArgs = serde_json::from_value(args).map_err(|e| {
                RebarError::InvalidInput(format!("Invalid snapshot_read arguments: {e}"))
            })?;
            edit::run_read_for_caller(
                &state.cwd,
                &state.edit_store,
                parsed,
                edit::ReadCaller::EvalBridge,
                cancel,
            )
            .await
        }
        "ast_grep" => {
            let parsed: AstGrepArgs = serde_json::from_value(args).map_err(|e| {
                RebarError::InvalidInput(format!("Invalid ast_grep arguments: {e}"))
            })?;
            let captures = parsed.captures;
            let mut outcome = ast::run_ast_grep_detailed_with_budget(
                &state.cwd,
                parsed,
                state.preview_bytes,
                cancel,
            )
            .await?;
            if outcome.total > 0 {
                let meta = state.results.save(
                    "ast_grep",
                    outcome.summary,
                    outcome.total,
                    outcome.shown,
                    outcome.truncated,
                    &outcome.full_text,
                    outcome.items,
                )?;
                let mut hint = ResultStore::format_footer(&meta);
                if captures {
                    hint.push_str(&format!(
                        "\nJS eval: const rows = (await tool.result('{}')).items\nUse row.captures.NAME for an array of {{kind,text,start_byte,end_byte}}.",
                        meta.id
                    ));
                }
                append_footer(&mut outcome.tool_result, hint);
            }
            Ok(outcome.tool_result)
        }
        "lsp" => {
            // Check read-only action BEFORE strict schema parsing so mutating attempts
            // with extra fields like `new_name` or `apply` always report read-only.
            if let Some(action) = args.get("action").and_then(Value::as_str) {
                if !lsp::is_readonly_action(action) {
                    return Err(RebarError::InvalidInput(format!(
                        "The lsp tool is read-only; action '{action}' is not allowed. Use lsp_rename for symbol renames."
                    )));
                }
            }
            if args["action"] == "locate" {
                return lsp::locate(&state.lsp_manager, &state.cwd, args, cancel).await;
            }
            if args["action"] == "diagnostics" && args.get("files").is_some() {
                return lsp::batch(&state.lsp_manager, &state.cwd, args, cancel).await;
            }
            let parsed: LspArgs = serde_json::from_value(args)
                .map_err(|e| RebarError::InvalidInput(format!("Invalid lsp arguments: {e}")))?;
            let mut detailed = lsp::run_lsp_detailed_with_budget(
                &state.lsp_manager,
                &state.cwd,
                parsed,
                state.preview_bytes,
                cancel,
            )
            .await?;
            if let Some((summary, total, shown, truncated, full_text, items)) = detailed
                .stored
                .filter(|(_, total, _, _, _, _)| *total > 0)
            {
                let meta = state.results.save_with_next_offset(
                    "lsp",
                    summary,
                    total,
                    shown,
                    truncated,
                    detailed.next_offset,
                    &full_text,
                    items,
                )?;
                append_footer(&mut detailed.tool_result, ResultStore::format_footer(&meta));
            }
            Ok(detailed.tool_result)
        }
        "result" => {
            let parsed: ResultQueryArgs = if args.is_null() {
                ResultQueryArgs::default()
            } else {
                serde_json::from_value(args).map_err(|e| {
                    RebarError::InvalidInput(format!("Invalid result arguments: {e}"))
                })?
            };
            let val = state.results.query_json(&parsed)?;
            Ok(ToolResult::text(serde_json::to_string(&val)?))
        }
        "results" => {
            match args {
                Value::Null => {}
                Value::Object(ref map) if map.is_empty() => {}
                Value::Object(_) => {
                    return Err(RebarError::InvalidInput(
                        "results takes no arguments.".to_string(),
                    ));
                }
                _ => {
                    return Err(RebarError::InvalidInput(
                        "Invalid results arguments: expected empty object.".to_string(),
                    ));
                }
            }
            let list = state.results.list();
            Ok(ToolResult::text(serde_json::to_string(&list)?))
        }
        _ => Err(RebarError::InvalidInput(format!(
            "Tool '{name}' is not available inside eval cells (allowed: snapshot_read, read, ast_grep, lsp, result, results)."
        ))),
    }
}

/// Dispatch any workspace tool call without acquiring `exec_lock`.
async fn dispatch_tool(
    state: &Arc<WorkspaceState>,
    name: &str,
    args: Value,
    cancel: CancellationToken,
) -> RebarResult<ToolResult> {
    match name {
        "snapshot_read" => {
            let parsed: ReadArgs = serde_json::from_value(args).map_err(|e| {
                RebarError::InvalidInput(format!("Invalid snapshot_read arguments: {e}"))
            })?;
            edit::run_read_for_caller(
                &state.cwd,
                &state.edit_store,
                parsed,
                edit::ReadCaller::Model,
                cancel,
            )
            .await
        }
        "ast_grep" | "lsp" => dispatch_bridge_tool(state, name, args, cancel).await,
        "result_read" => {
            let mut params: ResultQueryArgs = serde_json::from_value(args)?;
            if params.id.as_deref().is_none_or(str::is_empty)
                || !(1..=100).contains(&params.limit.unwrap_or(20))
            {
                return Err(RebarError::InvalidInput(
                    "Pass a saved result id and a limit from 1 to 100.".into(),
                ));
            }
            params.limit = Some(params.limit.unwrap_or(20));
            let mut page = state.results.query_json(&params)?;
            let obj = page.as_object_mut().expect("result pages are objects");
            for k in ["path", "text_path", "shown", "truncated"] {
                obj.remove(k);
            }
            let mut remaining = state.preview_bytes.saturating_sub(512);
            let items = obj
                .get_mut("items")
                .and_then(Value::as_array_mut)
                .expect("paged results always contain items");
            let mut returned = 0;
            for item in items.iter() {
                let len = serde_json::to_vec(item)?.len() + 1;
                if returned > 0 && len > remaining {
                    break;
                }
                remaining = remaining.saturating_sub(len);
                returned += 1;
            }
            items.truncate(returned);
            let next = params.offset.saturating_add(returned);
            page["returned"] = serde_json::json!(returned);
            if next < page["matched"].as_u64().unwrap_or(0) as usize {
                page["next_offset"] = serde_json::json!(next);
            }
            Ok(ToolResult::with_structured(
                vec![ContentItem::text(page.to_string())],
                page,
            ))
        }
        "block_edit" => {
            let parsed: EditArgs = serde_json::from_value(args).map_err(|e| {
                RebarError::InvalidInput(format!("Invalid block_edit arguments: {e}"))
            })?;
            let want_diag = parsed.diagnostics;
            let mut outcome =
                edit::run_edit_detailed(&state.cwd, &state.edit_store, parsed, cancel.clone())
                    .await?;
            let file_count = outcome.mutations.len();
            outcome.tool_result.structured_content =
                Some(serde_json::json!({"changed":file_count}));
            let tx_summary = if file_count == 1 {
                "edit 1 file".to_string()
            } else {
                format!("edit {file_count} files")
            };
            if let Some(tx_id) = state
                .journal
                .record("block_edit", tx_summary, outcome.mutations)
            {
                append_footer(
                    &mut outcome.tool_result,
                    format!("Transaction: {tx_id} (reversible via `undo`)"),
                );
            }
            if want_diag && !outcome.touched_files.is_empty() {
                if let Some(diag) = lsp::collect_post_edit_diagnostics(
                    &state.lsp_manager,
                    &state.cwd,
                    &outcome.touched_files,
                    cancel,
                )
                .await
                {
                    append_footer(&mut outcome.tool_result, diag);
                }
            }
            Ok(outcome.tool_result)
        }
        "ast_edit" => {
            let mut args = args;
            let review = crate::review::Review::begin(
                &state.id,
                name,
                &mut args,
                Arc::clone(&state.results),
            )?;
            let parsed: AstEditArgs = serde_json::from_value(args).map_err(|e| {
                RebarError::InvalidInput(format!("Invalid ast_edit arguments: {e}"))
            })?;
            let apply = parsed.apply;
            let want_diag = parsed.apply && parsed.diagnostics;
            let tx_summary = format!(
                "rewrite `{}` -> `{}`",
                compact_summary_fragment(&parsed.pat, 40),
                compact_summary_fragment(&parsed.out, 40),
            );
            let mut outcome = ast::run_ast_edit_reviewed(
                &state.cwd,
                parsed,
                state.preview_bytes,
                cancel.clone(),
                Some(review),
            )
            .await?;
            if !apply {
                if let Some((summary, total, shown, truncated, full_text, items)) =
                    outcome.stored.filter(|(_, total, _, _, _, _)| *total > 0)
                {
                    let meta = state.results.save(
                        "ast_edit", summary, total, shown, truncated, &full_text, items,
                    )?;
                    append_footer(&mut outcome.tool_result, ResultStore::format_footer(&meta));
                }
            } else {
                outcome.tool_result.structured_content =
                    Some(serde_json::json!({"changed":outcome.mutations.len()}));
                if let Some(tx_id) = state
                    .journal
                    .record("ast_edit", tx_summary, outcome.mutations)
                {
                    append_footer(
                        &mut outcome.tool_result,
                        format!("Transaction: {tx_id} (reversible via `undo`)"),
                    );
                }
                if want_diag && !outcome.touched_files.is_empty() {
                    if let Some(diag) = lsp::collect_post_edit_diagnostics(
                        &state.lsp_manager,
                        &state.cwd,
                        &outcome.touched_files,
                        cancel,
                    )
                    .await
                    {
                        append_footer(&mut outcome.tool_result, diag);
                    }
                }
            }
            Ok(outcome.tool_result)
        }
        "lsp_rename" => {
            let mut args = args;
            let review = crate::review::Review::begin(
                &state.id,
                name,
                &mut args,
                Arc::clone(&state.results),
            )?;
            let parsed: LspRenameArgs = serde_json::from_value(args).map_err(|e| {
                RebarError::InvalidInput(format!("Invalid lsp_rename arguments: {e}"))
            })?;
            let apply = parsed.apply;
            let tx_summary = format!("rename `{}` -> `{}`", parsed.symbol, parsed.new_name);
            let mut outcome = lsp::run_lsp_rename_reviewed(
                &state.lsp_manager,
                &state.cwd,
                parsed,
                cancel,
                Some(review),
            )
            .await?;
            if apply && !outcome.mutations.is_empty() {
                outcome.tool_result.structured_content =
                    Some(serde_json::json!({"changed":outcome.mutations.len()}));
                let mutations: Vec<FileMutation> = outcome
                    .mutations
                    .into_iter()
                    .map(|m| FileMutation {
                        original_path: m.original_path,
                        new_path: m.new_path,
                        before_bytes: m.before_bytes,
                        before_mode: m.before_mode,
                        after_hash: m.after_hash,
                        deleted: m.deleted,
                    })
                    .collect();
                if let Some(tx_id) = state.journal.record("lsp_rename", tx_summary, mutations) {
                    append_footer(
                        &mut outcome.tool_result,
                        format!("Transaction: {tx_id}. To keep later changes on other lines use undo(tx_id=\"{tx_id}\", preserve_edits=true)."),
                    );
                }
            }
            Ok(outcome.tool_result)
        }
        "undo" => {
            if cancel.is_cancelled() {
                return Err(RebarError::Cancelled("undo cancelled.".to_string()));
            }
            let parsed: UndoArgs = if args.is_null() {
                UndoArgs::default()
            } else {
                serde_json::from_value(args)
                    .map_err(|e| RebarError::InvalidInput(format!("Invalid undo arguments: {e}")))?
            };
            let outcome = state.journal.undo(&state.cwd, &parsed)?;
            if !outcome.dry_run {
                let mut all_paths =
                    Vec::with_capacity(outcome.restored_paths.len() + outcome.deleted_paths.len());
                all_paths.extend(outcome.restored_paths.iter().cloned());
                all_paths.extend(outcome.deleted_paths.iter().cloned());
                state.edit_store.invalidate_paths(&all_paths);
                lsp::sync_reverted_paths(
                    &state.lsp_manager,
                    &state.cwd,
                    &outcome.restored_paths,
                    &outcome.deleted_paths,
                )
                .await;
            }
            Ok(ToolResult::text(outcome.text))
        }
        "eval" => {
            let parsed: EvalArgs = serde_json::from_value(args)
                .map_err(|e| RebarError::InvalidInput(format!("Invalid eval arguments: {e}")))?;
            let lang_label = match parsed.language {
                EvalLanguage::Py => "py",
                EvalLanguage::Js => "js",
            };
            let bridge = WorkspaceToolBridge {
                state: Arc::clone(state),
            };
            let mut res = eval::run_eval(
                &state.eval_manager,
                &state.cwd,
                &state.artifacts_dir,
                parsed,
                &bridge,
                cancel,
            )
            .await?;
            let full_text = res.plain_text();
            if full_text.len() > state.preview_bytes {
                if let Ok((preview, Some(_meta))) =
                    state
                        .results
                        .save_eval_output(lang_label, &full_text, state.preview_bytes)
                {
                    res.content = vec![ContentItem::text(preview)];
                }
            }
            Ok(res)
        }
        _ => Err(RebarError::InvalidInput(format!("Unknown tool: {name}"))),
    }
}

struct CancelLinkGuard {
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for CancelLinkGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Create a cancellation token that fires as soon as either `a` or `b` is cancelled.
fn combine_tokens(
    a: CancellationToken,
    b: CancellationToken,
) -> (CancellationToken, CancelLinkGuard) {
    let combined = CancellationToken::new();
    if a.is_cancelled() || b.is_cancelled() {
        combined.cancel();
        return (combined, CancelLinkGuard { handle: None });
    }
    let out = combined.clone();
    let handle = tokio::spawn(async move {
        tokio::select! {
            _ = a.cancelled() => out.cancel(),
            _ = b.cancelled() => out.cancel(),
            _ = out.cancelled() => {}
        }
    });
    (
        combined,
        CancelLinkGuard {
            handle: Some(handle),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn open_and_close_workspace_cleans_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let lsp = Arc::new(LspManager::new());
        let scope = WorkspaceScope::open(dir.path().to_str().unwrap(), lsp)
            .await
            .unwrap();
        assert!(scope.artifacts_dir().exists());
        let canonical = tokio::fs::canonicalize(dir.path()).await.unwrap();
        assert_eq!(scope.cwd(), canonical.as_path());

        scope.close().await;
        assert!(!scope.artifacts_dir().exists());
    }

    #[tokio::test]
    async fn open_rejects_relative_and_file_paths() {
        let lsp = Arc::new(LspManager::new());
        let rel_err = WorkspaceScope::open("relative/path", Arc::clone(&lsp))
            .await
            .err()
            .expect("relative path must fail");
        assert!(rel_err.to_string().contains("absolute workspace directory"));

        let file = tempfile::NamedTempFile::new().unwrap();
        let file_err = WorkspaceScope::open(file.path().to_str().unwrap(), lsp)
            .await
            .err()
            .expect("file path must fail");
        assert!(file_err.to_string().contains("not a directory"));
    }

    #[tokio::test]
    async fn lsp_rejects_mutating_actions_as_readonly() {
        let dir = tempfile::tempdir().unwrap();
        let lsp = Arc::new(LspManager::new());
        let scope = WorkspaceScope::open(dir.path().to_str().unwrap(), lsp)
            .await
            .unwrap();

        let err = scope
            .call(
                "lsp",
                json!({
                    "action": "rename",
                    "file": "math.ts",
                    "line": 1,
                    "symbol": "sum",
                    "new_name": "add",
                    "apply": true
                }),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("read-only"));

        scope.close().await;
    }

    #[tokio::test]
    async fn snapshot_read_and_block_edit_routing_and_eval_bridge_alias() {
        let dir = tempfile::tempdir().unwrap();
        let lsp = Arc::new(LspManager::new());
        let scope = WorkspaceScope::open(dir.path().to_str().unwrap(), lsp)
            .await
            .unwrap();

        // Direct MCP dispatch routes `snapshot_read` and `block_edit`, rejecting legacy names.
        let legacy_read = scope
            .call("read", json!({"path": "a.txt"}), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(legacy_read.to_string().contains("Unknown tool: read"));

        let legacy_edit = scope
            .call("edit", json!({"input": "x"}), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(legacy_edit.to_string().contains("Unknown tool: edit"));

        let bad_snapshot_read = scope
            .call("snapshot_read", json!({}), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            bad_snapshot_read
                .to_string()
                .contains("Invalid snapshot_read arguments"),
            "snapshot_read must route to edit::run_read, got: {bad_snapshot_read}"
        );

        let bad_block_edit = scope
            .call("block_edit", json!({}), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            bad_block_edit
                .to_string()
                .contains("Invalid block_edit arguments"),
            "block_edit must route to edit::run_edit, got: {bad_block_edit}"
        );

        // Eval bridge routes both `snapshot_read` and `read` alias to edit::run_read,
        // while rejecting mutating tools like `block_edit`.
        let bridge = WorkspaceToolBridge {
            state: Arc::clone(&scope.state),
        };
        for alias in ["snapshot_read", "read"] {
            let err = bridge
                .call_tool(alias, json!({}), CancellationToken::new())
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("Invalid snapshot_read arguments"),
                "eval bridge must accept {alias}, got: {err}"
            );
        }
        let blocked = bridge
            .call_tool(
                "block_edit",
                json!({"input": "[a.txt#0000]"}),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(blocked
            .to_string()
            .contains("not available inside eval cells"));

        scope.close().await;
    }

    #[tokio::test]
    async fn append_footer_result_bridge_and_undo_wiring() {
        // append_footer covers existing text, empty content, and empty footer.
        let mut res = ToolResult::text("hello");
        append_footer(&mut res, "footer line".to_string());
        assert_eq!(res.plain_text(), "hello\nfooter line");
        append_footer(&mut res, String::new());
        assert_eq!(res.plain_text(), "hello\nfooter line");

        let mut empty = ToolResult {
            content: Vec::new(),
            is_error: false,
            structured_content: None,
        };
        append_footer(&mut empty, "first".to_string());
        assert_eq!(empty.plain_text(), "first");

        let dir = tempfile::tempdir().unwrap();
        let lsp = Arc::new(LspManager::new());
        let scope = WorkspaceScope::open(dir.path().to_str().unwrap(), lsp)
            .await
            .unwrap();

        // Result store bridge: accessible via `eval` bridge, NOT as direct MCP tools.
        scope
            .state
            .results
            .save(
                "ast_grep",
                "2 matches",
                2,
                2,
                false,
                "a.ts:1\nb.ts:2",
                json!([
                    {"path": "a.ts", "line": 1},
                    {"path": "b.ts", "line": 2}
                ]),
            )
            .unwrap();

        let bridge = WorkspaceToolBridge {
            state: Arc::clone(&scope.state),
        };
        let list_res = bridge
            .call_tool("results", json!({}), CancellationToken::new())
            .await
            .unwrap();
        let listed: Value = serde_json::from_str(&list_res.plain_text()).unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["id"], "res_1");

        let queried = bridge
            .call_tool("result", json!({"id": "res_1"}), CancellationToken::new())
            .await
            .unwrap();
        let queried_json: Value = serde_json::from_str(&queried.plain_text()).unwrap();
        assert_eq!(queried_json["id"], "res_1");
        assert_eq!(queried_json["items"].as_array().unwrap().len(), 2);

        let latest = bridge
            .call_tool("result", Value::Null, CancellationToken::new())
            .await
            .unwrap();
        let latest_json: Value = serde_json::from_str(&latest.plain_text()).unwrap();
        assert_eq!(latest_json["id"], "res_1");

        assert!(scope
            .call("result", json!({}), CancellationToken::new())
            .await
            .unwrap_err()
            .to_string()
            .contains("Unknown tool: result"));
        assert!(scope
            .call("results", json!({}), CancellationToken::new())
            .await
            .unwrap_err()
            .to_string()
            .contains("Unknown tool: results"));
        assert!(bridge
            .call_tool("undo", json!({"list": true}), CancellationToken::new())
            .await
            .unwrap_err()
            .to_string()
            .contains("not available inside eval cells"));

        // Undo routing: list, dry_run, and actual reversal.
        let empty_undo_list = scope
            .call("undo", json!({"list": true}), CancellationToken::new())
            .await
            .unwrap();
        assert!(empty_undo_list
            .plain_text()
            .contains("No recorded edit transactions"));

        let target = scope.cwd().join("sample.txt");
        let before = b"before\n";
        let after = b"after\n";
        tokio::fs::write(&target, after).await.unwrap();

        let tx_id = scope
            .state
            .journal
            .record(
                "block_edit",
                "edit 1 file",
                vec![FileMutation {
                    original_path: target.clone(),
                    new_path: None,
                    before_bytes: Some(before.to_vec()),
                    before_mode: None,
                    after_hash: Some(crate::journal::sha256_hex(after)),
                    deleted: false,
                }],
            )
            .unwrap();
        assert_eq!(tx_id, "tx_1");

        let dry = scope
            .call("undo", json!({"dry_run": true}), CancellationToken::new())
            .await
            .unwrap();
        assert!(dry.plain_text().contains("Dry run"));
        assert_eq!(tokio::fs::read(&target).await.unwrap(), after);

        let applied = scope
            .call("undo", Value::Null, CancellationToken::new())
            .await
            .unwrap();
        assert!(applied.plain_text().contains("Undid tx_1"));
        assert_eq!(tokio::fs::read(&target).await.unwrap(), before);

        scope.close().await;
    }
}
