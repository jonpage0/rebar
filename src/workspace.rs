use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::ast::{self, AstEditArgs, AstGrepArgs};
use crate::edit::{self, EditArgs, EditStore, ReadArgs};
use crate::eval::{self, BridgeFuture, EvalArgs, EvalManager, ToolBridge};
use crate::lsp::{self, LspArgs, LspManager, LspRenameArgs};
use crate::types::{DevkitError, DevkitResult, ToolResult};

/// Shared per-workspace state accessible both to serialized tool calls and to
/// in-cell `eval` bridge invocations (`tool.snapshot_read` / `tool.read`,
/// `tool.ast_grep`, `tool.lsp`).
pub struct WorkspaceState {
    pub id: String,
    pub cwd: PathBuf,
    pub artifacts_dir: PathBuf,
    next_artifact: AtomicU64,
    pub edit_store: EditStore,
    pub eval_manager: EvalManager,
    pub lsp_manager: Arc<LspManager>,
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
/// `ast_grep`, `lsp`) without re-acquiring [`WorkspaceScope`]'s serialization lock.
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
    /// Open a new workspace handle for an absolute directory path.
    pub async fn open(path: &str, lsp_manager: Arc<LspManager>) -> DevkitResult<Self> {
        let raw_path = Path::new(path);
        if !raw_path.is_absolute() {
            return Err(DevkitError::InvalidInput(
                "Use the absolute workspace directory.".to_string(),
            ));
        }

        let cwd = tokio::fs::canonicalize(raw_path).await.map_err(|err| {
            DevkitError::NotFound(format!("Cannot open workspace '{path}': {err}"))
        })?;
        let meta = tokio::fs::metadata(&cwd).await?;
        if !meta.is_dir() {
            return Err(DevkitError::InvalidInput(
                "Workspace is not a directory.".to_string(),
            ));
        }

        let id = Uuid::new_v4().to_string();
        let artifacts_dir = std::env::temp_dir().join(format!("agy-devkit-{id}"));
        tokio::fs::create_dir_all(&artifacts_dir).await?;

        let state = Arc::new(WorkspaceState {
            id,
            cwd,
            artifacts_dir,
            next_artifact: AtomicU64::new(0),
            edit_store: EditStore::new(),
            eval_manager: EvalManager::new(),
            lsp_manager,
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
    ) -> DevkitResult<ToolResult> {
        let (combined, _guard) = combine_tokens(self.state.cancel.clone(), request_cancel);

        let _exec_guard = tokio::select! {
            biased;
            _ = combined.cancelled() => {
                return Err(DevkitError::Cancelled("Tool call cancelled.".to_string()));
            }
            guard = self.exec_lock.lock() => guard,
        };

        if combined.is_cancelled() {
            return Err(DevkitError::Cancelled("Tool call cancelled.".to_string()));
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
                    "agy-devkit: failed to clean up artifacts dir {}: {err}",
                    self.state.artifacts_dir.display()
                );
            }
        }
    }
}

/// Dispatch strictly read-only tools permitted inside `eval` cells (`snapshot_read`,
/// `read` alias, `ast_grep`, `lsp`). Kept separate from [`dispatch_tool`] to prevent
/// recursive `async fn` cycles and enforce the bridge allowlist structurally.
async fn dispatch_bridge_tool(
    state: &Arc<WorkspaceState>,
    name: &str,
    args: Value,
    cancel: CancellationToken,
) -> DevkitResult<ToolResult> {
    match name {
        "snapshot_read" | "read" => {
            let parsed: ReadArgs = serde_json::from_value(args).map_err(|e| {
                DevkitError::InvalidInput(format!("Invalid snapshot_read arguments: {e}"))
            })?;
            edit::run_read(&state.cwd, &state.edit_store, parsed, cancel).await
        }
        "ast_grep" => {
            let parsed: AstGrepArgs = serde_json::from_value(args).map_err(|e| {
                DevkitError::InvalidInput(format!("Invalid ast_grep arguments: {e}"))
            })?;
            ast::run_ast_grep(&state.cwd, parsed, cancel).await
        }
        "lsp" => {
            // Check read-only action BEFORE strict schema parsing so mutating attempts
            // with extra fields like `new_name` or `apply` always report read-only.
            if let Some(action) = args.get("action").and_then(Value::as_str) {
                if !lsp::is_readonly_action(action) {
                    return Err(DevkitError::InvalidInput(format!(
                        "The lsp tool is read-only; action '{action}' is not allowed. Use lsp_rename for symbol renames."
                    )));
                }
            }
            let parsed: LspArgs = serde_json::from_value(args)
                .map_err(|e| DevkitError::InvalidInput(format!("Invalid lsp arguments: {e}")))?;
            lsp::run_lsp(&state.lsp_manager, &state.cwd, parsed, cancel).await
        }
        _ => Err(DevkitError::InvalidInput(format!(
            "Tool '{name}' is not available inside eval cells (allowed: snapshot_read, read, ast_grep, lsp)."
        ))),
    }
}

/// Dispatch any workspace tool call without acquiring `exec_lock`.
async fn dispatch_tool(
    state: &Arc<WorkspaceState>,
    name: &str,
    args: Value,
    cancel: CancellationToken,
) -> DevkitResult<ToolResult> {
    match name {
        "snapshot_read" | "ast_grep" | "lsp" => {
            dispatch_bridge_tool(state, name, args, cancel).await
        }
        "block_edit" => {
            let parsed: EditArgs = serde_json::from_value(args).map_err(|e| {
                DevkitError::InvalidInput(format!("Invalid block_edit arguments: {e}"))
            })?;
            edit::run_edit(&state.cwd, &state.edit_store, parsed, cancel).await
        }
        "ast_edit" => {
            let parsed: AstEditArgs = serde_json::from_value(args).map_err(|e| {
                DevkitError::InvalidInput(format!("Invalid ast_edit arguments: {e}"))
            })?;
            ast::run_ast_edit(&state.cwd, parsed, cancel).await
        }
        "lsp_rename" => {
            let parsed: LspRenameArgs = serde_json::from_value(args).map_err(|e| {
                DevkitError::InvalidInput(format!("Invalid lsp_rename arguments: {e}"))
            })?;
            lsp::run_lsp_rename(&state.lsp_manager, &state.cwd, parsed, cancel).await
        }
        "eval" => {
            let parsed: EvalArgs = serde_json::from_value(args)
                .map_err(|e| DevkitError::InvalidInput(format!("Invalid eval arguments: {e}")))?;
            let bridge = WorkspaceToolBridge {
                state: Arc::clone(state),
            };
            eval::run_eval(
                &state.eval_manager,
                &state.cwd,
                &state.artifacts_dir,
                parsed,
                &bridge,
                cancel,
            )
            .await
        }
        _ => Err(DevkitError::InvalidInput(format!("Unknown tool: {name}"))),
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
}
