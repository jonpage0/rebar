//! Standalone native JSON-RPC 2.0 MCP stdio server.
//!
//! Supports MCP protocol versions `2024-11-05`, `2025-03-26`, and `2025-06-18`,
//! exposing the 10 core coding tools (`open_workspace`, `eval`, `lsp`, `ast_grep`,
//! `snapshot_read`, `block_edit`, `ast_edit`, `lsp_rename`, `undo`, `close_workspace`),
//! `structuredContent`, `notifications/cancelled`, and graceful shutdown.
//!
//! Stdout is strictly reserved for newline-delimited JSON-RPC 2.0 frames; all
//! diagnostics are emitted to stderr.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Notify, RwLock};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::edit;
use crate::lsp::{self, LspManager, LSP_READONLY_ACTIONS};
use crate::results;
use crate::stats::{self, StatsRecorder, UsageEvent};
use crate::types::{ContentItem, McpTool, RebarError, RebarResult, ToolResult};
use crate::workspace::{WorkspaceOptions, WorkspaceScope};

pub const SERVER_NAME: &str = "rebar";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const SERVER_INSTRUCTIONS: &str = "\
Use rebar whenever accuracy depends on language semantics, syntax structure, or safe rollback. Pass a `workspace` handle (`open_workspace`, or `snapshot_read` with `root`), pass an absolute project directory path directly as `workspace` (auto-reuses any open workspace for that path), or omit `workspace` when targeting an absolute `file`/`path`.\n\
\n\
Situation -> required rebar tool:\n\
- Renaming a symbol (function, type, method, field, variable) -> `lsp_rename` (preview first, inspect any coverage-guard warnings for unlisted files, then `apply: true` with `diagnostics: true`; pass `force: true` only after verifying unlisted mentions are unrelated); never blind text search-and-replace or regex scripts.\n\
- Changing a function/method signature, deleting code, or refactoring a shared symbol -> `lsp` (`action: \"impact\"` or `\"references\"`) first to find all callers, affected tests, and co-change files before editing.\n\
- Finding where a symbol is defined, implemented, or typed -> `lsp` (`definition`, `type_definition`, `implementation`, `hover`, `symbols`) instead of grepping its spelling.\n\
- Finding a code pattern (calls to a function, an expression, or a syntax shape, ignoring comments/strings) -> `ast_grep`, not text grep or regex.\n\
- Making the same structural change across many call sites (swapping/adding arguments, migrating an API call, wrapping expressions) -> `ast_edit` (preview first, then `apply: true` with `diagnostics: true`), not a script or regex.\n\
- After editing code files -> check touched files with `lsp` (`action: \"diagnostics\"`) or `diagnostics: true` on `block_edit`/`ast_edit`/`lsp_rename` before reporting done.\n\
- Reading large code files or applying whole-block/symbol/multi-file edits -> `snapshot_read` (`:outline`, line ranges) + `block_edit` (prefer `PUT N*:`, `PUT sym:Name:`, `CUT`/`PUT` over raw `PUT N.=M:` line ranges). Keep your harness's native file tools for small/medium surgical edits, creating new files, and routine `.sql`/`.md`/config/plain-text reads and edits.\n\
- Reversing a bad multi-file edit -> `undo` (`list`, `dry_run`, `tx_id`) instead of `git checkout`.\n\
- Stateful multi-step analysis or inspecting oversized `res_N` outputs -> `eval` (`py`/`js`) with `await tool.result(\"res_N\", ...)`.\n\
\n\
If a language server fails or reports unchecked files, report the exact failure instead of assuming zero errors.";

/// Measured byte size and estimated token footprint of Rebar's MCP startup metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SchemaFootprint {
    pub tool_count: usize,
    pub tools_list_bytes: usize,
    pub tools_list_est_tokens: usize,
    pub instructions_bytes: usize,
    pub instructions_est_tokens: usize,
    pub total_bytes: usize,
    pub total_est_tokens: usize,
}

/// Compute the serialized byte footprint and estimated token count (`ceil(bytes / 4)`)
/// of `tools/list` plus `SERVER_INSTRUCTIONS`.
#[must_use]
pub fn schema_footprint() -> SchemaFootprint {
    let catalog = builtin_catalog();
    let tool_count = catalog.len();
    let tools_list_bytes =
        serde_json::to_vec(&json!({ "tools": catalog })).map_or(0, |bytes| bytes.len());
    let instructions_bytes = SERVER_INSTRUCTIONS.len();
    let total_bytes = tools_list_bytes.saturating_add(instructions_bytes);
    SchemaFootprint {
        tool_count,
        tools_list_bytes,
        tools_list_est_tokens: tools_list_bytes.div_ceil(4),
        instructions_bytes,
        instructions_est_tokens: instructions_bytes.div_ceil(4),
        total_bytes,
        total_est_tokens: total_bytes.div_ceil(4),
    }
}

const HANDLE_DESCRIPTION: &str =
    "Workspace handle from open_workspace/snapshot_read, or an absolute directory path (auto-reuses an open workspace). Optional when targeting an absolute file/path.";
const REQUIRED_WORKSPACE_DESCRIPTION: &str =
    "Workspace handle from open_workspace/snapshot_read, or an absolute directory path (auto-reuses an open workspace).";
const EOF_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

fn handle_schema() -> Value {
    json!({
        "type": "string",
        "description": HANDLE_DESCRIPTION
    })
}

fn required_workspace_schema() -> Value {
    json!({
        "type": "string",
        "description": REQUIRED_WORKSPACE_DESCRIPTION
    })
}

