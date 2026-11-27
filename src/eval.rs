//! Persistent Python and Bun/Node JS kernel manager (`EvalManager`) for the `eval` tool.
//!
//! Aligns with the shared NDJSON worker protocol implemented by `runners/runner.py`
//! and `runners/runner.js`:
//! - Inbound (Host -> Worker): `eval`, `tool_result`, `exit`
//! - Outbound (Worker -> Host): `ready`, `stdout`, `stderr`, `tool_call`, `done`
//!
//! Spawns lazy, per-workspace, per-language persistent workers using `tokio::process`,
//! embedding both runner scripts into the binary via `include_str!` and materializing
//! them on demand into the workspace's temporary `artifacts_dir`.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::types::{RebarError, RebarResult, ToolResult};

/// Embedded persistent Python NDJSON worker script (`runners/runner.py`).
const PYTHON_RUNNER: &str = include_str!("../runners/runner.py");
/// Embedded persistent Bun/Node JS NDJSON worker script (`runners/runner.js`).
const JS_RUNNER: &str = include_str!("../runners/runner.js");

/// Startup deadline waiting for a newly spawned worker to emit `{"type":"ready"}`.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Grace period after `SIGINT` before force-killing an unresponsive worker.
const INTERRUPT_GRACE: Duration = Duration::from_millis(1500);
/// Grace period after `{"type":"exit"}` during `dispose` / `reset`.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
/// Maximum raw worker stderr retained for crash/startup diagnostics.
const MAX_STDERR_BYTES: usize = 16 * 1024;
/// Clamp bounds for explicit positive `timeout` values (in seconds).
const MIN_TIMEOUT_SECS: f64 = 0.01;
const MAX_TIMEOUT_SECS: f64 = 86_400.0;

/// Tool names callable from inside an `eval` cell via `tool.<name>(args)`.
pub const EVAL_BRIDGE_TOOLS: &[&str] = &["snapshot_read", "read", "ast_grep", "lsp"];

/// Supported persistent eval kernel languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EvalLanguage {
    Py,
    Js,
}

impl EvalLanguage {
    fn label(self) -> &'static str {
        match self {
            Self::Py => "Python",
            Self::Js => "JavaScript",
        }
    }
}

/// Arguments for the `eval` tool (excluding `workspace`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EvalArgs {
    /// Target kernel language (`"py"` or `"js"`).
    pub language: EvalLanguage,
    /// Code cell to execute in the persistent kernel.
    pub code: String,
    /// When `true`, restart only the selected language kernel before running `code`.
    #[serde(default)]
    pub reset: bool,
    /// Optional execution timeout in seconds.
    #[serde(default)]
    pub timeout: Option<f64>,
}

/// NDJSON frames sent from Host (Rust) -> Worker (`runner.py` / `runner.js`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostToWorkerMessage {
    Eval {
        id: String,
        code: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    ToolResult {
        id: String,
        text: String,
        #[serde(rename = "isError")]
        is_error: bool,
    },
    Exit,
}

/// NDJSON frames sent from Worker (`runner.py` / `runner.js`) -> Host (Rust).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerToHostMessage {
    Ready,
    Stdout {
        id: String,
        data: String,
    },
    Stderr {
        id: String,
        data: String,
    },
    ToolCall {
        id: String,
        #[serde(rename = "evalId")]
        eval_id: String,
        name: String,
        #[serde(default)]
        args: Value,
    },
    Done {
        id: String,
        ok: bool,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
}

/// Boxed future returned by [`ToolBridge::call_tool`].
pub type BridgeFuture<'a> = Pin<Box<dyn Future<Output = RebarResult<ToolResult>> + Send + 'a>>;

/// Callback interface allowing an active `eval` cell to invoke read-only workspace tools
/// (`read`, `ast_grep`, `lsp`) without re-entering the per-workspace execution mutex.
pub trait ToolBridge: Send + Sync {
    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        cancel: CancellationToken,
    ) -> BridgeFuture<'a>;
}

/// Per-workspace manager owning independent persistent Python and JS worker processes.
#[derive(Debug, Default)]
pub struct EvalManager {
    py: Mutex<Option<WorkerSession>>,
    js: Mutex<Option<WorkerSession>>,
    next_eval_id: AtomicU64,
}

impl EvalManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn slot(&self, language: EvalLanguage) -> &Mutex<Option<WorkerSession>> {
        match language {
            EvalLanguage::Py => &self.py,
            EvalLanguage::Js => &self.js,
        }
    }

    fn allocate_eval_id(&self) -> String {
        let seq = self.next_eval_id.fetch_add(1, Ordering::Relaxed) + 1;
        format!("eval-{seq}")
    }

    /// Dispose all running eval kernels owned by this workspace.
    pub async fn dispose(&self) {
        let (py_worker, js_worker) = {
            let mut py = self.py.lock().await;
            let mut js = self.js.lock().await;
            (py.take(), js.take())
        };

        tokio::join!(
            async {
                if let Some(worker) = py_worker {
                    worker.shutdown().await;
                }
            },
            async {
                if let Some(worker) = js_worker {
                    worker.shutdown().await;
                }
            }
        );
    }
}

struct WorkerSession {
    language: EvalLanguage,
    runtime: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_lines: Lines<BufReader<ChildStdout>>,
    stderr_buf: Arc<std::sync::Mutex<String>>,
    stderr_task: Option<JoinHandle<()>>,
}

impl fmt::Debug for WorkerSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerSession")
            .field("language", &self.language)
            .field("runtime", &self.runtime)
            .field("pid", &self.child.id())
            .finish()
    }
}

impl Drop for WorkerSession {
    fn drop(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

enum InterruptReason {
    Cancelled,
    TimedOut(Duration),
}

enum CellExecution {
    /// Worker remained healthy and can stay cached in [`EvalManager`].
    Complete(RebarResult<ToolResult>),
    /// Worker exited, crashed, or stopped responding; caller must kill and clear the slot.
    RestartAndReturn(RebarResult<ToolResult>),
}

struct PendingToolCall<'a> {
    call_id: String,
    future: BridgeFuture<'a>,
}

fn start_tool_call<'a>(
    bridge: &'a dyn ToolBridge,
    name: String,
    args: Value,
    cancel: CancellationToken,
) -> BridgeFuture<'a> {
    Box::pin(async move { bridge.call_tool(&name, args, cancel).await })
}

