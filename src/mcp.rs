//! Standalone native JSON-RPC 2.0 MCP stdio server.
//!
//! Supports MCP protocol versions `2024-11-05`, `2025-03-26`, and `2025-06-18`,
//! exposing the 9 core coding tools (`open_workspace`, `eval`, `lsp`, `ast_grep`,
//! `snapshot_read`, `block_edit`, `ast_edit`, `lsp_rename`, `close_workspace`),
//! `structuredContent`, `notifications/cancelled`, and graceful shutdown.
//!
//! Stdout is strictly reserved for newline-delimited JSON-RPC 2.0 frames; all
//! diagnostics are emitted to stderr.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Notify, RwLock};
use tokio_util::sync::CancellationToken;

use crate::lsp::{LspManager, LSP_READONLY_ACTIONS};
use crate::types::{ContentItem, DevkitError, DevkitResult, McpTool, ToolResult};
use crate::workspace::WorkspaceScope;

pub const SERVER_NAME: &str = "agy-devkit";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const SERVER_INSTRUCTIONS: &str = "Use native read_file/edit_file for routine reads and small edits. Use agy-devkit for LSP navigation/renames, AST search/rewrites, persistent Python/JS eval, and large/block/multi-file edits via snapshot_read + block_edit. Pass root to snapshot_read for a one-step open+read, or call open_workspace first. Reuse your workspace handle across turns.";

const HANDLE_DESCRIPTION: &str =
    "Handle returned by the first snapshot_read or open_workspace in this conversation.";
const EOF_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

fn handle_schema() -> Value {
    json!({
        "type": "string",
        "description": HANDLE_DESCRIPTION
    })
}