/// Build the catalog of the 10 core rebar MCP tools.
pub fn builtin_catalog() -> Vec<McpTool> {
    let readonly_actions: Vec<Value> = LSP_READONLY_ACTIONS
        .iter()
        .map(|s| Value::String((*s).to_string()))
        .collect();

    vec![
        McpTool::new(
            "open_workspace",
            "Explicitly open an isolated workspace handle (with its own eval kernels and snapshot cache) to reuse across turns. Optional for quick one-off lookups: other tools also accept an absolute directory path in `workspace` or infer the repo root from an absolute `file`/`path`.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        )
        .with_output_schema(json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string" }
            },
            "required": ["workspace"],
            "additionalProperties": false
        })),
        McpTool::new(
            "eval",
            "Use for stateful multi-step Python (`py`) or JS/Bun (`js`) exploration across turns and for inspecting/filtering oversized `res_N` outputs instead of writing throwaway scripts. Variables survive calls on this handle; `reset` restarts only the chosen language. Print with `print` or `console.log`. Oversized output auto-spills to `res_N`. Inside cells, await `tool.lsp`, `tool.ast_grep`, or `tool.snapshot_read` (`tool.read`) without `workspace`, or inspect saved results via `await tool.result(\"res_N\", { query, regex, offset, limit })`, `await tool.last_result()`, and `await tool.results()`.",
            json!({
                "type": "object",
                "properties": {
                    "workspace": required_workspace_schema(),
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
            "Use before changing a function signature or deleting/refactoring a symbol (`action: \"impact\"` or `\"references\"`), to find definitions/types/implementations/hover/symbols instead of grepping a symbol's spelling, and to verify touched files after editing code (`action: \"diagnostics\"`). `action: \"impact\"` defaults to depth 1 (opt-in `2..4`) with tree-sitter fallback when no LSP is installed plus git co-change partners (`cochange: false` to omit). For `symbols`, pass `file: \"<path>\"` or `file: \"*\"` with a nonempty `query`; for position lookups use `file`, 1-based `line`, and `symbol` text.",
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
                    },
                    "depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 4,
                        "description": "Max caller hop depth for action: \"impact\" (default 1, max 4)."
                    },
                    "cochange": {
                        "type": "boolean",
                        "description": "Include git co-change partners for action: \"impact\" (default true)."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "ast_grep",
            "Use when finding a code pattern — such as all calls to a function, an expression, or a syntax shape — instead of text grep or regex (ignores comments and strings). E.g. `pat: \"console.log($X)\"` or `pat: \"foo($$$ARGS)\"`. `lang` is optional and inferred per file extension (omit to match across both `.ts` and `.tsx`). Large results return a preview plus a `res_N` handle inspectable in `eval` via `await tool.result(\"res_N\")`.",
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
                "required": ["pat"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "snapshot_read",
            "Use when reading large files via AST/Markdown outline folding (`path:outline`, `path:outline:budget=N`), reading disjoint line ranges (`path:1-20,80-100`, `path:-30`), or obtaining a verified `[path#TAG]` snapshot required before `block_edit`. Keep native file tools for routine small reads and routine `.sql`/`.md`/plain-text files. Unchanged already-read ranges auto-deduplicate to a 1-line ref (pass `:full` or `:raw` to re-emit). Pass `workspace` (handle or absolute dir), pass `root` to explicitly open a new handle, or omit both when `path` is absolute.",
            json!({
                "type": "object",
                "properties": {
                    "workspace": handle_schema(),
                    "root": {
                        "type": "string",
                        "description": "Absolute project directory to explicitly open a new workspace handle and read in one call. Supply root or workspace, never both."
                    },
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "File path (relative to workspace or absolute), optionally with :outline[:budget=N], :N, :N-M, :N+K, :N-, :-N, comma-separated ranges, :full, or :raw selector."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based starting line number (omit when using inline :N-M path ranges)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of lines to return (omit when using inline :N-M path ranges)."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "block_edit",
            "Use for whole AST/Markdown block edits (`PUT N*:`), symbol-named edits (`PUT sym:Name:` / `PUT sym:Type::method:`), large contiguous replacements (`PUT N.=M:`), multi-file batches, or cross-file moves (`CUT N* @reg` / `CUT sym:Name @reg` -> `PUT <M @reg`) against a `snapshot_read` tag without re-emitting large target blocks. Prefer `PUT N*:` / `PUT sym:Name:` over raw `PUT N.=M:` line ranges to avoid ±1 boundary clips, and keep native file edit tools for small/medium surgical edits, creating new files, and routine `.sql`/`.md` edits. Responses echo 2 surrounding context lines (`N|`) around each hunk; pass `diagnostics: true` to check touched files immediately. Ops after `[path#TAG]`: `PUT N*:` / `PUT sym:Name:` / `PUT N.=M:` (replace), `PUT <N:` / `PUT >N:` / `PUT >N*:` / `PUT <sym:Name:` / `PUT >sym:Name:` (insert before/after; `<1` BOF, `>$` EOF) with `+line` body; `CUT` and register paste `@reg`; `REM` (delete file); `MV DEST` (rename/move).",
            json!({
                "type": "object",
                "properties": {
                    "workspace": handle_schema(),
                    "input": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Multi-file patch payload starting each file section with `[path#TAG]` from `snapshot_read` followed by edit ops (`PUT`, `CUT`, `REM`, `MV`)."
                    },
                    "diagnostics": {
                        "type": "boolean",
                        "description": "When applying edits, run post-edit LSP diagnostics on touched files and append errors/warnings or unchecked-file reasons in the same response."
                    }
                },
                "required": ["input"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "ast_edit",
            "Use when making the same structural change across many call sites (e.g. swapping/adding arguments, migrating an API call, wrapping expressions) instead of writing a script or regex. Rewrites syntax pattern `pat` with template `out` (`$X` captures one node; `$$$ARGS` captures a sequence; `lang` is optional and inferred per file). Preview by default; pass `apply: true` (and `diagnostics: true`) to rewrite current matches. Use `lsp_rename` for semantic symbol renames.",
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
                    },
                    "diagnostics": {
                        "type": "boolean",
                        "description": "When applying edits, run post-edit LSP diagnostics on touched files and append errors/warnings or unchecked-file reasons in the same response."
                    }
                },
                "required": ["path", "pat", "out"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "lsp_rename",
            "Use whenever renaming a symbol (function, type, method, field, variable) across a project — never use blind text search-and-replace or regex scripts. Targets `file`, 1-based `line`, `symbol` text, and `new_name`. Preview (default) shows all files, locations, source snippets, and any workspace coverage-guard warnings for unlisted same-language files mentioning the symbol; `apply: true` refuses if unlisted code mentions exist unless verified and overridden with `force: true`. Pass `diagnostics: true` with `apply: true` to verify touched files.",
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
                    },
                    "diagnostics": {
                        "type": "boolean",
                        "description": "When applying edits, run post-edit LSP diagnostics on touched files and append errors/warnings or unchecked-file reasons in the same response."
                    },
                    "force": {
                        "type": "boolean",
                        "description": "When true alongside apply: true, proceed even if the workspace coverage guard finds unlisted same-language files containing the symbol in code (use only after confirming those mentions are unrelated same-name symbols)."
                    }
                },
                "required": ["file", "line", "symbol", "new_name"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "undo",
            "Use to safely reverse a committed multi-file edit (`tx_N` from `block_edit`, `ast_edit(apply: true)`, or `lsp_rename(apply: true)`) without `git checkout`. Supports `list: true`, `dry_run: true`, `tx_id`, and `force: true`. Persisted per workspace across restarts (also accessible offline via `rebar undo`) with SHA-256 conflict checks.",
            json!({
                "type": "object",
                "properties": {
                    "workspace": required_workspace_schema(),
                    "tx_id": {
                        "type": "string",
                        "description": "Specific transaction ID to revert (e.g. \"tx_1\"). Defaults to the latest non-reverted transaction."
                    },
                    "list": {
                        "type": "boolean",
                        "description": "When true, list recorded transactions in this workspace without modifying files."
                    },
                    "dry_run": {
                        "type": "boolean",
                        "description": "When true, validate conflicts and preview the planned reversal without modifying disk."
                    },
                    "force": {
                        "type": "boolean",
                        "description": "When true, overwrite newer conflicting changes on disk."
                    }
                },
                "required": ["workspace"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "close_workspace",
            "Use when finished with a workspace to release its language servers, kernels, snapshots, and temporary results. Do not call at the end of every turn while still working.",
            json!({
                "type": "object",
                "properties": {
                    "workspace": required_workspace_schema()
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
    path_scopes: Arc<RwLock<HashMap<PathBuf, String>>>,
    auto_open_lock: Arc<Mutex<()>>,
    lsp_manager: Arc<LspManager>,
    stopping: Arc<AtomicBool>,
    shutdown_token: CancellationToken,
    in_flight: Arc<Mutex<HashMap<String, CancellationToken>>>,
    active_tasks: Arc<AtomicUsize>,
    active_notify: Arc<Notify>,
    session_id: String,
    client_info: RwLock<Option<(String, Option<String>)>>,
    stats: StatsRecorder,
    persist_journals: bool,
}

impl McpServer {
    /// Construct a new MCP server instance configured from environment variables
    /// (with durable per-workspace edit journals enabled unless disabled via `REBAR_JOURNAL=0`).
    pub fn new() -> Arc<Self> {
        Self::new_with_options(StatsRecorder::from_env(), true)
    }

    /// Construct a new MCP server instance with an explicit [`StatsRecorder`]
    /// and in-memory edit journals (isolated for tests).
    pub fn new_with_stats(stats: StatsRecorder) -> Arc<Self> {
        Self::new_with_options(stats, false)
    }

    /// Construct a new MCP server instance with explicit telemetry and journal persistence settings.
    pub fn new_with_options(stats: StatsRecorder, persist_journals: bool) -> Arc<Self> {
        Arc::new(Self {
            catalog: builtin_catalog(),
            scopes: Arc::new(RwLock::new(HashMap::new())),
            path_scopes: Arc::new(RwLock::new(HashMap::new())),
            auto_open_lock: Arc::new(Mutex::new(())),
            lsp_manager: Arc::new(LspManager::new()),
            stopping: Arc::new(AtomicBool::new(false)),
            shutdown_token: CancellationToken::new(),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            active_tasks: Arc::new(AtomicUsize::new(0)),
            active_notify: Arc::new(Notify::new()),
            session_id: Uuid::new_v4().to_string(),
            client_info: RwLock::new(None),
            stats,
            persist_journals,
        })
    }

    /// Run the MCP server on process stdin/stdout, handling stdin EOF, SIGINT, and SIGTERM.
    pub async fn run_stdio(self: Arc<Self>) -> RebarResult<()> {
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
    pub async fn run_io<R, W>(self: Arc<Self>, mut reader: R, writer: W) -> RebarResult<()>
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
                        let response = server.handle_request(id, &method, params, req_token).await;
                        server.in_flight.lock().await.remove(&req_key);
                        if !server.stopping.load(Ordering::SeqCst) {
                            if let Err(err) = write_response(&out, &response).await {
                                eprintln!("rebar: failed writing MCP response: {err}");
                            }
                        }
                    });
                }
                Err(err) => {
                    eprintln!("rebar: stdin read error: {err}");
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
            self.path_scopes.write().await.clear();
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
                if let Some(info) = params
                    .as_ref()
                    .and_then(|p| p.get("clientInfo"))
                    .and_then(Value::as_object)
                {
                    let name = info
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let version = info
                        .get("version")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    if let Some(name) = name {
                        *self.client_info.write().await = Some((name, version));
                    }
                }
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
                    return JsonRpcResponse::err(id, -32602, "Invalid params: missing tool name");
                };
                let arguments = params_obj
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new()));
                let trace_ctx = extract_trace_context(&params_obj);

                let started = Instant::now();
                let ts = stats::unix_timestamp_secs();
                let sub_action = stats::extract_sub_action(name, &arguments);
                let fallback_workspace = self.resolve_call_workspace(name, &arguments).await;

                let (call_res, resolved_workspace) =
                    self.call_tool_with_workspace(name, arguments, cancel).await;
                let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                let mut workspace = resolved_workspace.or(fallback_workspace);

                let (tool_result, ok, error_kind) = match call_res {
                    Ok(res) => {
                        let ok = !res.is_error;
                        let error_kind = (!ok).then(|| "ToolError".to_string());
                        (res, ok, error_kind)
                    }
                    Err(err) => {
                        let kind = stats::error_kind_label(&err).to_string();
                        (ToolResult::error(err.to_string()), false, Some(kind))
                    }
                };

                if workspace.is_none() {
                    if let Some(opened_id) = tool_result
                        .structured_content
                        .as_ref()
                        .and_then(|v| v.get("workspace"))
                        .and_then(Value::as_str)
                    {
                        if let Some(scope) = self.scopes.read().await.get(opened_id) {
                            workspace = stats::workspace_basename(scope.cwd());
                        }
                    }
                }

                let (bytes_out, truncated) = inspect_tool_output(&tool_result);
                let (client_name, client_version) = match self.client_info.read().await.clone() {
                    Some((name, version)) => (Some(name), version),
                    None => (None, None),
                };

                self.stats.record_with_otlp_trace(
                    UsageEvent {
                        ts,
                        session_id: self.session_id.clone(),
                        client_name,
                        client_version,
                        workspace,
                        tool: name.to_string(),
                        sub_action,
                        ok,
                        error_kind,
                        duration_ms,
                        bytes_out,
                        truncated,
                    },
                    trace_ctx,
                );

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

    async fn resolve_call_workspace(&self, name: &str, args: &Value) -> Option<String> {
        if let Some(ws_spec) = args.get("workspace").and_then(Value::as_str) {
            if let Some(scope) = self.scopes.read().await.get(ws_spec) {
                return stats::workspace_basename(scope.cwd());
            }
            if Path::new(ws_spec).is_absolute() {
                return stats::workspace_basename(Path::new(ws_spec));
            }
        }
        let dir_arg = match name {
            "open_workspace" => args.get("path").and_then(Value::as_str),
            "snapshot_read" => args.get("root").and_then(Value::as_str),
            _ => None,
        };
        if let Some(base) = dir_arg.and_then(|dir| stats::workspace_basename(Path::new(dir))) {
            return Some(base);
        }
        let args_obj = args.as_object()?;
        let inferred_target = extract_inferred_target_path(name, args_obj)?;
        let root = lsp::infer_workspace_root_for_path(Path::new(&inferred_target));
        stats::workspace_basename(&root)
    }

    async fn preview_bytes_for_current_client(&self) -> usize {
        let info = self.client_info.read().await;
        results::preview_bytes_for_client(info.as_ref().map(|(n, _)| n.as_str()))
    }

    /// Reuse an already-open workspace for `dir_path`'s canonical directory, or atomically open
    /// and register one so warm LSP servers, snapshots, and journals are shared across calls.
    async fn get_or_open_workspace_by_dir(
        &self,
        dir_path: &str,
        cancel: &CancellationToken,
    ) -> RebarResult<Arc<WorkspaceScope>> {
        let raw = Path::new(dir_path);
        if !raw.is_absolute() {
            return Err(RebarError::InvalidInput(
                "Use the absolute workspace directory.".to_string(),
            ));
        }
        let canonical_dir = tokio::fs::canonicalize(raw).await.map_err(|err| {
            RebarError::NotFound(format!("Cannot open workspace '{dir_path}': {err}"))
        })?;
        let meta = tokio::fs::metadata(&canonical_dir).await?;
        if !meta.is_dir() {
            return Err(RebarError::InvalidInput(
                "Workspace is not a directory.".to_string(),
            ));
        }

        // Fast path: reuse an existing open scope mapped to this canonical directory.
        if let Some(existing) = self.find_open_scope_for_canonical_dir(&canonical_dir).await {
            return Ok(existing);
        }

        let _open_guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(RebarError::Cancelled("Open cancelled.".to_string()));
            }
            guard = self.auto_open_lock.lock() => guard,
        };

        if let Some(existing) = self.find_open_scope_for_canonical_dir(&canonical_dir).await {
            return Ok(existing);
        }

        let preview_bytes = self.preview_bytes_for_current_client().await;
        let canonical_str = canonical_dir.to_string_lossy();
        let scope = Arc::new(
            WorkspaceScope::open_with_options(
                canonical_str.as_ref(),
                Arc::clone(&self.lsp_manager),
                WorkspaceOptions {
                    preview_bytes,
                    persist_journal: self.persist_journals,
                },
            )
            .await?,
        );

        let scope_id = scope.id().to_string();
        let scope_cwd = scope.cwd().to_path_buf();
        {
            let mut scopes_guard = self.scopes.write().await;
            if self.stopping.load(Ordering::SeqCst) || cancel.is_cancelled() {
                drop(scopes_guard);
                scope.close().await;
                return Err(RebarError::Cancelled("Open cancelled.".to_string()));
            }
            scopes_guard.insert(scope_id.clone(), Arc::clone(&scope));
            self.path_scopes.write().await.insert(scope_cwd, scope_id);
        }

        Ok(scope)
    }

    async fn find_open_scope_for_canonical_dir(
        &self,
        canonical_dir: &Path,
    ) -> Option<Arc<WorkspaceScope>> {
        let mapped_id = self.path_scopes.read().await.get(canonical_dir).cloned();
        if let Some(id) = mapped_id {
            if let Some(scope) = self.scopes.read().await.get(&id).cloned() {
                if scope.cwd() == canonical_dir {
                    return Some(scope);
                }
            }
        }
        let scopes_guard = self.scopes.read().await;
        scopes_guard
            .values()
            .find(|scope| scope.cwd() == canonical_dir)
            .cloned()
    }

    /// Resolve an open or auto-opened workspace for an absolute target file/directory when
    /// `workspace` was omitted. Prefers the deepest already-open workspace containing the target
    /// before inferring the repository/project root on disk.
    async fn resolve_scope_for_inferred_path(
        &self,
        raw_target: &str,
        cancel: &CancellationToken,
    ) -> RebarResult<Arc<WorkspaceScope>> {
        let target_path = Path::new(raw_target);
        let norm_target = edit::canonicalize_existing_or_ancestor(target_path);
        let start_dir = if norm_target.is_dir() {
            norm_target
        } else {
            norm_target
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or(norm_target)
        };

        let matching_existing = {
            let scopes_guard = self.scopes.read().await;
            let path_guard = self.path_scopes.read().await;
            let mut best: Option<(usize, bool, Arc<WorkspaceScope>)> = None;
            for (id, scope) in scopes_guard.iter() {
                if start_dir.starts_with(scope.cwd()) {
                    let depth = scope.cwd().components().count();
                    let is_primary = path_guard.get(scope.cwd()).is_some_and(|p| p == id);
                    let replace = match &best {
                        None => true,
                        Some((best_depth, best_primary, _)) => {
                            depth > *best_depth
                                || (depth == *best_depth && is_primary && !*best_primary)
                        }
                    };
                    if replace {
                        best = Some((depth, is_primary, Arc::clone(scope)));
                    }
                }
            }
            best.map(|(_, _, s)| s)
        };
        if let Some(scope) = matching_existing {
            return Ok(scope);
        }

        let inferred_root = lsp::infer_workspace_root_for_path(target_path);
        let root_str = inferred_root.to_string_lossy();
        self.get_or_open_workspace_by_dir(root_str.as_ref(), cancel)
            .await
    }

    async fn remove_scope_by_id_or_dir(&self, workspace_spec: &str) -> Option<Arc<WorkspaceScope>> {
        let mut scopes_guard = self.scopes.write().await;
        let mut path_guard = self.path_scopes.write().await;

        let removed_id = if scopes_guard.contains_key(workspace_spec) {
            Some(workspace_spec.to_string())
        } else if Path::new(workspace_spec).is_absolute() {
            let canonical = tokio::fs::canonicalize(workspace_spec)
                .await
                .unwrap_or_else(|_| {
                    edit::canonicalize_existing_or_ancestor(Path::new(workspace_spec))
                });
            path_guard
                .get(&canonical)
                .filter(|id| scopes_guard.contains_key(id.as_str()))
                .cloned()
                .or_else(|| {
                    scopes_guard
                        .iter()
                        .find(|(_, s)| s.cwd() == canonical)
                        .map(|(id, _)| id.clone())
                })
        } else {
            None
        };

        let id = removed_id?;
        let scope = scopes_guard.remove(&id)?;
        let cwd = scope.cwd().to_path_buf();
        if path_guard.get(&cwd).is_some_and(|mapped| mapped == &id) {
            if let Some(replacement_id) = scopes_guard
                .iter()
                .find(|(_, s)| s.cwd() == cwd)
                .map(|(other_id, _)| other_id.clone())
            {
                path_guard.insert(cwd, replacement_id);
            } else {
                path_guard.remove(&cwd);
            }
        }
        Some(scope)
    }

    /// Execute `tools/call` dispatch directly (test convenience wrapper around
    /// [`Self::call_tool_with_workspace`]).
    #[cfg(test)]
    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        cancel: CancellationToken,
    ) -> RebarResult<ToolResult> {
        self.call_tool_with_workspace(name, arguments, cancel)
            .await
            .0
    }

    async fn call_tool_with_workspace(
        &self,
        name: &str,
        arguments: Value,
        cancel: CancellationToken,
    ) -> (RebarResult<ToolResult>, Option<String>) {
        let mut args_map = match arguments {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            _ => {
                return (
                    Err(RebarError::InvalidInput(
                        "Tool arguments must be a JSON object.".to_string(),
                    )),
                    None,
                );
            }
        };

        let workspace_val = args_map.remove("workspace");
        let root_val = args_map.remove("root");
        let has_root = matches!(root_val, Some(ref v) if !v.is_null());
        let has_workspace = matches!(workspace_val, Some(ref v) if !v.is_null());

        let first_read = name == "snapshot_read" && has_root;
        if has_root && (!first_read || has_workspace) {
            return (
                Err(RebarError::InvalidInput(
                    "Use root only for an initial snapshot_read, instead of workspace.".to_string(),
                )),
                None,
            );
        }

        if name == "open_workspace" || first_read {
            let directory_val = if first_read {
                root_val
            } else {
                if workspace_val.is_some() {
                    return (
                        Err(RebarError::InvalidInput(
                            "Unexpected open_workspace argument: workspace".to_string(),
                        )),
                        None,
                    );
                }
                let path = args_map.remove("path");
                if !args_map.is_empty() {
                    let extra: Vec<&str> = args_map.keys().map(String::as_str).collect();
                    return (
                        Err(RebarError::InvalidInput(format!(
                            "Unexpected open_workspace arguments: {}",
                            extra.join(", ")
                        ))),
                        None,
                    );
                }
                path
            };

            let Some(directory) = directory_val.as_ref().and_then(Value::as_str) else {
                return (
                    Err(RebarError::InvalidInput(
                        "Missing workspace directory.".to_string(),
                    )),
                    None,
                );
            };

            let preview_bytes = self.preview_bytes_for_current_client().await;
            let scope = match WorkspaceScope::open_with_options(
                directory,
                Arc::clone(&self.lsp_manager),
                WorkspaceOptions {
                    preview_bytes,
                    persist_journal: self.persist_journals,
                },
            )
            .await
            {
                Ok(s) => Arc::new(s),
                Err(err) => return (Err(err), stats::workspace_basename(Path::new(directory))),
            };
            let ws_base = stats::workspace_basename(scope.cwd());

            let read_result = if first_read {
                match scope
                    .call("snapshot_read", Value::Object(args_map), cancel.clone())
                    .await
                {
                    Ok(res) if res.is_error => {
                        scope.close().await;
                        return (
                            Ok(ToolResult {
                                content: res.content,
                                is_error: true,
                                structured_content: None,
                            }),
                            ws_base,
                        );
                    }
                    Ok(res) => Some(res),
                    Err(err) => {
                        scope.close().await;
                        return (Err(err), ws_base);
                    }
                }
            } else {
                None
            };

            let scope_id = scope.id().to_string();
            let scope_cwd = scope.cwd().to_path_buf();
            {
                let mut guard = self.scopes.write().await;
                if self.stopping.load(Ordering::SeqCst) || cancel.is_cancelled() {
                    drop(guard);
                    scope.close().await;
                    return (
                        Err(RebarError::Cancelled("Open cancelled.".to_string())),
                        ws_base,
                    );
                }
                guard.insert(scope_id.clone(), scope);
                self.path_scopes
                    .write()
                    .await
                    .insert(scope_cwd, scope_id.clone());
            }

            let structured = json!({ "workspace": scope_id });
            let mut content = vec![ContentItem::text(
                match serde_json::to_string(&structured) {
                    Ok(s) => s,
                    Err(err) => return (Err(err.into()), ws_base),
                },
            )];
            if let Some(read_res) = read_result {
                content.extend(read_res.content);
            }
            return (
                Ok(ToolResult::with_structured(content, structured)),
                ws_base,
            );
        }

        let workspace_spec = match workspace_val {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s),
            Some(_) => {
                return (
                    Err(RebarError::InvalidInput(
                        "workspace must be a non-empty workspace handle or absolute directory path."
                            .to_string(),
                    )),
                    None,
                );
            }
        };

        if name == "close_workspace" {
            let Some(ws_spec) = workspace_spec else {
                return (
                    Err(RebarError::InvalidInput(
                        "Pass your existing workspace handle or absolute directory path to close_workspace."
                            .to_string(),
                    )),
                    None,
                );
            };
            if !args_map.is_empty() {
                let extra: Vec<&str> = args_map.keys().map(String::as_str).collect();
                return (
                    Err(RebarError::InvalidInput(format!(
                        "Unexpected close_workspace arguments: {}",
                        extra.join(", ")
                    ))),
                    None,
                );
            }
            let Some(scope) = self.remove_scope_by_id_or_dir(&ws_spec).await else {
                return (
                    Err(RebarError::NotFound(
                        "Unknown workspace handle. Use open_workspace; previous kernel state is not available on a new handle."
                            .to_string(),
                    )),
                    None,
                );
            };
            let ws_base = stats::workspace_basename(scope.cwd());
            scope.close().await;
            return (Ok(ToolResult::text("Closed.")), ws_base);
        }

        let scope = if let Some(ws_spec) = workspace_spec {
            let existing = {
                let guard = self.scopes.read().await;
                guard.get(&ws_spec).cloned()
            };
            if let Some(scope) = existing {
                scope
            } else if Path::new(&ws_spec).is_absolute() {
                match self.get_or_open_workspace_by_dir(&ws_spec, &cancel).await {
                    Ok(scope) => scope,
                    Err(err) => return (Err(err), stats::workspace_basename(Path::new(&ws_spec))),
                }
            } else {
                return (
                    Err(RebarError::NotFound(
                        "Unknown workspace handle. Use open_workspace; previous kernel state is not available on a new handle."
                            .to_string(),
                    )),
                    None,
                );
            }
        } else if let Some(inferred_target) = extract_inferred_target_path(name, &args_map) {
            match self
                .resolve_scope_for_inferred_path(&inferred_target, &cancel)
                .await
            {
                Ok(scope) => scope,
                Err(err) => {
                    let root = lsp::infer_workspace_root_for_path(Path::new(&inferred_target));
                    return (Err(err), stats::workspace_basename(&root));
                }
            }
        } else {
            return (
                Err(RebarError::InvalidInput(
                    "Pass a workspace handle or absolute directory path in `workspace`, pass an absolute file/path, or start with snapshot_read(root, path) or open_workspace(path)."
                        .to_string(),
                )),
                None,
            );
        };

        let ws_base = stats::workspace_basename(scope.cwd());
        let result = match scope.call(name, Value::Object(args_map), cancel).await {
            Ok(res) => res,
            Err(err) => return (Err(err), ws_base),
        };
        (
            Ok(ToolResult {
                content: result.content,
                is_error: result.is_error,
                structured_content: result.structured_content,
            }),
            ws_base,
        )
    }
}

/// Extract an absolute target file or directory path from tool arguments when `workspace` is
/// omitted, so one-off lookups and cross-repo edits can bind directly to the enclosing project.
fn extract_inferred_target_path(name: &str, args: &Map<String, Value>) -> Option<String> {
    let candidate = match name {
        "lsp" | "lsp_rename" => args
            .get("file")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "*")
            .map(ToString::to_string),
        "snapshot_read" | "read" => args
            .get("path")
            .and_then(Value::as_str)
            .map(edit::extract_read_selector_path)
            .filter(|s| !s.is_empty()),
        "ast_grep" | "ast_edit" => args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        "block_edit" | "edit" => args
            .get("input")
            .and_then(Value::as_str)
            .and_then(edit::extract_first_edit_section_path),
        _ => None,
    }?;
    Path::new(&candidate).is_absolute().then_some(candidate)
}

fn extract_trace_context(params: &Map<String, Value>) -> Option<stats::TraceContext> {
    params
        .get("_meta")
        .and_then(|meta| meta.get("traceparent"))
        .and_then(Value::as_str)
        .and_then(stats::parse_traceparent)
}

fn inspect_tool_output(result: &ToolResult) -> (usize, bool) {
    let mut bytes_out = 0usize;
    let mut truncated = false;
    for item in &result.content {
        if let Some(text) = item.as_text() {
            bytes_out = bytes_out.saturating_add(text.len());
            if text.contains("[Full result saved as ") || text.contains("Full output saved to ") {
                truncated = true;
            }
        }
    }
    (bytes_out, truncated)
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

        let server = McpServer::new_with_stats(StatsRecorder::with_path(None));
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
            assert_eq!(init["result"]["serverInfo"]["name"], "rebar");
            assert_eq!(
                init["result"]["serverInfo"]["version"],
                env!("CARGO_PKG_VERSION")
            );
            assert_eq!(init["result"]["instructions"], SERVER_INSTRUCTIONS);
            let instructions = init["result"]["instructions"].as_str().unwrap();
            assert!(instructions.contains("snapshot_read"));
            assert!(instructions.contains("block_edit"));
            assert!(instructions.contains("undo"));
            assert!(instructions.contains("impact"));
            assert!(instructions.contains("diagnostics"));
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

        // 3. tools/list returns strictly the 10 core tools
        let listed = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({"jsonrpc": "2.0", "id": 10, "method": "tools/list", "params": {}}),
        )
        .await;
        let tools = listed["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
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
                "undo",
                "close_workspace"
            ]
        );
        // Verify open_workspace publishes spec-compliant outputSchema matching structuredContent.
        let open_ws_tool = tools
            .iter()
            .find(|t| t["name"] == "open_workspace")
            .unwrap();
        assert_eq!(
            open_ws_tool["outputSchema"]["required"],
            json!(["workspace"])
        );
        assert_eq!(
            open_ws_tool["outputSchema"]["properties"]["workspace"]["type"],
            "string"
        );

        // Verify lsp schema excludes rename, exposes read-only enum including impact, depth (default 1), and cochange
        let lsp_tool = tools.iter().find(|t| t["name"] == "lsp").unwrap();
        let lsp_actions = lsp_tool["inputSchema"]["properties"]["action"]["enum"]
            .as_array()
            .unwrap();
        assert!(!lsp_actions.iter().any(|v| v == "rename"));
        assert!(lsp_actions.iter().any(|v| v == "references"));
        assert!(lsp_actions.iter().any(|v| v == "impact"));
        assert!(lsp_tool["inputSchema"]["properties"]
            .get("new_name")
            .is_none());
        let lsp_depth = lsp_tool["inputSchema"]["properties"]
            .get("depth")
            .expect("lsp schema must expose depth");
        assert_eq!(lsp_depth["type"], "integer");
        assert_eq!(lsp_depth["minimum"], 1);
        assert_eq!(lsp_depth["maximum"], 4);
        assert!(lsp_depth["description"]
            .as_str()
            .unwrap()
            .contains("default 1"));
        assert_eq!(
            lsp_tool["inputSchema"]["properties"]["cochange"]["type"],
            "boolean"
        );
        assert!(lsp_tool["description"].as_str().unwrap().contains("impact"));

        // Verify complementary descriptions and v0.4.0 properties
        let snapshot_read_tool = tools.iter().find(|t| t["name"] == "snapshot_read").unwrap();
        assert!(snapshot_read_tool["description"]
            .as_str()
            .unwrap()
            .contains("block_edit"));
        assert!(snapshot_read_tool["inputSchema"]["properties"]
            .get("root")
            .is_some());

        for edit_tool_name in ["block_edit", "ast_edit", "lsp_rename"] {
            let edit_tool = tools.iter().find(|t| t["name"] == edit_tool_name).unwrap();
            assert_eq!(
                edit_tool["inputSchema"]["properties"]["diagnostics"]["type"], "boolean",
                "{edit_tool_name} must expose boolean diagnostics property"
            );
        }

        let block_edit_tool = tools.iter().find(|t| t["name"] == "block_edit").unwrap();
        let block_edit_desc = block_edit_tool["description"].as_str().unwrap();
        assert!(block_edit_desc.contains("PUT N*:"));
        assert!(block_edit_desc.contains("native file edit tools"));

        // Verify SERVER_INSTRUCTIONS is harness-neutral and situation->action driven.
        assert!(!SERVER_INSTRUCTIONS.contains("read_file"));
        assert!(!SERVER_INSTRUCTIONS.contains("edit_file"));
        assert!(SERVER_INSTRUCTIONS.contains("lsp_rename"));
        assert!(SERVER_INSTRUCTIONS.contains("ast_grep"));
        assert!(SERVER_INSTRUCTIONS.contains("ast_edit"));
        assert!(SERVER_INSTRUCTIONS.contains("diagnostics"));

        let eval_tool = tools.iter().find(|t| t["name"] == "eval").unwrap();
        let eval_desc = eval_tool["description"].as_str().unwrap();
        assert!(eval_desc.contains("tool.snapshot_read"));
        assert!(eval_desc.contains("tool.result"));
        assert!(eval_desc.contains("tool.last_result"));
        assert!(eval_desc.contains("tool.results"));

        let undo_tool = tools.iter().find(|t| t["name"] == "undo").unwrap();
        assert_eq!(undo_tool["inputSchema"]["required"], json!(["workspace"]));
        let undo_props = undo_tool["inputSchema"]["properties"].as_object().unwrap();
        assert_eq!(undo_props["tx_id"]["type"], "string");
        assert_eq!(undo_props["list"]["type"], "boolean");
        assert_eq!(undo_props["dry_run"]["type"], "boolean");
        assert_eq!(undo_props["force"]["type"], "boolean");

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

        let server = McpServer::new_with_stats(StatsRecorder::with_path(None));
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
        let server = McpServer::new_with_stats(StatsRecorder::with_path(None));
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

    #[tokio::test]
    async fn mcp_records_client_info_and_usage_events_in_local_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("usage.jsonl");
        let ws_dir = dir.path().join("my-repo");
        std::fs::create_dir_all(&ws_dir).unwrap();

        let (server_in, mut client_write) = duplex(16 * 1024);
        let (client_in, server_out) = duplex(16 * 1024);
        let mut client_read = BufReader::new(client_in);

        let server = McpServer::new_with_stats(StatsRecorder::with_path(Some(ledger.clone())));
        let server_task = tokio::spawn({
            let server = Arc::clone(&server);
            async move {
                server
                    .run_io(BufReader::new(server_in), server_out)
                    .await
                    .unwrap();
            }
        });

        let _ = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "t3-code", "version": "1.2.3" }
                }
            }),
        )
        .await;

        let opened = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "open_workspace",
                    "arguments": { "path": ws_dir.to_str().unwrap() }
                }
            }),
        )
        .await;
        let ws_id = opened["result"]["structuredContent"]["workspace"]
            .as_str()
            .unwrap()
            .to_string();

        let _ = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "lsp",
                    "arguments": { "workspace": ws_id, "action": "rename" }
                }
            }),
        )
        .await;

        let _ = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "close_workspace",
                    "arguments": { "workspace": ws_id }
                }
            }),
        )
        .await;

        drop(client_write);
        server_task.await.unwrap();

        let report = stats::summarize_stats(
            &ledger,
            stats::CATALOG_TOOLS,
            None,
            stats::unix_timestamp_secs().saturating_add(1),
            "all",
        )
        .unwrap();
        assert_eq!(report.total_calls, 3);
        assert_eq!(report.sessions, 1);
        assert_eq!(report.ok_calls, 2);
        assert_eq!(report.error_calls, 1);
        assert_eq!(report.clients.len(), 1);
        assert_eq!(report.clients[0].client, "t3-code 1.2.3");
        assert_eq!(report.workspaces.len(), 1);
        assert_eq!(report.workspaces[0].workspace, "my-repo");
        assert_eq!(report.workspaces[0].calls, 3);
        assert!(report.unused_tools.contains(&"undo".to_string()));
        assert!(!report.unused_tools.contains(&"open_workspace".to_string()));
    }

    #[test]
    fn schema_footprint_and_traceparent_extraction_work() {
        let sf = schema_footprint();
        assert_eq!(sf.tool_count, 10);
        assert!(sf.tools_list_bytes > 2_000);
        assert_eq!(sf.instructions_bytes, SERVER_INSTRUCTIONS.len());
        assert_eq!(sf.total_bytes, sf.tools_list_bytes + sf.instructions_bytes);
        assert_eq!(sf.total_est_tokens, sf.total_bytes.div_ceil(4));

        let valid_params: Map<String, Value> = serde_json::from_value(json!({
            "name": "eval",
            "arguments": {},
            "_meta": {
                "traceparent": "00-4BF92F3577B34DA6A3CE929D0E0E4736-00F067AA0BA902B7-01"
            }
        }))
        .unwrap();
        let ctx = extract_trace_context(&valid_params).expect("valid traceparent");
        assert_eq!(ctx.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(ctx.parent_span_id, "00f067aa0ba902b7");

        let invalid_params: Map<String, Value> = serde_json::from_value(json!({
            "name": "eval",
            "_meta": { "traceparent": "ff-00000000000000000000000000000000-0000000000000000-00" }
        }))
        .unwrap();
        assert!(extract_trace_context(&invalid_params).is_none());
    }

    #[tokio::test]
    async fn antigravity_client_enforces_8kib_eval_spill_into_searchable_res_handle() {
        let dir = tempfile::tempdir().unwrap();
        let (server_in, mut client_write) = duplex(64 * 1024);
        let (client_in, server_out) = duplex(64 * 1024);
        let mut client_read = BufReader::new(client_in);

        let server = McpServer::new_with_stats(StatsRecorder::with_path(None));
        let server_task = tokio::spawn({
            let server = Arc::clone(&server);
            async move {
                server
                    .run_io(BufReader::new(server_in), server_out)
                    .await
                    .unwrap();
            }
        });

        let _ = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "antigravity-acp", "version": "2.0" }
                }
            }),
        )
        .await;

        let opened = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "open_workspace",
                    "arguments": { "path": dir.path().to_str().unwrap() }
                }
            }),
        )
        .await;
        let ws_id = opened["result"]["structuredContent"]["workspace"]
            .as_str()
            .unwrap()
            .to_string();

        // Emit ~14 KiB of Python stdout (> 8,192 B Antigravity ceiling, > 12,288 B default).
        let big_eval = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "eval",
                    "arguments": {
                        "workspace": ws_id,
                        "language": "py",
                        "code": "for i in range(400):\n    tag = 'NEEDLE_MATCH' if i == 250 else 'noise'\n    print(f'line_{i:03d}: {tag} ' + ('x' * 25))"
                    }
                }
            }),
        )
        .await;
        assert!(big_eval["result"].get("isError").is_none());
        let text = big_eval["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.len() <= results::ANTIGRAVITY_PREVIEW_BYTES,
            "expected <= {} bytes for antigravity, got {}",
            results::ANTIGRAVITY_PREVIEW_BYTES,
            text.len()
        );
        assert!(text.contains("[Full result saved as res_1"));

        // Inspect spilled eval output via regex search in a follow-up Python cell.
        let search_eval = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "eval",
                    "arguments": {
                        "workspace": ws_id,
                        "language": "py",
                        "code": "r = await tool.result('res_1', query=r'needle_\\w+', regex=True)\nprint(len(r.items), r.items[0]['line'])"
                    }
                }
            }),
        )
        .await;
        assert_eq!(
            search_eval["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
            "1 251"
        );

        let _ = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "close_workspace",
                    "arguments": { "workspace": ws_id }
                }
            }),
        )
        .await;

        drop(client_write);
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn path_based_and_inferred_workspace_auto_reuse_shares_snapshots_and_records_stats() {
        let base = tempfile::tempdir().unwrap();
        let ledger = base.path().join("usage.jsonl");
        let repo = base.path().join("auto-repo");
        let file = repo.join("packages/app/src/main.ts");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            "const a = 1;\nconst b = 2;\nconst c = 3;\nconst d = 4;\nconst e = 5;\n",
        )
        .unwrap();

        let (server_in, mut client_write) = duplex(64 * 1024);
        let (client_in, server_out) = duplex(64 * 1024);
        let mut client_read = BufReader::new(client_in);

        let server = McpServer::new_with_stats(StatsRecorder::with_path(Some(ledger.clone())));
        let server_task = tokio::spawn({
            let server = Arc::clone(&server);
            async move {
                server
                    .run_io(BufReader::new(server_in), server_out)
                    .await
                    .unwrap();
            }
        });

        // 1. Check schema required fields: workspace is optional on path-bearing tools, required on eval/undo/close_workspace.
        let listed = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
        )
        .await;
        let tools = listed["result"]["tools"].as_array().unwrap();
        for optional_ws in [
            "lsp",
            "ast_grep",
            "ast_edit",
            "lsp_rename",
            "block_edit",
            "snapshot_read",
        ] {
            let tool = tools.iter().find(|t| t["name"] == optional_ws).unwrap();
            let req = tool["inputSchema"]["required"].as_array().unwrap();
            assert!(
                !req.iter().any(|v| v == "workspace"),
                "{optional_ws} should allow omitting workspace: {req:?}"
            );
        }
        for required_ws in ["eval", "undo", "close_workspace"] {
            let tool = tools.iter().find(|t| t["name"] == required_ws).unwrap();
            let req = tool["inputSchema"]["required"].as_array().unwrap();
            assert!(
                req.iter().any(|v| v == "workspace"),
                "{required_ws} should keep workspace required: {req:?}"
            );
        }

        // 2. Omitted workspace on snapshot_read with absolute path + redundant limit auto-infers `auto-repo`.
        let abs_file = file.to_string_lossy().to_string();
        let abs_repo = repo.to_string_lossy().to_string();
        let read_resp = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "snapshot_read",
                    "arguments": {
                        "path": format!("{abs_file}:1-5:full"),
                        "limit": 5
                    }
                }
            }),
        )
        .await;
        assert!(read_resp["result"].get("isError").is_none(), "{read_resp}");
        let read_text = read_resp["result"]["content"][0]["text"].as_str().unwrap();
        let header = read_text.lines().next().unwrap().to_string();
        assert!(
            header.starts_with("[packages/app/src/main.ts#"),
            "expected repo-relative header from inferred .git root, got: {header}"
        );
        assert_eq!(server.scopes.read().await.len(), 1);

        // 3. Passing absolute dir path as `workspace` to block_edit reuses the exact same scope and cached snapshot!
        let edit_resp = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "block_edit",
                    "arguments": {
                        "workspace": abs_repo,
                        "input": format!("{header}\nPUT 3.=3:\n+const c = 30;")
                    }
                }
            }),
        )
        .await;
        assert!(edit_resp["result"].get("isError").is_none(), "{edit_resp}");
        let edit_text = edit_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(edit_text.contains("1|const a = 1;"), "{edit_text}");
        assert!(edit_text.contains("2|const b = 2;"), "{edit_text}");
        assert!(edit_text.contains("3:const c = 30;"), "{edit_text}");
        assert!(edit_text.contains("4|const d = 4;"), "{edit_text}");
        assert!(edit_text.contains("5|const e = 5;"), "{edit_text}");
        assert_eq!(server.scopes.read().await.len(), 1);

        // 4. Omitted workspace on block_edit with absolute path in [path#TAG] reuses the exact same scope!
        let new_tag = edit_text
            .lines()
            .next()
            .unwrap()
            .rsplit('#')
            .next()
            .unwrap()
            .trim_end_matches(']');
        let edit2_resp = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "block_edit",
                    "arguments": {
                        "input": format!("[{abs_file}#{new_tag}]\nPUT 3.=3:\n+const c = 300;")
                    }
                }
            }),
        )
        .await;
        assert!(
            edit2_resp["result"].get("isError").is_none(),
            "{edit2_resp}"
        );
        assert!(std::fs::read_to_string(&file)
            .unwrap()
            .contains("const c = 300;"));
        assert_eq!(server.scopes.read().await.len(), 1);

        // 5. Omitted workspace on ast_grep with absolute path reuses the same scope.
        let grep_resp = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "ast_grep",
                    "arguments": {
                        "path": abs_file,
                        "pat": "const c = $V"
                    }
                }
            }),
        )
        .await;
        assert!(grep_resp["result"].get("isError").is_none(), "{grep_resp}");
        assert!(grep_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("300"));
        assert_eq!(server.scopes.read().await.len(), 1);

        // 6. Omitted workspace with relative file path fails cleanly with InvalidInput.
        let rel_err = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "lsp",
                    "arguments": {
                        "action": "diagnostics",
                        "file": "packages/app/src/main.ts"
                    }
                }
            }),
        )
        .await;
        assert_eq!(rel_err["result"]["isError"], true);

        // 7. Closing by absolute directory path closes the auto-reused scope cleanly.
        let close_resp = send_and_recv(
            &mut client_write,
            &mut client_read,
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "close_workspace",
                    "arguments": { "workspace": abs_repo }
                }
            }),
        )
        .await;
        assert!(
            close_resp["result"].get("isError").is_none(),
            "{close_resp}"
        );
        assert_eq!(close_resp["result"]["content"][0]["text"], "Closed.");
        assert!(server.scopes.read().await.is_empty());

        drop(client_write);
        server_task.await.unwrap();

        // 8. Usage ledger accurately recorded workspace="auto-repo" for inferred & path-based calls.
        let ledger_text = std::fs::read_to_string(&ledger).unwrap();
        let events: Vec<Value> = ledger_text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let ok_events: Vec<&Value> = events.iter().filter(|e| e["ok"] == true).collect();
        assert_eq!(ok_events.len(), 5, "events: {events:?}");
        for ev in ok_events {
            assert_eq!(ev["workspace"], "auto-repo", "event: {ev}");
        }
    }
}