async fn poll_any_tool_call<'a>(
    pending: &mut Vec<PendingToolCall<'a>>,
) -> (String, RebarResult<ToolResult>) {
    std::future::poll_fn(|cx| {
        for idx in 0..pending.len() {
            if let Poll::Ready(result) = pending[idx].future.as_mut().poll(cx) {
                let finished = pending.swap_remove(idx);
                return Poll::Ready((finished.call_id, result));
            }
        }
        Poll::Pending
    })
    .await
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Discover the runtime executable for `language` in workspace `cwd`.
fn discover_runtime(language: EvalLanguage, cwd: &Path) -> RebarResult<PathBuf> {
    match language {
        EvalLanguage::Py => {
            let local_candidates = [
                cwd.join(".venv").join("bin").join("python3"),
                cwd.join(".venv").join("bin").join("python"),
                cwd.join("venv").join("bin").join("python3"),
            ];
            for candidate in local_candidates {
                if is_executable_file(&candidate) {
                    return Ok(candidate);
                }
            }
            if let Ok(path) = which::which("python3") {
                return Ok(path);
            }
            if let Ok(path) = which::which("python") {
                return Ok(path);
            }
            Err(RebarError::Unavailable(
                "Python 3 is required for `eval` with `language: \"py\"`. Install Python 3.9+ (or create a `.venv` in the workspace) and run `rebar doctor` to verify."
                    .to_string(),
            ))
        }
        EvalLanguage::Js => {
            if let Ok(path) = which::which("bun") {
                return Ok(path);
            }
            if let Ok(path) = which::which("node") {
                return Ok(path);
            }
            Err(RebarError::Unavailable(
                "Bun or Node.js is required for `eval` with `language: \"js\"`. Install Bun (https://bun.sh) or Node.js 20+ and run `rebar doctor` to verify."
                    .to_string(),
            ))
        }
    }
}

/// Materialize the embedded runner script once into `artifacts_dir` and return its path.
async fn ensure_runner_script(
    language: EvalLanguage,
    artifacts_dir: &Path,
) -> RebarResult<PathBuf> {
    tokio::fs::create_dir_all(artifacts_dir).await?;
    let (filename, contents) = match language {
        EvalLanguage::Py => ("runner.py", PYTHON_RUNNER),
        EvalLanguage::Js => ("runner.js", JS_RUNNER),
    };
    let path = artifacts_dir.join(filename);
    let already_present = tokio::fs::metadata(&path)
        .await
        .map(|meta| meta.is_file() && meta.len() > 0)
        .unwrap_or(false);
    if !already_present {
        tokio::fs::write(&path, contents).await?;
    }
    Ok(path)
}

fn spawn_stderr_drain(
    mut stderr: ChildStderr,
    buf: Arc<std::sync::Mutex<String>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let text = String::from_utf8_lossy(&chunk[..n]);
                    if let Ok(mut guard) = buf.lock() {
                        guard.push_str(&text);
                        if guard.len() > MAX_STDERR_BYTES {
                            let mut cut = guard.len() - MAX_STDERR_BYTES;
                            while cut < guard.len() && !guard.is_char_boundary(cut) {
                                cut += 1;
                            }
                            guard.drain(..cut);
                        }
                    }
                }
            }
        }
    })
}

async fn write_stdin_frame(
    stdin: &mut Option<ChildStdin>,
    msg: &HostToWorkerMessage,
) -> RebarResult<()> {
    let Some(stdin) = stdin.as_mut() else {
        return Err(RebarError::External(
            "Eval worker stdin is closed.".to_string(),
        ));
    };
    let mut encoded = serde_json::to_string(msg)?;
    encoded.push('\n');
    stdin.write_all(encoded.as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

enum CancellableWrite {
    Written(RebarResult<()>),
    Cancelled,
}

async fn write_stdin_frame_cancellable(
    stdin: &mut Option<ChildStdin>,
    msg: &HostToWorkerMessage,
    cancel: &CancellationToken,
) -> CancellableWrite {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => CancellableWrite::Cancelled,
        res = write_stdin_frame(stdin, msg) => CancellableWrite::Written(res),
    }
}

fn send_sigint(child: &Child) -> bool {
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            if let Ok(pid_t) = libc::pid_t::try_from(pid) {
                if pid_t > 0 {
                    // SAFETY: Sends SIGINT strictly to our own live child process PID.
                    let rc = unsafe { libc::kill(pid_t, libc::SIGINT) };
                    return rc == 0;
                }
            }
        }
        false
    }
    #[cfg(not(unix))]
    {
        let _ = child;
        false
    }
}

fn resolve_timeout(timeout: Option<f64>) -> RebarResult<Option<Duration>> {
    let Some(secs) = timeout else {
        return Ok(None);
    };
    if !secs.is_finite() || secs < 0.0 {
        return Err(RebarError::InvalidInput(
            "eval timeout must be a non-negative finite number of seconds.".to_string(),
        ));
    }
    if secs == 0.0 {
        return Ok(None);
    }
    let clamped = secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS);
    Ok(Some(Duration::from_secs_f64(clamped)))
}