/// Build the catalog of the 9 core devkit MCP tools.
pub fn builtin_catalog() -> Vec<McpTool> {
    let readonly_actions: Vec<Value> = LSP_READONLY_ACTIONS
        .iter()
        .map(|s| Value::String((*s).to_string()))
        .collect();

    vec![
        McpTool::new(
            "open_workspace",
            "Open a workspace for code tools when you do not need a file read yet. If reading first, use snapshot_read with root instead. Reuse the returned workspace field across turns.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "eval",
            "Execute one persistent Python or Bun/JS cell. Variables survive calls on this handle. Reset affects only the chosen language. Print results with print or console.log. From either language, await tool.lsp, tool.ast_grep, or tool.snapshot_read (alias tool.read) with the native tool arguments (no workspace handle inside a cell).",
            json!({
                "type": "object",
                "properties": {
                    "workspace": handle_schema(),
                    "language": {
                        "type": "string",
                        "enum": ["py", "js"],
                        "description": "Target persistent kernel language: \"py\" or \"js\"."
                    },
                    "code": {
                        "type": "string",
                        "description": "Code cell to execute in the persistent kernel."
                    },
                    "reset": {
                        "type": "boolean",
                        "description": "When true, restart only the chosen language kernel before running code."
                    },
                    "timeout": {
                        "type": "number",
                        "description": "Optional execution timeout in seconds."
                    }
                },
                "required": ["workspace", "language", "code"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "lsp",
            "Navigate project language servers: definitions, references, hover, symbols, and diagnostics. For action: \"symbols\", pass file: \"<path>\" to list file symbols, or file: \"*\" and a nonempty query to search the workspace. For position lookups use file, 1-based line, and symbol text.",
            json!({
                "type": "object",
                "properties": {
                    "workspace": handle_schema(),
                    "action": {
                        "type": "string",
                        "enum": readonly_actions
                    },
                    "file": {
                        "type": "string",
                        "description": "Target file path relative to workspace or absolute, or \"*\" with query for workspace symbols."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based line number for position lookups."
                    },
                    "column": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based column number."
                    },
                    "symbol": {
                        "type": "string",
                        "description": "Symbol text on the target line to locate its column."
                    },
                    "occurrence": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based occurrence index of symbol on the line."
                    },
                    "query": {
                        "type": "string",
                        "description": "Search query for workspace symbol lookup (with file: \"*\")."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of results to return."
                    }
                },
                "required": ["workspace", "action"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "ast_grep",
            "Search code by syntax, not text. E.g. lang: typescript, pat: console.log($X). Returns matching locations.",
            json!({
                "type": "object",
                "properties": {
                    "workspace": handle_schema(),
                    "pat": {
                        "type": "string",
                        "minLength": 1,
                        "description": "AST pattern to match."
                    },
                    "lang": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Language name or alias (e.g. typescript, python, rust)."
                    },
                    "path": {
                        "type": "string",
                        "description": "Target file or directory relative to workspace or absolute."
                    },
                    "glob": {
                        "type": "string",
                        "description": "Optional file glob filter under a directory target."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of matches to return."
                    },
                    "context": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional number of context lines around each match."
                    }
                },
                "required": ["workspace", "pat"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "snapshot_read",
            "Read file lines with a verified content snapshot tag (`[path#TAG]`) and flexible range/tail selectors (`path:1-50`, `path:1-20,80-100`, `path:-30`, `path:1-50:raw`). Pass `root` (absolute project directory) on an initial call to open a workspace and read together. Required before `block_edit`.",
            json!({
                "type": "object",
                "properties": {
                    "workspace": handle_schema(),
                    "root": {
                        "type": "string",
                        "description": "Absolute project directory, only when no workspace handle exists yet. Supply root or workspace, never both."
                    },
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "File path (relative to workspace or absolute), optionally with :N, :N-M, :N+K, :N-, :-N, comma-separated ranges, or :raw selector."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based starting line number."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of lines to return."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "block_edit",
            "Apply line-addressed (`PUT N.=M:`), AST/Markdown block (`PUT N*:`), multi-file, or cut-and-move (`CUT N* @reg` -> `PUT <M @reg`) edits against a `snapshot_read` tag without re-emitting large target blocks. Use native `edit_file` for small single-block edits and `write_file` for new files. Ops after `[path#TAG]`: `PUT N.=M:` / `PUT N*:` (replace), `PUT <N:` / `PUT >N:` / `PUT >N*:` (insert before/after; `<1` BOF, `>$` EOF) with `+line` body; `CUT N.=M [@reg]` / `CUT N* [@reg]` and register paste `PUT <N [@reg]` / `PUT >N [@reg]` / `PUT >N* [@reg]` / `PUT N.=M @reg` / `PUT N* @reg`; `REM` (delete file); `MV DEST` (rename/move).",
            json!({
                "type": "object",
                "properties": {
                    "workspace": handle_schema(),
                    "input": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Multi-file patch payload starting each file section with `[path#TAG]` from `snapshot_read` followed by edit ops (`PUT`, `CUT`, `REM`, `MV`)."
                    }
                },
                "required": ["workspace", "input"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "ast_edit",
            "Rewrite a syntax pattern (pat) with a replacement template (out) in a local file or directory. $X captures one node; $$$ARGS captures a sequence. Preview by default; use apply:true to rewrite current matches. Use lsp_rename for semantic symbol renames.",
            json!({
                "type": "object",
                "properties": {
                    "workspace": handle_schema(),
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Target file or directory, relative to this workspace or absolute."
                    },
                    "glob": {
                        "type": "string",
                        "minLength": 1,
                        "description": "File filter under a directory target, e.g. **/*.ts."
                    },
                    "lang": {
                        "type": "string",
                        "minLength": 1
                    },
                    "pat": {
                        "type": "string",
                        "minLength": 1
                    },
                    "out": {
                        "type": "string"
                    },
                    "apply": {
                        "type": "boolean",
                        "description": "Omit or pass false to preview. Pass true to execute against the current files."
                    }
                },
                "required": ["workspace", "path", "pat", "out"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "lsp_rename",
            "Rename the symbol at file, 1-based line and symbol text. Preview shows the files, locations and source snippets the language server would edit. Coverage follows its project configuration. Use apply:true to recompute and apply.",
            json!({
                "type": "object",
                "properties": {
                    "workspace": handle_schema(),
                    "file": { "type": "string", "minLength": 1 },
                    "line": { "type": "number", "minimum": 1 },
                    "symbol": { "type": "string", "minLength": 1 },
                    "new_name": { "type": "string", "minLength": 1 },
                    "apply": {
                        "type": "boolean",
                        "description": "Omit or pass false to preview. Pass true to execute against the current files."
                    }
                },
                "required": ["workspace", "file", "line", "symbol", "new_name"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "close_workspace",
            "Release this handle, its kernels, snapshots, and temporary output. Only call when finished with them.",
            json!({
                "type": "object",
                "properties": {
                    "workspace": handle_schema()
                },
                "required": ["workspace"],
                "additionalProperties": false
            }),
        ),
    ]
}

#[derive(Debug, Deserialize)]
struct JsonRpcIncoming {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

fn request_id_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_default()
}

struct ActiveTaskGuard {
    count: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        if self.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.notify.notify_one();
        }
    }
}

/// Core MCP server managing workspaces and the shared LSP server pool.
pub struct McpServer {
    catalog: Vec<McpTool>,
    scopes: Arc<RwLock<HashMap<String, Arc<WorkspaceScope>>>>,
    lsp_manager: Arc<LspManager>,
    stopping: Arc<AtomicBool>,
    shutdown_token: CancellationToken,
    in_flight: Arc<Mutex<HashMap<String, CancellationToken>>>,
    active_tasks: Arc<AtomicUsize>,
    active_notify: Arc<Notify>,
}

impl McpServer {
    /// Construct a new MCP server instance.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            catalog: builtin_catalog(),
            scopes: Arc::new(RwLock::new(HashMap::new())),
            lsp_manager: Arc::new(LspManager::new()),
            stopping: Arc::new(AtomicBool::new(false)),
            shutdown_token: CancellationToken::new(),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            active_tasks: Arc::new(AtomicUsize::new(0)),
            active_notify: Arc::new(Notify::new()),
        })
    }

    /// Run the MCP server on process stdin/stdout, handling stdin EOF, SIGINT, and SIGTERM.
    pub async fn run_stdio(self: Arc<Self>) -> DevkitResult<()> {
        let signal_token = self.shutdown_token.clone();
        let signal_task = tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            signal_token.cancel();
        });

        let stdin = BufReader::new(tokio::io::stdin());
        let stdout = tokio::io::stdout();
        let res = self.run_io(stdin, stdout).await;
        signal_task.abort();
        res
    }

    /// Run the MCP JSON-RPC loop over arbitrary async streams (stdin/stdout or in-memory duplex).
    pub async fn run_io<R, W>(self: Arc<Self>, mut reader: R, writer: W) -> DevkitResult<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let writer = Arc::new(Mutex::new(writer));
        let mut line = String::new();
        let mut hit_eof = false;

        loop {
            line.clear();
            let read_res = tokio::select! {
                biased;
                _ = self.shutdown_token.cancelled() => break,
                res = reader.read_line(&mut line) => res,
            };

            match read_res {
                Ok(0) => {
                    hit_eof = true;
                    break;
                }
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let msg: JsonRpcIncoming = match serde_json::from_str(trimmed) {
                        Ok(parsed) => parsed,
                        Err(err) => {
                            let resp = JsonRpcResponse::err(
                                Value::Null,
                                -32700,
                                format!("Parse error: {err}"),
                            );
                            let _ = write_response(&writer, &resp).await;
                            continue;
                        }
                    };

                    let Some(method) = msg.method else {
                        continue;
                    };

                    // Notifications have no `id`.
                    let Some(id) = msg.id else {
                        self.handle_notification(&method, msg.params).await;
                        continue;
                    };

                    let server = Arc::clone(&self);
                    let out = Arc::clone(&writer);
                    let params = msg.params;
                    let req_key = request_id_key(&id);
                    let req_token = self.shutdown_token.child_token();
                    self.in_flight
                        .lock()
                        .await
                        .insert(req_key.clone(), req_token.clone());

                    self.active_tasks.fetch_add(1, Ordering::AcqRel);
                    let active_guard = ActiveTaskGuard {
                        count: Arc::clone(&self.active_tasks),
                        notify: Arc::clone(&self.active_notify),
                    };

                    tokio::spawn(async move {
                        let _guard = active_guard;
                        let response = server
                            .handle_request(id, &method, params, req_token)
                            .await;
                        server.in_flight.lock().await.remove(&req_key);
                        if !server.stopping.load(Ordering::SeqCst) {
                            if let Err(err) = write_response(&out, &response).await {
                                eprintln!("agy-devkit: failed writing MCP response: {err}");
                            }
                        }
                    });
                }
                Err(err) => {
                    eprintln!("agy-devkit: stdin read error: {err}");
                    break;
                }
            }
        }

        // On clean stdin EOF (e.g. piped one-shot requests), allow already-queued
        // requests to flush their responses before tearing down workspaces/LSPs.
        if hit_eof && !self.shutdown_token.is_cancelled() {
            self.drain_active_tasks().await;
        }

        self.shutdown().await;
        Ok(())
    }

    async fn drain_active_tasks(&self) {
        let drain = async {
            while self.active_tasks.load(Ordering::Acquire) > 0 {
                self.active_notify.notified().await;
            }
        };

        tokio::select! {
            _ = drain => {}
            _ = self.shutdown_token.cancelled() => {}
            _ = tokio::time::sleep(EOF_DRAIN_TIMEOUT) => {}
        }
    }

    /// Gracefully shut down all active workspaces and language servers.
    pub async fn shutdown(&self) {
        if self.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        self.shutdown_token.cancel();

        let active_scopes: Vec<Arc<WorkspaceScope>> = {
            let mut guard = self.scopes.write().await;
            guard.drain().map(|(_, s)| s).collect()
        };

        let mut close_tasks = Vec::with_capacity(active_scopes.len());
        for scope in active_scopes {
            close_tasks.push(tokio::spawn(async move {
                scope.close().await;
            }));
        }
        for task in close_tasks {
            let _ = task.await;
        }

        self.lsp_manager.shutdown_all().await;
    }

    async fn handle_notification(&self, method: &str, params: Option<Value>) {
        if method == "notifications/cancelled" {
            if let Some(req_id) = params.as_ref().and_then(|p| p.get("requestId")) {
                let key = request_id_key(req_id);
                if let Some(token) = self.in_flight.lock().await.get(&key) {
                    token.cancel();
                }
            }
        }
        // `notifications/initialized` and other notifications require no response.
    }

    async fn handle_request(
        &self,
        id: Value,
        method: &str,
        params: Option<Value>,
        cancel: CancellationToken,
    ) -> JsonRpcResponse {
        match method {
            "initialize" => {
                let requested = params
                    .as_ref()
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(Value::as_str);
                let negotiated = match requested {
                    Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v,
                    _ => SUPPORTED_PROTOCOL_VERSIONS[0],
                };
                JsonRpcResponse::ok(
                    id,
                    json!({
                        "protocolVersion": negotiated,
                        "capabilities": {
                            "tools": {}
                        },
                        "serverInfo": {
                            "name": SERVER_NAME,
                            "version": SERVER_VERSION
                        },
                        "instructions": SERVER_INSTRUCTIONS
                    }),
                )
            }
            "ping" => JsonRpcResponse::ok(id, json!({})),
            "tools/list" => JsonRpcResponse::ok(id, json!({ "tools": self.catalog })),
            "tools/call" => {
                let Some(params_obj) = params.and_then(|v| v.as_object().cloned()) else {
                    return JsonRpcResponse::err(
                        id,
                        -32602,
                        "Invalid params: expected object for tools/call",
                    );
                };
                let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
                    return JsonRpcResponse::err(
                        id,
                        -32602,
                        "Invalid params: missing tool name",
                    );
                };
                let arguments = params_obj
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new()));

                let tool_result = match self.call_tool(name, arguments, cancel).await {
                    Ok(res) => res,
                    Err(err) => ToolResult::error(err.to_string()),
                };

                match serde_json::to_value(tool_result) {
                    Ok(val) => JsonRpcResponse::ok(id, val),
                    Err(err) => JsonRpcResponse::err(
                        id,
                        -32603,
                        format!("Failed to serialize tool result: {err}"),
                    ),
                }
            }
            other => JsonRpcResponse::err(id, -32601, format!("Method not found: {other}")),
        }
    }

    /// Execute `tools/call` dispatch with one-step `snapshot_read(root, path)` cold open.
    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        cancel: CancellationToken,
    ) -> DevkitResult<ToolResult> {
        let mut args_map = match arguments {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            _ => {
                return Err(DevkitError::InvalidInput(
                    "Tool arguments must be a JSON object.".to_string(),
                ));
            }
        };

        let workspace_val = args_map.remove("workspace");
        let root_val = args_map.remove("root");
        let has_root = matches!(root_val, Some(ref v) if !v.is_null());
        let has_workspace = matches!(workspace_val, Some(ref v) if !v.is_null());

        let first_read = name == "snapshot_read" && has_root;
        if has_root && (!first_read || has_workspace) {
            return Err(DevkitError::InvalidInput(
                "Use root only for an initial snapshot_read, instead of workspace.".to_string(),
            ));
        }

        if name == "open_workspace" || first_read {
            let directory_val = if first_read {
                root_val
            } else {
                if workspace_val.is_some() {
                    return Err(DevkitError::InvalidInput(
                        "Unexpected open_workspace argument: workspace".to_string(),
                    ));
                }
                let path = args_map.remove("path");
                if !args_map.is_empty() {
                    let extra: Vec<&str> = args_map.keys().map(String::as_str).collect();
                    return Err(DevkitError::InvalidInput(format!(
                        "Unexpected open_workspace arguments: {}",
                        extra.join(", ")
                    )));
                }
                path
            };

            let Some(directory) = directory_val.as_ref().and_then(Value::as_str) else {
                return Err(DevkitError::InvalidInput(
                    "Missing workspace directory.".to_string(),
                ));
            };

            let scope = Arc::new(
                WorkspaceScope::open(directory, Arc::clone(&self.lsp_manager)).await?,
            );

            let read_result = if first_read {
                match scope
                    .call("snapshot_read", Value::Object(args_map), cancel.clone())
                    .await
                {
                    Ok(res) if res.is_error => {
                        scope.close().await;
                        return Ok(ToolResult {
                            content: res.content,
                            is_error: true,
                            structured_content: None,
                        });
                    }
                    Ok(res) => Some(res),
                    Err(err) => {
                        scope.close().await;
                        return Err(err);
                    }
                }
            } else {
                None
            };

            let scope_id = scope.id().to_string();
            {
                let mut guard = self.scopes.write().await;
                if self.stopping.load(Ordering::SeqCst) || cancel.is_cancelled() {
                    drop(guard);
                    scope.close().await;
                    return Err(DevkitError::Cancelled("Open cancelled.".to_string()));
                }
                guard.insert(scope_id.clone(), scope);
            }

            let structured = json!({ "workspace": scope_id });
            let mut content = vec![ContentItem::text(serde_json::to_string(&structured)?)];
            if let Some(read_res) = read_result {
                content.extend(read_res.content);
            }
            return Ok(ToolResult::with_structured(content, structured));
        }

        let Some(workspace_id) = workspace_val.as_ref().and_then(Value::as_str) else {
            return Err(DevkitError::InvalidInput(
                "Pass your existing workspace handle, or start with snapshot_read(root, path) or open_workspace(path)."
                    .to_string(),
            ));
        };

        if name == "close_workspace" {
            if !args_map.is_empty() {
                let extra: Vec<&str> = args_map.keys().map(String::as_str).collect();
                return Err(DevkitError::InvalidInput(format!(
                    "Unexpected close_workspace arguments: {}",
                    extra.join(", ")
                )));
            }
            let scope = self.scopes.write().await.remove(workspace_id);
            let Some(scope) = scope else {
                return Err(DevkitError::NotFound(
                    "Unknown workspace handle. Use open_workspace; previous kernel state is not available on a new handle."
                        .to_string(),
                ));
            };
            scope.close().await;
            return Ok(ToolResult::text("Closed."));
        }

        let scope = {
            let guard = self.scopes.read().await;
            guard.get(workspace_id).cloned()
        };
        let Some(scope) = scope else {
            return Err(DevkitError::NotFound(
                "Unknown workspace handle. Use open_workspace; previous kernel state is not available on a new handle."
                    .to_string(),
            ));
        };

        let result = scope.call(name, Value::Object(args_map), cancel).await?;
        Ok(ToolResult {
            content: result.content,
            is_error: result.is_error,
            structured_content: result.structured_content,
        })
    }
}

async fn write_response<W: AsyncWrite + Unpin>(
    writer: &Arc<Mutex<W>>,
    response: &JsonRpcResponse,
) -> std::io::Result<()> {
    let encoded = serde_json::to_string(response)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    let mut guard = writer.lock().await;
    guard.write_all(encoded.as_bytes()).await?;
    guard.write_all(b"\n").await?;
    guard.flush().await
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut sigterm = signal(SignalKind::terminate()).ok();
    let mut sigint = signal(SignalKind::interrupt()).ok();

    match (&mut sigterm, &mut sigint) {
        (Some(term), Some(int)) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        }
        (Some(term), None) => {
            let _ = term.recv().await;
        }
        (None, Some(int)) => {
            let _ = int.recv().await;
        }
        (None, None) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    async fn send_and_recv(
        client_write: &mut tokio::io::DuplexStream,
        client_read: &mut BufReader<tokio::io::DuplexStream>,
        msg: Value,
    ) -> Value {
        let mut line = serde_json::to_string(&msg).unwrap();
        line.push('\n');
        client_write.write_all(line.as_bytes()).await.unwrap();
        client_write.flush().await.unwrap();

        let mut resp_line = String::new();
        let n = client_read.read_line(&mut resp_line).await.unwrap();
        assert!(n > 0, "expected JSON-RPC response line");
        serde_json::from_str(resp_line.trim()).unwrap()
    }

    #[tokio::test]
    async fn mcp_initialize_list_open_and_close_workspace() {
        let (server_in, mut client_write) = duplex(16 * 1024);
        let (client_in, server_out) = duplex(16 * 1024);
        let mut client_read = BufReader::new(client_in);

        let server = McpServer::new();
        let server_task = tokio::spawn({
            let server = Arc::clone(&server);
            async move {
                server
                    .run_io(BufReader::new(server_in), server_out)
                    .await
                    .unwrap();
            }
        });

        // 1. Initialize across protocol versions
        for (req_id, requested, expected) in [
            (1, "2024-11-05", "2024-11-05"),
            (2, "2025-03-26", "2025-03-26"),
            (3, "2025-06-18", "2025-06-18"),
            (4, "2099-01-01", "2025-06-18"),
        ] {
            let init = send_and_recv(
                &mut client_write,
                &mut client_read,
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": requested,
                        "capabilities": {},
                        "clientInfo": { "name": "test-client", "version": "1.0" }
                    }
                }),
            )
            .await;
            assert_eq!(init["id"], req_id);
            assert_eq!(init["result"]["protocolVersion"], expected);
            assert_eq!(init["result"]["serverInfo"]["name"], "agy-devkit");
            assert_eq!(init["result"]["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
            assert_eq!(init["result"]["instructions"], SERVER_INSTRUCTIONS);
            let instructions = init["result"]["instructions"].as_str().unwrap();
            assert!(instructions.contains("snapshot_read"));
            assert!(instructions.contains("block_edit"));
            assert!(!instructions.contains("Context"));
        }

        // Send notifications/initialized (no response expected)
        client_write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        // 2. Ping
        let ping = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({"jsonrpc": "2.0", "id": "p1", "method": "ping"}),
        )
        .await;
        assert_eq!(ping["id"], "p1");
        assert_eq!(ping["result"], json!({}));

        // 3. tools/list returns strictly the 9 renamed core tools
        let listed = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({"jsonrpc": "2.0", "id": 10, "method": "tools/list", "params": {}}),
        )
        .await;
        let tools = listed["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "open_workspace",
                "eval",
                "lsp",
                "ast_grep",
                "snapshot_read",
                "block_edit",
                "ast_edit",
                "lsp_rename",
                "close_workspace"
            ]
        );
        // Verify lsp schema excludes rename and exposes read-only enum
        let lsp_tool = tools.iter().find(|t| t["name"] == "lsp").unwrap();
        let lsp_actions = lsp_tool["inputSchema"]["properties"]["action"]["enum"]
            .as_array()
            .unwrap();
        assert!(!lsp_actions.iter().any(|v| v == "rename"));
        assert!(lsp_actions.iter().any(|v| v == "references"));
        assert!(lsp_tool["inputSchema"]["properties"].get("new_name").is_none());

        // Verify complementary descriptions for snapshot_read, block_edit, and eval
        let snapshot_read_tool = tools
            .iter()
            .find(|t| t["name"] == "snapshot_read")
            .unwrap();
        assert!(snapshot_read_tool["description"]
            .as_str()
            .unwrap()
            .contains("block_edit"));
        assert!(snapshot_read_tool["inputSchema"]["properties"]
            .get("root")
            .is_some());

        let block_edit_tool = tools.iter().find(|t| t["name"] == "block_edit").unwrap();
        let block_edit_desc = block_edit_tool["description"].as_str().unwrap();
        assert!(block_edit_desc.contains("PUT N*:"));
        assert!(block_edit_desc.contains("edit_file"));

        let eval_tool = tools.iter().find(|t| t["name"] == "eval").unwrap();
        assert!(eval_tool["description"]
            .as_str()
            .unwrap()
            .contains("tool.snapshot_read"));

        // 4. open_workspace
        let dir = tempfile::tempdir().unwrap();
        let opened = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "open_workspace",
                    "arguments": { "path": dir.path().to_str().unwrap() }
                }
            }),
        )
        .await;
        assert!(opened["result"].get("isError").is_none());
        let workspace_id = opened["result"]["structuredContent"]["workspace"]
            .as_str()
            .unwrap()
            .to_string();
        let text_payload: Value =
            serde_json::from_str(opened["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text_payload["workspace"], workspace_id);

        // 5. Reject root + workspace together on snapshot_read
        let bad_read = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": {
                    "name": "snapshot_read",
                    "arguments": {
                        "root": dir.path().to_str().unwrap(),
                        "workspace": workspace_id,
                        "path": "a.txt"
                    }
                }
            }),
        )
        .await;
        assert_eq!(bad_read["result"]["isError"], true);
        assert!(bad_read["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("instead of workspace"));

        // 6. Reject root on non-snapshot_read tools (including legacy `read` and `block_edit`)
        let bad_edit = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 13,
                "method": "tools/call",
                "params": {
                    "name": "block_edit",
                    "arguments": {
                        "root": dir.path().to_str().unwrap(),
                        "input": "[a.txt#0000]"
                    }
                }
            }),
        )
        .await;
        assert_eq!(bad_edit["result"]["isError"], true);
        assert!(bad_edit["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("instead of workspace"));

        let legacy_read_with_root = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 130,
                "method": "tools/call",
                "params": {
                    "name": "read",
                    "arguments": {
                        "root": dir.path().to_str().unwrap(),
                        "path": "a.txt"
                    }
                }
            }),
        )
        .await;
        assert_eq!(legacy_read_with_root["result"]["isError"], true);
        assert!(legacy_read_with_root["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("instead of workspace"));

        // 7. Reject mutating lsp action as read-only
        let bad_lsp = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 14,
                "method": "tools/call",
                "params": {
                    "name": "lsp",
                    "arguments": {
                        "workspace": workspace_id,
                        "action": "rename",
                        "file": "math.ts",
                        "line": 1,
                        "symbol": "sum",
                        "new_name": "add",
                        "apply": true
                    }
                }
            }),
        )
        .await;
        assert_eq!(bad_lsp["result"]["isError"], true);
        assert!(bad_lsp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("read-only"));

        // 8. close_workspace
        let closed = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 15,
                "method": "tools/call",
                "params": {
                    "name": "close_workspace",
                    "arguments": { "workspace": workspace_id }
                }
            }),
        )
        .await;
        assert!(closed["result"].get("isError").is_none());
        assert_eq!(closed["result"]["content"][0]["text"], "Closed.");

        // 9. Calling closed handle fails with Unknown workspace handle
        let after_close = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 16,
                "method": "tools/call",
                "params": {
                    "name": "eval",
                    "arguments": {
                        "workspace": workspace_id,
                        "language": "js",
                        "code": "print(1)"
                    }
                }
            }),
        )
        .await;
        assert_eq!(after_close["result"]["isError"], true);
        assert!(after_close["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Unknown workspace handle"));

        // 10. Graceful shutdown on stdin EOF
        drop(client_write);
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn piped_eof_flushes_queued_responses_before_shutdown() {
        let (server_in, mut client_write) = duplex(16 * 1024);
        let (client_in, server_out) = duplex(16 * 1024);
        let mut client_read = BufReader::new(client_in);

        let server = McpServer::new();
        let server_task = tokio::spawn({
            let server = Arc::clone(&server);
            async move {
                server
                    .run_io(BufReader::new(server_in), server_out)
                    .await
                    .unwrap();
            }
        });

        // Write request and immediately close stdin before reading the response.
        let req = "{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"ping\"}\n";
        client_write.write_all(req.as_bytes()).await.unwrap();
        client_write.flush().await.unwrap();
        drop(client_write);

        server_task.await.unwrap();

        let mut line = String::new();
        let n = client_read.read_line(&mut line).await.unwrap();
        assert!(n > 0);
        let resp: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(resp["id"], 42);
        assert_eq!(resp["result"], json!({}));
    }

    #[tokio::test]
    async fn open_workspace_rejects_unexpected_workspace_and_respects_shutdown() {
        let server = McpServer::new();
        let dir = tempfile::tempdir().unwrap();

        let extra_err = server
            .call_tool(
                "open_workspace",
                json!({
                    "path": dir.path().to_str().unwrap(),
                    "workspace": "unexpected-handle"
                }),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(extra_err
            .to_string()
            .contains("Unexpected open_workspace argument: workspace"));
        assert!(server.scopes.read().await.is_empty());

        // Opening after shutdown must not insert into `scopes` and must return Cancelled.
        server.shutdown().await;
        let cancelled = server
            .call_tool(
                "open_workspace",
                json!({ "path": dir.path().to_str().unwrap() }),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(cancelled.to_string().contains("Open cancelled"));
        assert!(server.scopes.read().await.is_empty());
    }
}