fn format_duration_secs(dur: Duration) -> String {
    let secs = dur.as_secs_f64();
    if (secs - secs.round()).abs() < 1e-6 {
        format!("{}", secs.round() as u64)
    } else {
        let s = format!("{secs:.3}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn trim_trailing_newlines(s: &str) -> &str {
    s.trim_end_matches(['\r', '\n'])
}

/// Format combined cell output (`stdout`, `stderr`, trailing expression `value`, or `error`)
/// matching `server.test.ts` (no trailing newline on single printed values; empty string when silent).
fn format_eval_output(
    stdout: &str,
    stderr: &str,
    value: Option<&str>,
    error: Option<&str>,
    ok: bool,
) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let out = trim_trailing_newlines(stdout);
    if !out.is_empty() {
        parts.push(out);
    }
    let err_out = trim_trailing_newlines(stderr);
    if !err_out.is_empty() {
        parts.push(err_out);
    }
    if ok {
        if let Some(val) = value {
            let trimmed = trim_trailing_newlines(val);
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
        }
    } else {
        if let Some(err_msg) = error {
            let trimmed = trim_trailing_newlines(err_msg);
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
        }
        if parts.is_empty() {
            parts.push("Evaluation failed.");
        }
    }
    parts.join("\n")
}

impl WorkerSession {
    async fn spawn(
        language: EvalLanguage,
        cwd: &Path,
        artifacts_dir: &Path,
        cancel: &CancellationToken,
    ) -> RebarResult<Self> {
        let runtime = discover_runtime(language, cwd)?;
        let script_path = ensure_runner_script(language, artifacts_dir).await?;

        let mut cmd = Command::new(&runtime);
        if language == EvalLanguage::Py {
            cmd.arg("-u")
                .env("PYTHONUTF8", "1")
                .env("PYTHONIOENCODING", "utf-8");
        }
        cmd.arg(&script_path)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|err| {
            RebarError::External(format!(
                "Failed to spawn {} eval worker ({}): {err}",
                language.label(),
                runtime.display()
            ))
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| RebarError::Internal("Eval worker missing piped stdin.".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RebarError::Internal("Eval worker missing piped stdout.".to_string()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RebarError::Internal("Eval worker missing piped stderr.".to_string()))?;

        let stderr_buf = Arc::new(std::sync::Mutex::new(String::new()));
        let stderr_task = spawn_stderr_drain(stderr, Arc::clone(&stderr_buf));

        let mut session = Self {
            language,
            runtime,
            child,
            stdin: Some(stdin),
            stdout_lines: BufReader::new(stdout).lines(),
            stderr_buf,
            stderr_task: Some(stderr_task),
        };

        if let Err(err) = session.wait_for_ready(cancel).await {
            session.force_kill().await;
            return Err(err);
        }

        Ok(session)
    }

    async fn wait_for_ready(&mut self, cancel: &CancellationToken) -> RebarResult<()> {
        let deadline = tokio::time::sleep(STARTUP_TIMEOUT);
        tokio::pin!(deadline);
        let mut startup_noise = String::new();

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(RebarError::Cancelled("eval cancelled.".to_string()));
                }
                _ = &mut deadline => {
                    let stderr_text = self.stderr_snapshot();
                    let mut msg = format!(
                        "Timed out waiting for {} eval worker ({}) to start.",
                        self.language.label(),
                        self.runtime.display()
                    );
                    if !stderr_text.trim().is_empty() {
                        msg.push_str("\nstderr:\n");
                        msg.push_str(stderr_text.trim());
                    }
                    if !startup_noise.trim().is_empty() {
                        msg.push_str("\nstdout:\n");
                        msg.push_str(startup_noise.trim());
                    }
                    return Err(RebarError::External(msg));
                }
                line_res = self.stdout_lines.next_line() => {
                    match line_res {
                        Ok(Some(line)) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            match serde_json::from_str::<WorkerToHostMessage>(trimmed) {
                                Ok(WorkerToHostMessage::Ready) => return Ok(()),
                                Ok(_) => {}
                                Err(_) => {
                                    if startup_noise.len() < 4096 {
                                        if !startup_noise.is_empty() {
                                            startup_noise.push('\n');
                                        }
                                        startup_noise.push_str(trimmed);
                                    }
                                }
                            }
                        }
                        Ok(None) => {
                            let status = tokio::time::timeout(
                                Duration::from_millis(500),
                                self.child.wait(),
                            )
                            .await
                            .ok()
                            .and_then(Result::ok);
                            let stderr_text = self.drain_stderr_briefly().await;
                            let mut msg = format!(
                                "{} eval worker ({}) exited before becoming ready",
                                self.language.label(),
                                self.runtime.display()
                            );
                            if let Some(st) = status {
                                msg.push_str(&format!(" ({st})"));
                            }
                            msg.push('.');
                            if !stderr_text.trim().is_empty() {
                                msg.push_str("\nstderr:\n");
                                msg.push_str(stderr_text.trim());
                            }
                            if !startup_noise.trim().is_empty() {
                                msg.push_str("\nstdout:\n");
                                msg.push_str(startup_noise.trim());
                            }
                            return Err(RebarError::External(msg));
                        }
                        Err(err) => {
                            let stderr_text = self.stderr_snapshot();
                            let mut msg = format!(
                                "Failed reading startup handshake from {} eval worker: {err}",
                                self.language.label()
                            );
                            if !stderr_text.trim().is_empty() {
                                msg.push_str("\nstderr:\n");
                                msg.push_str(stderr_text.trim());
                            }
                            return Err(RebarError::External(msg));
                        }
                    }
                }
            }
        }
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn stderr_snapshot(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    async fn drain_stderr_briefly(&mut self) -> String {
        if let Some(mut task) = self.stderr_task.take() {
            if tokio::time::timeout(Duration::from_millis(200), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
        self.stderr_snapshot()
    }

    async fn crash_error(
        &mut self,
        captured_stdout: &str,
        captured_stderr: &str,
        protocol_noise: &str,
        detail: Option<&str>,
    ) -> RebarError {
        let status = tokio::time::timeout(Duration::from_millis(500), self.child.wait())
            .await
            .ok()
            .and_then(Result::ok);
        let raw_stderr = self.drain_stderr_briefly().await;

        let mut headline = format!("{} eval worker exited unexpectedly", self.language.label());
        if let Some(st) = status {
            headline.push_str(&format!(" ({st})"));
        }
        if let Some(extra) = detail {
            headline.push_str(&format!(": {extra}"));
        } else {
            headline.push('.');
        }

        let mut parts: Vec<String> = Vec::new();
        let out = trim_trailing_newlines(captured_stdout);
        if !out.is_empty() {
            parts.push(out.to_string());
        }
        let err_out = trim_trailing_newlines(captured_stderr);
        if !err_out.is_empty() {
            parts.push(err_out.to_string());
        }
        parts.push(headline);
        if !raw_stderr.trim().is_empty() {
            parts.push(format!("worker stderr:\n{}", raw_stderr.trim()));
        }
        if !protocol_noise.trim().is_empty() {
            parts.push(format!("worker stdout:\n{}", protocol_noise.trim()));
        }
        RebarError::External(parts.join("\n"))
    }

    async fn execute_cell(
        &mut self,
        eval_id: &str,
        timeout: Option<Duration>,
        bridge: &dyn ToolBridge,
        cancel: &CancellationToken,
    ) -> CellExecution {
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut protocol_noise = String::new();

        let cell_cancel = cancel.child_token();
        let mut pending_calls: Vec<PendingToolCall<'_>> = Vec::new();

        let deadline = timeout.map(|dur| tokio::time::Instant::now() + dur);
        let sleep_fut = async move {
            match deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(sleep_fut);

        let (reason, mut stdin_corrupted) = loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    break (InterruptReason::Cancelled, false);
                }
                _ = &mut sleep_fut => {
                    break (InterruptReason::TimedOut(timeout.unwrap_or_default()), false);
                }
                (call_id, call_result) = poll_any_tool_call(&mut pending_calls), if !pending_calls.is_empty() => {
                    let (text, is_error) = match call_result {
                        Ok(res) => (res.plain_text(), res.is_error),
                        Err(err) => (err.to_string(), true),
                    };
                    let reply = HostToWorkerMessage::ToolResult {
                        id: call_id,
                        text,
                        is_error,
                    };
                    let write_res = tokio::select! {
                        _ = cancel.cancelled() => {
                            break (InterruptReason::Cancelled, true);
                        }
                        _ = &mut sleep_fut => {
                            break (InterruptReason::TimedOut(timeout.unwrap_or_default()), true);
                        }
                        res = write_stdin_frame(&mut self.stdin, &reply) => res,
                    };
                    if let Err(err) = write_res {
                        cell_cancel.cancel();
                        pending_calls.clear();
                        let crash = self
                            .crash_error(
                                &stdout,
                                &stderr,
                                &protocol_noise,
                                Some(&format!("failed sending tool_result: {err}")),
                            )
                            .await;
                        return CellExecution::RestartAndReturn(Err(crash));
                    }
                }
                line_res = self.stdout_lines.next_line() => {
                    match line_res {
                        Ok(Some(line)) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            match serde_json::from_str::<WorkerToHostMessage>(trimmed) {
                                Ok(WorkerToHostMessage::Stdout { id, data }) if id == eval_id => {
                                    stdout.push_str(&data);
                                }
                                Ok(WorkerToHostMessage::Stderr { id, data }) if id == eval_id => {
                                    stderr.push_str(&data);
                                }
                                Ok(WorkerToHostMessage::ToolCall {
                                    id: call_id,
                                    eval_id: call_eval_id,
                                    name,
                                    args,
                                }) if call_eval_id == eval_id => {
                                    let call_cancel = cell_cancel.child_token();
                                    pending_calls.push(PendingToolCall {
                                        call_id,
                                        future: start_tool_call(bridge, name, args, call_cancel),
                                    });
                                }
                                Ok(WorkerToHostMessage::Done {
                                    id,
                                    ok,
                                    value,
                                    error,
                                }) if id == eval_id => {
                                    cell_cancel.cancel();
                                    pending_calls.clear();
                                    let rendered = format_eval_output(
                                        &stdout,
                                        &stderr,
                                        value.as_deref(),
                                        error.as_deref(),
                                        ok,
                                    );
                                    let tool_res = if ok {
                                        ToolResult::text(rendered)
                                    } else {
                                        ToolResult::error(rendered)
                                    };
                                    return CellExecution::Complete(Ok(tool_res));
                                }
                                Ok(_) => {}
                                Err(_) => {
                                    if protocol_noise.len() < 4096 {
                                        if !protocol_noise.is_empty() {
                                            protocol_noise.push('\n');
                                        }
                                        protocol_noise.push_str(trimmed);
                                    }
                                }
                            }
                        }
                        Ok(None) => {
                            cell_cancel.cancel();
                            pending_calls.clear();
                            let crash = self
                                .crash_error(&stdout, &stderr, &protocol_noise, None)
                                .await;
                            return CellExecution::RestartAndReturn(Err(crash));
                        }
                        Err(err) => {
                            cell_cancel.cancel();
                            pending_calls.clear();
                            let crash = self
                                .crash_error(
                                    &stdout,
                                    &stderr,
                                    &protocol_noise,
                                    Some(&format!("stdout read error: {err}")),
                                )
                                .await;
                            return CellExecution::RestartAndReturn(Err(crash));
                        }
                    }
                }
            }
        };

        cell_cancel.cancel();
        let interrupted_call_ids: Vec<String> = pending_calls
            .drain(..)
            .map(|pending| pending.call_id)
            .collect();
        let had_interrupted_calls = !interrupted_call_ids.is_empty();

        let signalled = !stdin_corrupted && send_sigint(&self.child);

        if !stdin_corrupted {
            for call_id in interrupted_call_ids {
                let abort_reply = HostToWorkerMessage::ToolResult {
                    id: call_id,
                    text: "Evaluation interrupted.".to_string(),
                    is_error: true,
                };
                match tokio::time::timeout(
                    Duration::from_millis(100),
                    write_stdin_frame(&mut self.stdin, &abort_reply),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) | Err(_) => {
                        stdin_corrupted = true;
                        break;
                    }
                }
            }
        }

        let mut worker_alive = false;
        if !stdin_corrupted && (signalled || had_interrupted_calls) {
            let grace = tokio::time::sleep(INTERRUPT_GRACE);
            tokio::pin!(grace);
            loop {
                tokio::select! {
                    _ = &mut grace => {
                        break;
                    }
                    line_res = self.stdout_lines.next_line() => {
                        match line_res {
                            Ok(Some(line)) => {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                match serde_json::from_str::<WorkerToHostMessage>(trimmed) {
                                    Ok(WorkerToHostMessage::Stdout { id, data }) if id == eval_id => {
                                        stdout.push_str(&data);
                                    }
                                    Ok(WorkerToHostMessage::Stderr { id, data }) if id == eval_id => {
                                        stderr.push_str(&data);
                                    }
                                    Ok(WorkerToHostMessage::ToolCall {
                                        id: call_id,
                                        eval_id: call_eval_id,
                                        ..
                                    }) if call_eval_id == eval_id => {
                                        let abort_reply = HostToWorkerMessage::ToolResult {
                                            id: call_id,
                                            text: "Evaluation interrupted.".to_string(),
                                            is_error: true,
                                        };
                                        match tokio::time::timeout(
                                            Duration::from_millis(100),
                                            write_stdin_frame(&mut self.stdin, &abort_reply),
                                        )
                                        .await
                                        {
                                            Ok(Ok(())) => {}
                                            Ok(Err(_)) | Err(_) => break,
                                        }
                                    }
                                    Ok(WorkerToHostMessage::Done { id, .. }) if id == eval_id => {
                                        worker_alive = true;
                                        break;
                                    }
                                    Ok(_) | Err(_) => {}
                                }
                            }
                            Ok(None) | Err(_) => {
                                break;
                            }
                        }
                    }
                }
            }
        }

        match reason {
            InterruptReason::Cancelled => {
                let res = Err(RebarError::Cancelled("eval cancelled.".to_string()));
                if worker_alive {
                    CellExecution::Complete(res)
                } else {
                    CellExecution::RestartAndReturn(res)
                }
            }
            InterruptReason::TimedOut(dur) => {
                let secs = format_duration_secs(dur);
                let timeout_msg = if worker_alive {
                    format!("Evaluation timed out after {secs}s.")
                } else {
                    format!(
                        "Evaluation timed out after {secs}s (kernel did not respond to SIGINT and was restarted)."
                    )
                };
                let rendered =
                    format_eval_output(&stdout, &stderr, None, Some(&timeout_msg), false);
                let res = Ok(ToolResult::error(rendered));
                if worker_alive {
                    CellExecution::Complete(res)
                } else {
                    CellExecution::RestartAndReturn(res)
                }
            }
        }
    }

    async fn shutdown(mut self) {
        let _ = tokio::time::timeout(
            Duration::from_millis(150),
            write_stdin_frame(&mut self.stdin, &HostToWorkerMessage::Exit),
        )
        .await;
        drop(self.stdin.take());

        match tokio::time::timeout(SHUTDOWN_GRACE, self.child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => {
                let _ = self.child.kill().await;
            }
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }

    async fn force_kill(mut self) {
        drop(self.stdin.take());
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill().await;
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

/// Execute one persistent `eval` cell in the workspace's Python or JS kernel.
pub async fn run_eval(
    manager: &EvalManager,
    cwd: &Path,
    artifacts_dir: &Path,
    args: EvalArgs,
    bridge: &dyn ToolBridge,
    cancel: CancellationToken,
) -> RebarResult<ToolResult> {
    if cancel.is_cancelled() {
        return Err(RebarError::Cancelled("eval cancelled.".to_string()));
    }

    let timeout = resolve_timeout(args.timeout)?;
    let slot = manager.slot(args.language);
    let mut guard = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(RebarError::Cancelled("eval cancelled.".to_string()));
        }
        guard = slot.lock() => guard,
    };

    if cancel.is_cancelled() {
        return Err(RebarError::Cancelled("eval cancelled.".to_string()));
    }

    if args.reset {
        if let Some(old_worker) = guard.take() {
            old_worker.shutdown().await;
        }
    }

    let mut reused = false;
    if let Some(existing) = guard.as_mut() {
        if existing.is_alive() {
            reused = true;
        } else if let Some(dead) = guard.take() {
            dead.force_kill().await;
        }
    }

    if guard.is_none() {
        let worker = WorkerSession::spawn(args.language, cwd, artifacts_dir, &cancel).await?;
        *guard = Some(worker);
    }

    let eval_id = manager.allocate_eval_id();
    let eval_msg = HostToWorkerMessage::Eval {
        id: eval_id.clone(),
        code: args.code,
        cwd: Some(cwd.to_string_lossy().into_owned()),
    };

    let send_res = {
        let worker = guard.as_mut().expect("eval worker initialized");
        write_stdin_frame_cancellable(&mut worker.stdin, &eval_msg, &cancel).await
    };

    match send_res {
        CancellableWrite::Cancelled => {
            if let Some(dead) = guard.take() {
                dead.force_kill().await;
            }
            return Err(RebarError::Cancelled("eval cancelled.".to_string()));
        }
        CancellableWrite::Written(Ok(())) => {}
        CancellableWrite::Written(Err(send_err)) => {
            if reused {
                if let Some(dead) = guard.take() {
                    dead.force_kill().await;
                }
                let fresh =
                    WorkerSession::spawn(args.language, cwd, artifacts_dir, &cancel).await?;
                *guard = Some(fresh);
                let retry_res = {
                    let worker = guard.as_mut().expect("fresh eval worker initialized");
                    write_stdin_frame_cancellable(&mut worker.stdin, &eval_msg, &cancel).await
                };
                match retry_res {
                    CancellableWrite::Cancelled => {
                        if let Some(dead) = guard.take() {
                            dead.force_kill().await;
                        }
                        return Err(RebarError::Cancelled("eval cancelled.".to_string()));
                    }
                    CancellableWrite::Written(Ok(())) => {}
                    CancellableWrite::Written(Err(err)) => {
                        if let Some(dead) = guard.take() {
                            dead.force_kill().await;
                        }
                        return Err(RebarError::External(format!(
                            "Failed sending eval cell to {} worker: {err}",
                            args.language.label()
                        )));
                    }
                }
            } else {
                if let Some(dead) = guard.take() {
                    dead.force_kill().await;
                }
                return Err(RebarError::External(format!(
                    "Failed sending eval cell to {} worker: {send_err}",
                    args.language.label()
                )));
            }
        }
    }

    let outcome = {
        let worker = guard.as_mut().expect("eval worker initialized");
        worker
            .execute_cell(&eval_id, timeout, bridge, &cancel)
            .await
    };

    match outcome {
        CellExecution::Complete(res) => res,
        CellExecution::RestartAndReturn(res) => {
            if let Some(dead) = guard.take() {
                dead.force_kill().await;
            }
            res
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    struct NoopBridge;

    impl ToolBridge for NoopBridge {
        fn call_tool<'a>(
            &'a self,
            name: &'a str,
            _args: Value,
            _cancel: CancellationToken,
        ) -> BridgeFuture<'a> {
            let msg = format!("Unexpected tool call: {name}");
            Box::pin(async move { Err(RebarError::InvalidInput(msg)) })
        }
    }

    struct MockToolBridge {
        calls: AtomicUsize,
    }

    impl MockToolBridge {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }
    }

    impl ToolBridge for MockToolBridge {
        fn call_tool<'a>(
            &'a self,
            name: &'a str,
            args: Value,
            cancel: CancellationToken,
        ) -> BridgeFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::Relaxed);
                match name {
                    "lsp" => Ok(ToolResult::text("usage.ts:2:24 count(41)")),
                    "read" | "snapshot_read" => {
                        if args.get("path").and_then(Value::as_str) == Some("missing.ts") {
                            return Err(RebarError::NotFound("ENOENT: missing.ts".to_string()));
                        }
                        if args.get("path").and_then(Value::as_str) == Some("hang.ts") {
                            cancel.cancelled().await;
                            return Err(RebarError::Cancelled("mock read cancelled".to_string()));
                        }
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        Ok(ToolResult::text("slow-read"))
                    }
                    "ast_grep" => Ok(ToolResult::text("fast-ast")),
                    other => Err(RebarError::InvalidInput(format!(
                        "Unexpected tool: {other}"
                    ))),
                }
            })
        }
    }

    #[test]
    fn ndjson_protocol_roundtrip() {
        let host_msgs = [
            HostToWorkerMessage::Eval {
                id: "e1".into(),
                code: "print(1)".into(),
                cwd: Some("/tmp".into()),
            },
            HostToWorkerMessage::ToolResult {
                id: "c1".into(),
                text: "usage.ts".into(),
                is_error: false,
            },
            HostToWorkerMessage::Exit,
        ];
        assert_eq!(
            serde_json::to_value(&host_msgs[0]).unwrap(),
            json!({"type": "eval", "id": "e1", "code": "print(1)", "cwd": "/tmp"})
        );
        assert_eq!(
            serde_json::to_value(&host_msgs[1]).unwrap(),
            json!({"type": "tool_result", "id": "c1", "text": "usage.ts", "isError": false})
        );
        assert_eq!(
            serde_json::to_value(&host_msgs[2]).unwrap(),
            json!({"type": "exit"})
        );

        let worker_samples = [
            (json!({"type": "ready"}), WorkerToHostMessage::Ready),
            (
                json!({"type": "stdout", "id": "e1", "data": "832\n"}),
                WorkerToHostMessage::Stdout {
                    id: "e1".into(),
                    data: "832\n".into(),
                },
            ),
            (
                json!({"type": "stderr", "id": "e1", "data": "warn\n"}),
                WorkerToHostMessage::Stderr {
                    id: "e1".into(),
                    data: "warn\n".into(),
                },
            ),
            (
                json!({"type": "tool_call", "id": "c1", "evalId": "e1", "name": "lsp", "args": {"action": "references"}}),
                WorkerToHostMessage::ToolCall {
                    id: "c1".into(),
                    eval_id: "e1".into(),
                    name: "lsp".into(),
                    args: json!({"action": "references"}),
                },
            ),
            (
                json!({"type": "done", "id": "e1", "ok": true, "value": "832"}),
                WorkerToHostMessage::Done {
                    id: "e1".into(),
                    ok: true,
                    value: Some("832".into()),
                    error: None,
                },
            ),
        ];

        for (raw, expected) in worker_samples {
            let parsed: WorkerToHostMessage = serde_json::from_value(raw).unwrap();
            assert_eq!(parsed, expected);
        }
    }

    #[test]
    fn output_formatting_and_timeout_validation() {
        assert_eq!(format_eval_output("", "", None, None, true), "");
        assert_eq!(format_eval_output("832\n", "", None, None, true), "832");
        assert_eq!(format_eval_output("", "", Some("42"), None, true), "42");
        assert_eq!(
            format_eval_output("hello\n", "", Some("42"), None, true),
            "hello\n42"
        );
        assert_eq!(
            format_eval_output("out\n", "warn\n", None, Some("boom"), false),
            "out\nwarn\nboom"
        );
        assert_eq!(
            format_eval_output("", "", None, None, false),
            "Evaluation failed."
        );

        assert_eq!(resolve_timeout(None).unwrap(), None);
        assert_eq!(resolve_timeout(Some(0.0)).unwrap(), None);
        assert_eq!(
            resolve_timeout(Some(0.25)).unwrap(),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            resolve_timeout(Some(0.0001)).unwrap(),
            Some(Duration::from_millis(10))
        );
        assert!(resolve_timeout(Some(-1.0)).is_err());
        assert!(resolve_timeout(Some(f64::NAN)).is_err());
        assert!(resolve_timeout(Some(f64::INFINITY)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn discover_runtime_prefers_workspace_venv() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let make_exec = |rel: &str| {
            let p = dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };

        let venv_py3 = make_exec(".venv/bin/python3");
        let venv_py = make_exec(".venv/bin/python");
        let alt_venv_py3 = make_exec("venv/bin/python3");

        assert_eq!(
            discover_runtime(EvalLanguage::Py, dir.path()).unwrap(),
            venv_py3
        );
        std::fs::remove_file(&venv_py3).unwrap();
        assert_eq!(
            discover_runtime(EvalLanguage::Py, dir.path()).unwrap(),
            venv_py
        );
        std::fs::remove_file(&venv_py).unwrap();
        assert_eq!(
            discover_runtime(EvalLanguage::Py, dir.path()).unwrap(),
            alt_venv_py3
        );
    }

    struct TestCell<'a> {
        manager: &'a EvalManager,
        cwd: &'a Path,
        artifacts_dir: &'a Path,
        bridge: &'a dyn ToolBridge,
    }

    impl TestCell<'_> {
        async fn eval(
            &self,
            language: EvalLanguage,
            code: &str,
            reset: bool,
            timeout: Option<f64>,
        ) -> RebarResult<ToolResult> {
            run_eval(
                self.manager,
                self.cwd,
                self.artifacts_dir,
                EvalArgs {
                    language,
                    code: code.to_string(),
                    reset,
                    timeout,
                },
                self.bridge,
                CancellationToken::new(),
            )
            .await
        }
    }

    #[tokio::test]
    async fn py_and_js_persistence_isolation_and_independent_reset() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let art1 = tempfile::tempdir().unwrap();
        let art2 = tempfile::tempdir().unwrap();
        let has_py = discover_runtime(EvalLanguage::Py, cwd_dir.path()).is_ok();
        let has_js = discover_runtime(EvalLanguage::Js, cwd_dir.path()).is_ok();

        let m1 = EvalManager::new();
        let m2 = EvalManager::new();
        let bridge = NoopBridge;
        let c1 = TestCell {
            manager: &m1,
            cwd: cwd_dir.path(),
            artifacts_dir: art1.path(),
            bridge: &bridge,
        };
        let c2 = TestCell {
            manager: &m2,
            cwd: cwd_dir.path(),
            artifacts_dir: art2.path(),
            bridge: &bridge,
        };

        if has_py {
            let init = c1
                .eval(EvalLanguage::Py, "probe_py = 831", false, None)
                .await
                .unwrap();
            assert!(!init.is_error);
            assert_eq!(init.plain_text(), "");
            assert!(art1.path().join("runner.py").is_file());

            let out = c1
                .eval(EvalLanguage::Py, "print(probe_py + 1)", false, None)
                .await
                .unwrap();
            assert!(!out.is_error);
            assert_eq!(out.plain_text(), "832");

            let isolated = c2
                .eval(
                    EvalLanguage::Py,
                    "print('probe_py' in globals())",
                    false,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(isolated.plain_text(), "False");

            let expr = c1
                .eval(EvalLanguage::Py, "21 * 2", false, None)
                .await
                .unwrap();
            assert!(!expr.is_error);
            assert_eq!(expr.plain_text(), "42");

            let err_cell = c1
                .eval(EvalLanguage::Py, "1 / 0", false, None)
                .await
                .unwrap();
            assert!(err_cell.is_error);
            assert!(err_cell.plain_text().contains("ZeroDivisionError"));
        }

        if has_js {
            let init = c1
                .eval(
                    EvalLanguage::Js,
                    "let probeJs = { count: 51 };",
                    false,
                    None,
                )
                .await
                .unwrap();
            assert!(!init.is_error);
            assert_eq!(init.plain_text(), "");
            assert!(art1.path().join("runner.js").is_file());

            let out = c1
                .eval(EvalLanguage::Js, "print(++probeJs.count)", false, None)
                .await
                .unwrap();
            assert!(!out.is_error);
            assert_eq!(out.plain_text(), "52");

            let isolated = c2
                .eval(EvalLanguage::Js, "print(typeof probeJs)", false, None)
                .await
                .unwrap();
            assert_eq!(isolated.plain_text(), "undefined");
        }

        if has_py && has_js {
            // Resetting Python must NOT affect JS state.
            let py_reset = c1
                .eval(
                    EvalLanguage::Py,
                    "print('probe_py' in globals())",
                    true,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(py_reset.plain_text(), "False");

            let js_still_intact = c1
                .eval(EvalLanguage::Js, "print(probeJs.count)", false, None)
                .await
                .unwrap();
            assert_eq!(js_still_intact.plain_text(), "52");
        }

        m1.dispose().await;
        m2.dispose().await;
    }

    #[tokio::test]
    async fn bidirectional_mock_tool_bridge_and_concurrent_calls() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let art_dir = tempfile::tempdir().unwrap();
        let manager = EvalManager::new();
        let bridge = MockToolBridge::new();
        let cell = TestCell {
            manager: &manager,
            cwd: cwd_dir.path(),
            artifacts_dir: art_dir.path(),
            bridge: &bridge,
        };

        if discover_runtime(EvalLanguage::Py, cwd_dir.path()).is_ok() {
            let py_res = cell
                .eval(
                    EvalLanguage::Py,
                    r#"
import asyncio
lsp_res = await tool.lsp({"action": "references", "file": "source.ts", "line": 1, "symbol": "count"})
miss = await tool.read(path="missing.ts")
a, b = await asyncio.gather(
    tool.snapshot_read({"path": "a.ts"}),
    tool.ast_grep({"lang": "typescript", "pat": "count($X)"}),
)
print("usage.ts" in lsp_res.text, miss.is_error, a.text + "|" + b.text)
"#,
                    false,
                    None,
                )
                .await
                .unwrap();
            assert!(!py_res.is_error, "py error: {}", py_res.plain_text());
            assert_eq!(py_res.plain_text(), "True True slow-read|fast-ast");
        }

        if discover_runtime(EvalLanguage::Js, cwd_dir.path()).is_ok() {
            let js_bridge_check = cell
                .eval(
                    EvalLanguage::Js,
                    r#"print((await tool.lsp({"action":"references","file":"source.ts","line":1,"symbol":"count"})).text.includes('usage.ts'))"#,
                    false,
                    None,
                )
                .await
                .unwrap();
            assert!(
                !js_bridge_check.is_error,
                "js error: {}",
                js_bridge_check.plain_text()
            );
            assert_eq!(js_bridge_check.plain_text(), "true");

            let js_concurrent = cell
                .eval(
                    EvalLanguage::Js,
                    r#"
const miss = await tool.read({ path: 'missing.ts' });
const [a, b] = await Promise.all([
  tool.snapshot_read({ path: 'a.ts' }),
  tool.ast_grep({ lang: 'typescript', pat: 'count($X)' }),
]);
print(miss.isError, a.text + '|' + b.text);
"#,
                    false,
                    None,
                )
                .await
                .unwrap();
            assert!(
                !js_concurrent.is_error,
                "js error: {}",
                js_concurrent.plain_text()
            );
            assert_eq!(js_concurrent.plain_text(), "true slow-read|fast-ast");
        }

        if discover_runtime(EvalLanguage::Py, cwd_dir.path()).is_ok() {
            // Timing out during an active bridged tool call acknowledges the interrupted
            // call_id, cancels the bridge future, and keeps the worker alive.
            cell.eval(EvalLanguage::Py, "keep_bridge = 55", false, None)
                .await
                .unwrap();
            let timed_out_bridge = cell
                .eval(
                    EvalLanguage::Py,
                    r#"await tool.snapshot_read({"path": "hang.ts"})"#,
                    false,
                    Some(0.25),
                )
                .await
                .unwrap();
            assert!(timed_out_bridge.is_error);
            assert!(timed_out_bridge.plain_text().contains("timed out"));

            let still_alive = cell
                .eval(EvalLanguage::Py, "print(keep_bridge + 1)", false, None)
                .await
                .unwrap();
            assert!(!still_alive.is_error);
            assert_eq!(still_alive.plain_text(), "56");
        }

        if discover_runtime(EvalLanguage::Py, cwd_dir.path()).is_ok()
            || discover_runtime(EvalLanguage::Js, cwd_dir.path()).is_ok()
        {
            assert!(bridge.call_count() >= 4);
        }

        manager.dispose().await;
    }

    #[tokio::test]
    async fn timeout_interrupt_recovery_crash_respawn_and_cancel() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let art_dir = tempfile::tempdir().unwrap();
        let manager = EvalManager::new();
        let bridge = NoopBridge;
        let cell = TestCell {
            manager: &manager,
            cwd: cwd_dir.path(),
            artifacts_dir: art_dir.path(),
            bridge: &bridge,
        };

        // Pre-cancelled token returns Cancelled immediately.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let cancel_err = run_eval(
            &manager,
            cwd_dir.path(),
            art_dir.path(),
            EvalArgs {
                language: EvalLanguage::Py,
                code: "print(1)".to_string(),
                reset: false,
                timeout: None,
            },
            &bridge,
            cancelled,
        )
        .await
        .unwrap_err();
        assert!(matches!(cancel_err, RebarError::Cancelled(_)));

        if discover_runtime(EvalLanguage::Py, cwd_dir.path()).is_ok() {
            cell.eval(EvalLanguage::Py, "keep_py = 123", false, None)
                .await
                .unwrap();

            let timed_out = cell
                .eval(
                    EvalLanguage::Py,
                    "import time; time.sleep(10)",
                    false,
                    Some(0.25),
                )
                .await
                .unwrap();
            assert!(timed_out.is_error);
            assert!(timed_out.plain_text().contains("timed out"));

            // SIGINT left worker alive with state intact.
            let survived = cell
                .eval(EvalLanguage::Py, "print(keep_py + 1)", false, None)
                .await
                .unwrap();
            assert!(!survived.is_error);
            assert_eq!(survived.plain_text(), "124");

            // Hard crash triggers clean respawn on next call.
            let crashed = cell
                .eval(EvalLanguage::Py, "import os; os._exit(1)", false, None)
                .await;
            assert!(matches!(crashed, Err(RebarError::External(_))));

            let respawned = cell
                .eval(EvalLanguage::Py, "print(2 + 2)", false, None)
                .await
                .unwrap();
            assert!(!respawned.is_error);
            assert_eq!(respawned.plain_text(), "4");
        }

        if discover_runtime(EvalLanguage::Js, cwd_dir.path()).is_ok() {
            cell.eval(EvalLanguage::Js, "let keepJs = 77;", false, None)
                .await
                .unwrap();

            let timed_out = cell
                .eval(
                    EvalLanguage::Js,
                    "await new Promise(() => {});",
                    false,
                    Some(0.25),
                )
                .await
                .unwrap();
            assert!(timed_out.is_error);
            assert!(timed_out.plain_text().contains("timed out"));

            let survived = cell
                .eval(EvalLanguage::Js, "print(keepJs + 1)", false, None)
                .await
                .unwrap();
            assert!(!survived.is_error);
            assert_eq!(survived.plain_text(), "78");
        }

        manager.dispose().await;
    }

    #[tokio::test]
    async fn python_worker_sets_utf8_env_and_handles_non_ascii_output() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let art_dir = tempfile::tempdir().unwrap();
        if discover_runtime(EvalLanguage::Py, cwd_dir.path()).is_err() {
            return;
        }

        let manager = EvalManager::new();
        let bridge = NoopBridge;
        let cell = TestCell {
            manager: &manager,
            cwd: cwd_dir.path(),
            artifacts_dir: art_dir.path(),
            bridge: &bridge,
        };

        let env_check = cell
            .eval(
                EvalLanguage::Py,
                r#"
import os
print(os.environ.get("PYTHONUTF8"), os.environ.get("PYTHONIOENCODING"))
"#,
                false,
                None,
            )
            .await
            .unwrap();
        assert!(!env_check.is_error, "py error: {}", env_check.plain_text());
        assert_eq!(env_check.plain_text(), "1 utf-8");

        let utf8_check = cell
            .eval(
                EvalLanguage::Py,
                r#"
import sys
print("café 日本語 🦀")
_ = sys.stdout.buffer.write("αβγ—δ\n".encode("utf-8"))
"#,
                false,
                None,
            )
            .await
            .unwrap();
        assert!(
            !utf8_check.is_error,
            "py error: {}",
            utf8_check.plain_text()
        );
        assert_eq!(utf8_check.plain_text(), "café 日本語 🦀\nαβγ—δ");

        manager.dispose().await;
    }
}
