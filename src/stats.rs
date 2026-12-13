//! Local personal usage ledger, `rebar stats` reporting, and optional OTLP/HTTP JSON trace export.
//!
//! All telemetry stays strictly local by default (appended as NDJSON to a single unified
//! `usage.jsonl` ledger, storing zero file contents, code, or full directory paths).
//! Optional OTLP/HTTP JSON trace export remains completely dormant unless
//! `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` or `OTEL_EXPORTER_OTLP_ENDPOINT` is configured.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::{Host, Url};
use uuid::Uuid;

use crate::types::{RebarError, RebarResult};

/// Full catalog of built-in MCP tools tracked by `rebar stats`.
pub const CATALOG_TOOLS: &[&str] = &[
    "open_workspace",
    "close_workspace",
    "lsp",
    "lsp_rename",
    "ast_grep",
    "ast_edit",
    "eval",
    "result_read",
    "snapshot_read",
    "block_edit",
    "undo",
];

const OTLP_EXPORT_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_OTLP_SERVICE_NAME: &str = "rebar";

/// Current Unix timestamp in whole seconds (returns `0` if the system clock precedes the epoch).
pub fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Short, privacy-safe classification label for a [`RebarError`].
pub fn error_kind_label(err: &RebarError) -> &'static str {
    match err {
        RebarError::InvalidInput(_) => "InvalidInput",
        RebarError::NotFound(_) => "NotFound",
        RebarError::StaleSnapshot(_) => "StaleSnapshot",
        RebarError::Cancelled(_) => "Cancelled",
        RebarError::Unavailable(_) => "Unavailable",
        RebarError::External(_) => "External",
        RebarError::Io(_) => "Io",
        RebarError::Json(_) => "Json",
        RebarError::Internal(_) => "Internal",
    }
}

fn is_stats_disabled(value: &str) -> bool {
    let normalized = value.trim();
    normalized.eq_ignore_ascii_case("0")
        || normalized.eq_ignore_ascii_case("false")
        || normalized.eq_ignore_ascii_case("off")
        || normalized.eq_ignore_ascii_case("no")
}

fn platform_default_stats_path() -> Option<PathBuf> {
    dirs::data_local_dir()
        .map(|d| d.join("rebar").join("usage.jsonl"))
        .or_else(|| {
            dirs::home_dir().map(|h| {
                h.join(".local")
                    .join("share")
                    .join("rebar")
                    .join("usage.jsonl")
            })
        })
}

fn non_empty_os_path(value: Option<&OsStr>) -> Option<PathBuf> {
    let raw = value?;
    if raw.is_empty() || raw.to_str().is_some_and(|text| text.trim().is_empty()) {
        return None;
    }
    Some(PathBuf::from(raw))
}

fn resolve_stats_path_with(
    stats_env: Option<&str>,
    file_env: Option<&OsStr>,
    default_path: Option<PathBuf>,
) -> Option<PathBuf> {
    if stats_env.is_some_and(is_stats_disabled) {
        return None;
    }
    non_empty_os_path(file_env).or(default_path)
}

/// Resolve the unified local ledger path for display/reporting even when `REBAR_STATS=0`.
///
/// Honors `REBAR_STATS_FILE` when set and non-empty; otherwise falls back to
/// `<data_local_dir>/rebar/usage.jsonl` (or `~/.local/share/rebar/usage.jsonl`).
pub fn default_stats_file_path() -> Option<PathBuf> {
    let file_env = std::env::var_os("REBAR_STATS_FILE");
    non_empty_os_path(file_env.as_deref()).or_else(platform_default_stats_path)
}

/// Resolve the active local ledger path for recording, returning `None` when disabled via
/// `REBAR_STATS` (`0`, `false`, `off`, or `no`, case-insensitive).
pub fn resolve_stats_path() -> Option<PathBuf> {
    let stats_env = std::env::var("REBAR_STATS").ok();
    let file_env = std::env::var_os("REBAR_STATS_FILE");
    resolve_stats_path_with(
        stats_env.as_deref(),
        file_env.as_deref(),
        platform_default_stats_path(),
    )
}

/// Extract only the terminal directory basename from a workspace path, never full paths.
pub fn workspace_basename(path: &Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
}

/// Single recorded MCP tool invocation (zero code, arguments, or full paths).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageEvent {
    pub ts: u64,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_action: Option<String>,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    /// Local outcome independent of MCP transport success. Never includes document text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    pub duration_ms: u64,
    pub bytes_out: usize,
    #[serde(default)]
    pub truncated: bool,
}

/// Classify a privacy-safe sub-action label for an MCP tool call without logging user code.
pub fn extract_sub_action(tool: &str, args: &Value) -> Option<String> {
    match tool {
        "lsp" => args
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        "eval" => {
            let lang = args
                .get("language")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            if args.get("reset").and_then(Value::as_bool) == Some(true) {
                Some(format!("{lang}:reset"))
            } else {
                Some(lang.to_string())
            }
        }
        "ast_edit" | "lsp_rename" => {
            if args.get("apply").and_then(Value::as_bool) == Some(true) {
                Some("apply".to_string())
            } else {
                Some("preview".to_string())
            }
        }
        "undo" => {
            if args.get("list").and_then(Value::as_bool) == Some(true) {
                Some("list".to_string())
            } else if args.get("dry_run").and_then(Value::as_bool) == Some(true) {
                Some("dry_run".to_string())
            } else {
                Some("apply".to_string())
            }
        }
        "snapshot_read" => {
            let has_root = match args.get("root") {
                None | Some(Value::Null) => false,
                Some(Value::String(s)) => !s.trim().is_empty(),
                Some(_) => true,
            };
            if has_root {
                Some("cold".to_string())
            } else {
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                if path.contains(":outline") {
                    Some("outline".to_string())
                } else if path.contains(":raw") {
                    Some("raw".to_string())
                } else if path.contains(":full") {
                    Some("full".to_string())
                } else {
                    Some("tagged".to_string())
                }
            }
        }
        "block_edit" => {
            if args.get("diagnostics").and_then(Value::as_bool) == Some(true) {
                Some("with_diagnostics".to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Optional OTLP/HTTP JSON trace exporter configuration parsed from standard `OTEL_*` variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtlpConfig {
    pub endpoint: String,
    pub headers: Vec<(String, String)>,
    pub service_name: String,
    pub service_version: String,
}

impl OtlpConfig {
    /// Load OTLP trace export configuration from environment variables.
    ///
    /// Returns `None` when neither `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` nor
    /// `OTEL_EXPORTER_OTLP_ENDPOINT` is set to a valid `http://` or `https://` URL.
    pub fn from_env() -> Option<Self> {
        let traces_ep = std::env::var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").ok();
        let base_ep = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").ok();
        let headers_raw = std::env::var("OTEL_EXPORTER_OTLP_HEADERS").ok();
        let service_name = std::env::var("OTEL_SERVICE_NAME").ok();

        Self::from_env_values(
            traces_ep.as_deref(),
            base_ep.as_deref(),
            headers_raw.as_deref(),
            service_name.as_deref(),
            env!("CARGO_PKG_VERSION"),
        )
    }

    fn from_env_values(
        traces_endpoint: Option<&str>,
        base_endpoint: Option<&str>,
        headers_raw: Option<&str>,
        service_name: Option<&str>,
        service_version: &str,
    ) -> Option<Self> {
        let endpoint = resolve_otlp_endpoint_with(traces_endpoint, base_endpoint)?;
        let headers = headers_raw.map(parse_otlp_headers).unwrap_or_default();
        let service_name = service_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_OTLP_SERVICE_NAME)
            .to_string();

        Some(Self {
            endpoint,
            headers,
            service_name,
            service_version: service_version.to_string(),
        })
    }
}

fn is_supported_http_scheme(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && url.host().is_some()
}

fn resolve_otlp_endpoint_with(
    traces_endpoint: Option<&str>,
    base_endpoint: Option<&str>,
) -> Option<String> {
    if let Some(raw) = traces_endpoint.map(str::trim).filter(|s| !s.is_empty()) {
        let url = Url::parse(raw).ok()?;
        return is_supported_http_scheme(&url).then(|| url.into());
    }

    let raw = base_endpoint.map(str::trim).filter(|s| !s.is_empty())?;
    let mut url = Url::parse(raw).ok()?;
    if !is_supported_http_scheme(&url) {
        return None;
    }

    let trimmed_path = url.path().trim_end_matches('/');
    let next_path = if trimmed_path.ends_with("/v1/traces") {
        trimmed_path.to_string()
    } else {
        format!("{trimmed_path}/v1/traces")
    };
    url.set_path(&next_path);
    Some(url.into())
}

fn from_hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        let decoded = if bytes[idx] == b'%' && idx + 2 < bytes.len() {
            from_hex_digit(bytes[idx + 1])
                .zip(from_hex_digit(bytes[idx + 2]))
                .map(|(hi, lo)| (hi << 4) | lo)
        } else {
            None
        };
        if let Some(byte) = decoded {
            out.push(byte);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_valid_http_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_graphic()
                && !matches!(
                    b,
                    b'(' | b')'
                        | b'<'
                        | b'>'
                        | b'@'
                        | b','
                        | b';'
                        | b':'
                        | b'\\'
                        | b'"'
                        | b'/'
                        | b'['
                        | b']'
                        | b'?'
                        | b'='
                        | b'{'
                        | b'}'
                )
        })
}

fn is_safe_http_header(name: &str, value: &str) -> bool {
    is_valid_http_header_name(name) && !value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

/// Parse `OTEL_EXPORTER_OTLP_HEADERS` (`key=value,key2=value2`) with RFC 3986 percent-decoding on values.
pub fn parse_otlp_headers(raw: &str) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        let Some((raw_key, raw_val)) = trimmed.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let value = percent_decode(raw_val.trim());
        if is_safe_http_header(key, &value) {
            headers.push((key.to_string(), value));
        }
    }
    headers
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn derive_trace_id(session_id: &str) -> String {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return Uuid::new_v4().simple().to_string();
    }
    if let Some(uuid) = Uuid::parse_str(trimmed).ok().filter(|u| !u.is_nil()) {
        return uuid.simple().to_string();
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    let slice = &digest[..16];
    if slice.iter().any(|&b| b != 0) {
        return hex_encode(slice);
    }
    Uuid::new_v4().simple().to_string()
}

fn generate_span_id() -> String {
    let uuid = Uuid::new_v4();
    hex_encode(&uuid.as_bytes()[..8])
}

/// Validated W3C Trace Context identifiers extracted from a `traceparent` header or MCP `_meta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: String,
    pub parent_span_id: String,
}

/// Parse and validate a W3C Trace Context `traceparent` string
/// (`<2-hex-ver>-<32-hex-trace-id>-<16-hex-parent-id>-<2-hex-flags>`).
///
/// Rejects invalid lengths, non-hex characters, version `"ff"`, and all-zero `trace_id` or
/// `parent_span_id`, returning lowercased hex identifiers on success.
#[must_use]
pub fn parse_traceparent(raw: &str) -> Option<TraceContext> {
    let trimmed = raw.trim();
    let mut parts = trimmed.split('-');
    let version = parts.next()?;
    let trace_id = parts.next()?;
    let parent_id = parts.next()?;
    let flags = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    if version.len() != 2
        || !version.bytes().all(|b| b.is_ascii_hexdigit())
        || version.eq_ignore_ascii_case("ff")
    {
        return None;
    }
    if trace_id.len() != 32
        || !trace_id.bytes().all(|b| b.is_ascii_hexdigit())
        || trace_id.bytes().all(|b| b == b'0')
    {
        return None;
    }
    if parent_id.len() != 16
        || !parent_id.bytes().all(|b| b.is_ascii_hexdigit())
        || parent_id.bytes().all(|b| b == b'0')
    {
        return None;
    }
    if flags.len() != 2 || !flags.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    Some(TraceContext {
        trace_id: trace_id.to_ascii_lowercase(),
        parent_span_id: parent_id.to_ascii_lowercase(),
    })
}

/// Build a standard OTLP/HTTP JSON `ExportTraceServiceRequest` (`resourceSpans`) payload
/// representing one recorded [`UsageEvent`].
pub fn build_otlp_trace_payload(
    service_name: &str,
    service_version: &str,
    event: &UsageEvent,
) -> Value {
    build_otlp_trace_payload_with_trace(service_name, service_version, event, None)
}

/// Build an OTLP/HTTP JSON `ExportTraceServiceRequest` payload with optional W3C [`TraceContext`]
/// propagation (`traceId` and `parentSpanId`).
pub fn build_otlp_trace_payload_with_trace(
    service_name: &str,
    service_version: &str,
    event: &UsageEvent,
    trace: Option<&TraceContext>,
) -> Value {
    let trace_id = trace
        .map(|ctx| ctx.trace_id.clone())
        .unwrap_or_else(|| derive_trace_id(&event.session_id));
    let span_id = generate_span_id();
    let start_ns = u128::from(event.ts).saturating_mul(1_000_000_000);
    let end_ns = start_ns.saturating_add(u128::from(event.duration_ms).saturating_mul(1_000_000));

    let mut attributes = Vec::with_capacity(8);
    attributes.push(json!({
        "key": "mcp.tool.name",
        "value": { "stringValue": event.tool }
    }));
    if let Some(sub_action) = event.sub_action.as_deref().filter(|s| !s.is_empty()) {
        attributes.push(json!({
            "key": "mcp.tool.sub_action",
            "value": { "stringValue": sub_action }
        }));
    }
    if let Some(client_name) = event.client_name.as_deref().filter(|s| !s.is_empty()) {
        attributes.push(json!({
            "key": "mcp.client.name",
            "value": { "stringValue": client_name }
        }));
    }
    if let Some(client_version) = event.client_version.as_deref().filter(|s| !s.is_empty()) {
        attributes.push(json!({
            "key": "mcp.client.version",
            "value": { "stringValue": client_version }
        }));
    }
    if let Some(workspace) = event.workspace.as_deref().filter(|s| !s.is_empty()) {
        attributes.push(json!({
            "key": "mcp.workspace",
            "value": { "stringValue": workspace }
        }));
    }
    attributes.push(json!({
        "key": "mcp.bytes_out",
        "value": { "intValue": event.bytes_out.to_string() }
    }));
    attributes.push(json!({
        "key": "mcp.truncated",
        "value": { "boolValue": event.truncated }
    }));
    if let Some(error_kind) = event.error_kind.as_deref().filter(|s| !s.is_empty()) {
        attributes.push(json!({
            "key": "error.type",
            "value": { "stringValue": error_kind }
        }));
    }

    let status = if event.ok {
        json!({ "code": 1 })
    } else if let Some(error_kind) = event.error_kind.as_deref().filter(|s| !s.is_empty()) {
        json!({ "code": 2, "message": error_kind })
    } else {
        json!({ "code": 2 })
    };

    let mut span = Map::new();
    span.insert("traceId".to_string(), json!(trace_id));
    span.insert("spanId".to_string(), json!(span_id));
    if let Some(ctx) = trace {
        span.insert("parentSpanId".to_string(), json!(ctx.parent_span_id));
    }
    span.insert(
        "name".to_string(),
        json!(format!("mcp.tool.{}", event.tool)),
    );
    span.insert("kind".to_string(), json!(2));
    span.insert("startTimeUnixNano".to_string(), json!(start_ns.to_string()));
    span.insert("endTimeUnixNano".to_string(), json!(end_ns.to_string()));
    span.insert("attributes".to_string(), Value::Array(attributes));
    span.insert("status".to_string(), status);

    json!({
        "resourceSpans": [
            {
                "resource": {
                    "attributes": [
                        {
                            "key": "service.name",
                            "value": { "stringValue": service_name }
                        },
                        {
                            "key": "service.version",
                            "value": { "stringValue": service_version }
                        }
                    ]
                },
                "scopeSpans": [
                    {
                        "scope": {
                            "name": DEFAULT_OTLP_SERVICE_NAME,
                            "version": service_version
                        },
                        "spans": [Value::Object(span)]
                    }
                ]
            }
        ]
    })
}

/// Thread-safe, best-effort NDJSON usage recorder with optional dormant OTLP/HTTP JSON export.
#[derive(Debug)]
pub struct StatsRecorder {
    path: Option<PathBuf>,
    write_lock: Mutex<bool>,
    otlp: Option<OtlpConfig>,
}

impl StatsRecorder {
    /// Construct a recorder configured from environment variables (`REBAR_STATS`,
    /// `REBAR_STATS_FILE`, and optional `OTEL_EXPORTER_OTLP_*`).
    pub fn from_env() -> Self {
        Self {
            path: resolve_stats_path(),
            write_lock: Mutex::new(false),
            otlp: OtlpConfig::from_env(),
        }
    }

    /// Construct a purely local recorder writing to `path` (or disabled when `None`),
    /// with OTLP export disabled.
    pub fn with_path(path: Option<PathBuf>) -> Self {
        Self {
            path,
            write_lock: Mutex::new(false),
            otlp: None,
        }
    }

    /// Construct a recorder with explicit local ledger path and optional OTLP configuration.
    pub fn with_path_and_otlp(path: Option<PathBuf>, otlp: Option<OtlpConfig>) -> Self {
        Self {
            path,
            write_lock: Mutex::new(false),
            otlp,
        }
    }

    /// Return the configured local ledger path, if local recording is enabled.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Return the active OTLP configuration, if configured.
    pub fn otlp_config(&self) -> Option<&OtlpConfig> {
        self.otlp.as_ref()
    }

    /// Append one [`UsageEvent`] as a single NDJSON line to the local ledger.
    ///
    /// Best-effort: lazily creates parent directories once, serializes writes under an internal
    /// mutex so concurrent tool calls never interleave partial lines, and silently ignores any
    /// I/O or serialization errors so MCP tool calls are never disrupted.
    pub fn record(&self, event: &UsageEvent) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let Ok(mut line) = serde_json::to_string(event) else {
            return;
        };
        line.push('\n');

        let mut dir_ready = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !*dir_ready {
            if !ensure_parent_dir(path) {
                return;
            }
            *dir_ready = true;
        }

        let mut file = match OpenOptions::new().create(true).append(true).open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                // Retry once in case the parent directory was removed externally.
                if !ensure_parent_dir(path) {
                    *dir_ready = false;
                    return;
                }
                match OpenOptions::new().create(true).append(true).open(path) {
                    Ok(file) => file,
                    Err(_) => {
                        *dir_ready = false;
                        return;
                    }
                }
            }
            Err(_) => {
                *dir_ready = false;
                return;
            }
        };

        let _ = file.write_all(line.as_bytes());
    }

    /// Record locally (when enabled) and, if OTLP trace export is configured and a Tokio
    /// runtime handle is active, spawn a detached fire-and-forget export task with a 2-second
    /// timeout. All transport errors are silently ignored.
    pub fn record_with_otlp(&self, event: UsageEvent) {
        self.record_with_otlp_trace(event, None);
    }

    /// Record locally (when enabled) and, if OTLP trace export is configured and a Tokio
    /// runtime handle is active, spawn a detached fire-and-forget export task carrying an
    /// optional W3C [`TraceContext`] (`traceId` and `parentSpanId`).
    pub fn record_with_otlp_trace(&self, event: UsageEvent, trace: Option<TraceContext>) {
        self.record(&event);

        let Some(otlp) = self.otlp.clone() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };

        handle.spawn(async move {
            let _ = tokio::time::timeout(OTLP_EXPORT_TIMEOUT, send_otlp_event(otlp, event, trace))
                .await;
        });
    }
}

fn ensure_parent_dir(path: &Path) -> bool {
    match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => fs::create_dir_all(parent).is_ok(),
        None => true,
    }
}

async fn send_otlp_event(config: OtlpConfig, event: UsageEvent, trace: Option<TraceContext>) {
    let payload = build_otlp_trace_payload_with_trace(
        &config.service_name,
        &config.service_version,
        &event,
        trace.as_ref(),
    );
    let Ok(body) = serde_json::to_vec(&payload) else {
        return;
    };
    let Ok(url) = Url::parse(&config.endpoint) else {
        return;
    };

    match url.scheme() {
        "http" => {
            let headers = config.headers;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = send_otlp_http_blocking(&url, &headers, &body, OTLP_EXPORT_TIMEOUT);
            })
            .await;
        }
        "https" => {
            let _ = send_otlp_https_curl(&config.endpoint, &config.headers, &body).await;
        }
        _ => {}
    }
}

fn send_otlp_http_blocking(
    url: &Url,
    headers: &[(String, String)],
    body: &[u8],
    timeout: Duration,
) -> io::Result<()> {
    let host_str = url
        .host_str()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "OTLP URL missing host"))?;
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs: Vec<SocketAddr> = match url.host() {
        Some(Host::Ipv4(ip)) => vec![SocketAddr::new(IpAddr::V4(ip), port)],
        Some(Host::Ipv6(ip)) => vec![SocketAddr::new(IpAddr::V6(ip), port)],
        Some(Host::Domain(domain)) => (domain, port).to_socket_addrs()?.collect(),
        None => {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "OTLP URL missing host",
            ));
        }
    };

    let mut stream = None;
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(connected) => {
                stream = Some(connected);
                break;
            }
            Err(err) => last_err = Some(err),
        }
    }
    let mut stream = match stream {
        Some(connected) => connected,
        None => {
            return Err(last_err.unwrap_or_else(|| {
                io::Error::new(ErrorKind::AddrNotAvailable, "no resolved OTLP addresses")
            }));
        }
    };

    let _ = stream.set_write_timeout(Some(timeout));
    let _ = stream.set_read_timeout(Some(timeout));

    let request_target = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    let host_header = match url.port() {
        Some(explicit_port) => format!("{host_str}:{explicit_port}"),
        None => host_str.to_string(),
    };

    let mut request = Vec::with_capacity(256 + body.len());
    let _ = write!(
        request,
        "POST {request_target} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (key, value) in headers {
        if is_safe_http_header(key, value)
            && !key.eq_ignore_ascii_case("host")
            && !key.eq_ignore_ascii_case("content-type")
            && !key.eq_ignore_ascii_case("content-length")
            && !key.eq_ignore_ascii_case("connection")
        {
            let _ = write!(request, "{key}: {value}\r\n");
        }
    }
    request.extend_from_slice(b"\r\n");
    request.extend_from_slice(body);

    stream.write_all(&request)?;
    stream.flush()?;

    // Read a small prefix of the response so collectors do not see an early RST.
    let mut response_prefix = [0u8; 256];
    let _ = stream.read(&mut response_prefix);
    Ok(())
}

async fn send_otlp_https_curl(
    endpoint: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> io::Result<()> {
    let mut cmd = tokio::process::Command::new("curl");
    cmd.args([
        "-sS",
        "--max-time",
        "2",
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
    ]);
    for (key, value) in headers {
        if is_safe_http_header(key, value) && !key.eq_ignore_ascii_case("content-type") {
            cmd.arg("-H").arg(format!("{key}: {value}"));
        }
    }
    cmd.args(["--data-binary", "@-", "--", endpoint]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(body).await;
        let _ = stdin.shutdown().await;
    }
    let _ = child.wait().await;
    Ok(())
}

/// Parse a human duration window (`"all"`, `"7d"`, `"24h"`, `"30m"`, `"60s"`) into seconds.
///
/// Returns `Ok(None)` for `"all"`, `Ok(Some(seconds))` for valid positive durations, and
/// `Err(RebarError::InvalidInput)` for empty, zero, negative, overflowing, or invalid inputs.
pub fn parse_since_duration(spec: &str) -> RebarResult<Option<u64>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(RebarError::InvalidInput(
            "Invalid --since duration: expected a value like 7d, 24h, 30m, 60s, or all."
                .to_string(),
        ));
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(None);
    }

    let Some((num_part, unit_ch)) = trimmed
        .char_indices()
        .next_back()
        .map(|(idx, ch)| (&trimmed[..idx], ch))
    else {
        return Err(RebarError::InvalidInput(format!(
            "Invalid --since duration '{spec}': expected <number><d|h|m|s> or all."
        )));
    };

    let multiplier: u64 = match unit_ch.to_ascii_lowercase() {
        'd' => 86_400,
        'h' => 3_600,
        'm' => 60,
        's' => 1,
        _ => {
            return Err(RebarError::InvalidInput(format!(
                "Invalid --since duration '{spec}': unsupported unit '{unit_ch}' (expected d, h, m, s, or all)."
            )));
        }
    };

    if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RebarError::InvalidInput(format!(
            "Invalid --since duration '{spec}': expected positive integer before '{unit_ch}'."
        )));
    }

    let value: u64 = num_part.parse().map_err(|_| {
        RebarError::InvalidInput(format!(
            "Invalid --since duration '{spec}': number is out of range."
        ))
    })?;

    if value == 0 {
        return Err(RebarError::InvalidInput(format!(
            "Invalid --since duration '{spec}': duration must be greater than zero."
        )));
    }

    let secs = value.checked_mul(multiplier).ok_or_else(|| {
        RebarError::InvalidInput(format!(
            "Invalid --since duration '{spec}': duration overflows u64 seconds."
        ))
    })?;

    Ok(Some(secs))
}

/// Name/count pair used for tool sub-action and per-client tool breakdowns.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubActionCount {
    pub name: String,
    pub calls: usize,
}

/// Aggregated statistics for a single MCP tool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolStats {
    pub tool: String,
    pub calls: usize,
    pub ok: usize,
    pub errors: usize,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub avg_bytes: usize,
    pub truncated: usize,
    pub sub_actions: Vec<SubActionCount>,
}

/// Aggregated statistics for one MCP client (`"<name> <version>"` or `"unknown"`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientStats {
    pub client: String,
    pub calls: usize,
    pub sessions: usize,
    pub errors: usize,
    pub tools: Vec<SubActionCount>,
}

/// Aggregated statistics for one workspace basename.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceStats {
    pub workspace: String,
    pub calls: usize,
    pub errors: usize,
}

/// Complete summarized report for `rebar stats`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatsReport {
    pub log_path: String,
    pub window: String,
    pub total_calls: usize,
    pub sessions: usize,
    pub ok_calls: usize,
    pub error_calls: usize,
    pub truncated_calls: usize,
    pub outcomes: std::collections::BTreeMap<String, usize>,
    pub tools: Vec<ToolStats>,
    pub unused_tools: Vec<String>,
    pub clients: Vec<ClientStats>,
    pub workspaces: Vec<WorkspaceStats>,
}

#[derive(Default)]
struct ToolAccum {
    calls: usize,
    ok: usize,
    errors: usize,
    durations: Vec<u64>,
    total_bytes: u128,
    truncated: usize,
    sub_actions: HashMap<String, usize>,
}

#[derive(Default)]
struct ClientAccum {
    calls: usize,
    sessions: HashSet<String>,
    errors: usize,
    tools: HashMap<String, usize>,
}

#[derive(Default)]
struct WorkspaceAccum {
    calls: usize,
    errors: usize,
}

fn nearest_rank_percentile(sorted: &[u64], percentile: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let n = sorted.len();
    let rank = ((n as u128) * (percentile as u128)).div_ceil(100) as usize;
    let idx = rank.clamp(1, n) - 1;
    sorted[idx]
}

fn format_client_label(name: Option<&str>, version: Option<&str>) -> String {
    let name = name.map(str::trim).filter(|s| !s.is_empty());
    let version = version.map(str::trim).filter(|s| !s.is_empty());
    match (name, version) {
        (Some(n), Some(v)) => format!("{n} {v}"),
        (Some(n), None) => n.to_string(),
        (None, Some(v)) => format!("unknown {v}"),
        (None, None) => "unknown".to_string(),
    }
}

fn sorted_counts(map: HashMap<String, usize>) -> Vec<SubActionCount> {
    let mut items: Vec<SubActionCount> = map
        .into_iter()
        .map(|(name, calls)| SubActionCount { name, calls })
        .collect();
    items.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.name.cmp(&b.name)));
    items
}

fn collect_unused_tools(catalog_tools: &[&str], used: &HashSet<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut unused = Vec::new();
    for &tool in catalog_tools {
        if !used.contains(tool) && seen.insert(tool) {
            unused.push(tool.to_string());
        }
    }
    unused
}

/// Read and summarize a local NDJSON usage ledger into a [`StatsReport`].
///
/// A missing ledger file returns a clean empty report listing every tool from `catalog_tools`
/// in `unused_tools` (never an error). Blank and malformed JSON lines are skipped gracefully.
pub fn summarize_stats(
    path: &Path,
    catalog_tools: &[&str],
    since_secs: Option<u64>,
    now_unix: u64,
    window_label: &str,
) -> RebarResult<StatsReport> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Ok(StatsReport {
                log_path: path.display().to_string(),
                window: window_label.to_string(),
                total_calls: 0,
                sessions: 0,
                ok_calls: 0,
                error_calls: 0,
                truncated_calls: 0,
                outcomes: Default::default(),
                tools: Vec::new(),
                unused_tools: collect_unused_tools(catalog_tools, &HashSet::new()),
                clients: Vec::new(),
                workspaces: Vec::new(),
            });
        }
        Err(err) => return Err(RebarError::Io(err)),
    };

    let cutoff = since_secs.map(|secs| now_unix.saturating_sub(secs));

    let mut total_calls = 0usize;
    let mut ok_calls = 0usize;
    let mut error_calls = 0usize;
    let mut truncated_calls = 0usize;
    let mut outcomes = std::collections::BTreeMap::new();
    let mut sessions: HashSet<String> = HashSet::new();
    let mut tool_map: HashMap<String, ToolAccum> = HashMap::new();
    let mut client_map: HashMap<String, ClientAccum> = HashMap::new();
    let mut workspace_map: HashMap<String, WorkspaceAccum> = HashMap::new();

    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let bytes_read = reader.read_until(b'\n', &mut buf)?;
        if bytes_read == 0 {
            break;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<UsageEvent>(trimmed) else {
            continue;
        };
        if cutoff.is_some_and(|min_ts| event.ts < min_ts) {
            continue;
        }

        total_calls += 1;
        if let Some(outcome) = event.outcome {
            *outcomes.entry(outcome).or_insert(0) += 1;
        }
        if event.ok {
            ok_calls += 1;
        } else {
            error_calls += 1;
        }
        if event.truncated {
            truncated_calls += 1;
        }
        if !event.session_id.is_empty() {
            sessions.insert(event.session_id.clone());
        }

        let tool_entry = tool_map.entry(event.tool.clone()).or_default();
        tool_entry.calls += 1;
        if event.ok {
            tool_entry.ok += 1;
        } else {
            tool_entry.errors += 1;
        }
        tool_entry.durations.push(event.duration_ms);
        tool_entry.total_bytes += event.bytes_out as u128;
        if event.truncated {
            tool_entry.truncated += 1;
        }
        if let Some(sub) = event.sub_action.as_deref().filter(|s| !s.is_empty()) {
            *tool_entry.sub_actions.entry(sub.to_string()).or_insert(0) += 1;
        }

        let client_label = format_client_label(
            event.client_name.as_deref(),
            event.client_version.as_deref(),
        );
        let client_entry = client_map.entry(client_label).or_default();
        client_entry.calls += 1;
        if !event.session_id.is_empty() {
            client_entry.sessions.insert(event.session_id.clone());
        }
        if !event.ok {
            client_entry.errors += 1;
        }
        *client_entry.tools.entry(event.tool.clone()).or_insert(0) += 1;

        if let Some(ws) = event
            .workspace
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let ws_entry = workspace_map.entry(ws.to_string()).or_default();
            ws_entry.calls += 1;
            if !event.ok {
                ws_entry.errors += 1;
            }
        }
    }

    let used_tools: HashSet<String> = tool_map.keys().cloned().collect();
    let unused_tools = collect_unused_tools(catalog_tools, &used_tools);

    let mut tools: Vec<ToolStats> = tool_map
        .into_iter()
        .map(|(tool, mut accum)| {
            accum.durations.sort_unstable();
            let p50_ms = nearest_rank_percentile(&accum.durations, 50);
            let p95_ms = nearest_rank_percentile(&accum.durations, 95);
            let avg_bytes = if accum.calls == 0 {
                0
            } else {
                (accum.total_bytes / (accum.calls as u128)) as usize
            };
            ToolStats {
                tool,
                calls: accum.calls,
                ok: accum.ok,
                errors: accum.errors,
                p50_ms,
                p95_ms,
                avg_bytes,
                truncated: accum.truncated,
                sub_actions: sorted_counts(accum.sub_actions),
            }
        })
        .collect();
    tools.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.tool.cmp(&b.tool)));

    let mut clients: Vec<ClientStats> = client_map
        .into_iter()
        .map(|(client, accum)| ClientStats {
            client,
            calls: accum.calls,
            sessions: accum.sessions.len(),
            errors: accum.errors,
            tools: sorted_counts(accum.tools),
        })
        .collect();
    clients.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.client.cmp(&b.client)));

    let mut workspaces: Vec<WorkspaceStats> = workspace_map
        .into_iter()
        .map(|(workspace, accum)| WorkspaceStats {
            workspace,
            calls: accum.calls,
            errors: accum.errors,
        })
        .collect();
    workspaces.sort_by(|a, b| {
        b.calls
            .cmp(&a.calls)
            .then_with(|| a.workspace.cmp(&b.workspace))
    });

    Ok(StatsReport {
        log_path: path.display().to_string(),
        window: window_label.to_string(),
        total_calls,
        sessions: sessions.len(),
        ok_calls,
        error_calls,
        truncated_calls,
        outcomes,
        tools,
        unused_tools,
        clients,
        workspaces,
    })
}

fn format_error_rate(errors: usize, calls: usize) -> String {
    if calls == 0 {
        return "0.0%".to_string();
    }
    let pct = (errors as f64 * 100.0) / (calls as f64);
    format!("{pct:.1}%")
}

fn format_bytes(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KB", bytes as f64 / KIB as f64)
    } else {
        format!("{:.1} MB", bytes as f64 / MIB as f64)
    }
}

fn format_count_list(items: &[SubActionCount], max_items: usize) -> String {
    if items.is_empty() {
        return "-".to_string();
    }
    let mut parts: Vec<String> = items
        .iter()
        .take(max_items)
        .map(|item| format!("{}:{}", item.name, item.calls))
        .collect();
    if items.len() > max_items {
        parts.push(format!("+{} more", items.len() - max_items));
    }
    parts.join(", ")
}

/// Format a [`StatsReport`] as an aligned, human-readable terminal report.
pub fn format_stats_report(report: &StatsReport, show_clients: bool) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "rebar stats (window: {})", report.window);
    let _ = writeln!(out, "Ledger: {}", report.log_path);

    if report.total_calls == 0 {
        let _ = writeln!(out, "Total: 0 calls recorded in this window.");
    } else {
        let session_label = if report.sessions == 1 {
            "session"
        } else {
            "sessions"
        };
        let err_pct = format_error_rate(report.error_calls, report.total_calls);
        let _ = writeln!(
            out,
            "Total: {} calls across {} {} ({} ok, {} errors [{}], {} truncated)",
            report.total_calls,
            report.sessions,
            session_label,
            report.ok_calls,
            report.error_calls,
            err_pct,
            report.truncated_calls
        );
    }

    if !report.outcomes.is_empty() {
        let labels = report
            .outcomes
            .iter()
            .map(|(name, n)| format!("{name}={n}"))
            .collect::<Vec<_>>();
        let _ = writeln!(out, "Recorded outcomes: {}", labels.join(", "));
    }
    if !report.tools.is_empty() {
        let tool_w = report
            .tools
            .iter()
            .map(|t| t.tool.len())
            .max()
            .unwrap_or(4)
            .max(15);

        let _ = writeln!(out);
        let _ = writeln!(out, "Tools:");
        let _ = writeln!(
            out,
            "  {:<tool_w$}  {:>6}  {:>6}  {:>7}  {:>7}  {:>9}  {:>5}  SUB-ACTIONS",
            "TOOL", "CALLS", "ERR%", "P50ms", "P95ms", "AVG OUT", "TRUNC"
        );
        for tool in &report.tools {
            let err_pct = format_error_rate(tool.errors, tool.calls);
            let avg_size = format_bytes(tool.avg_bytes);
            let subs = format_count_list(&tool.sub_actions, 6);
            let _ = writeln!(
                out,
                "  {:<tool_w$}  {:>6}  {:>6}  {:>7}  {:>7}  {:>9}  {:>5}  {}",
                tool.tool,
                tool.calls,
                err_pct,
                tool.p50_ms,
                tool.p95_ms,
                avg_size,
                tool.truncated,
                subs
            );
        }
    }

    let _ = writeln!(out);
    if report.unused_tools.is_empty() {
        let _ = writeln!(out, "Unused tools (0 calls): none");
    } else {
        let _ = writeln!(
            out,
            "Unused tools (0 calls): {}",
            report.unused_tools.join(", ")
        );
    }

    if !report.clients.is_empty() && (show_clients || report.clients.len() > 1) {
        let client_w = report
            .clients
            .iter()
            .map(|c| c.client.len())
            .max()
            .unwrap_or(6)
            .max(18);
        let _ = writeln!(out);
        let _ = writeln!(out, "Clients:");
        let _ = writeln!(
            out,
            "  {:<client_w$}  {:>6}  {:>8}  {:>6}  TOP TOOLS",
            "CLIENT", "CALLS", "SESSIONS", "ERR%"
        );
        for client in &report.clients {
            let err_pct = format_error_rate(client.errors, client.calls);
            let top_tools = format_count_list(&client.tools, 5);
            let _ = writeln!(
                out,
                "  {:<client_w$}  {:>6}  {:>8}  {:>6}  {}",
                client.client, client.calls, client.sessions, err_pct, top_tools
            );
        }
    }

    if !report.workspaces.is_empty() {
        let max_workspaces = 10;
        let shown = &report.workspaces[..report.workspaces.len().min(max_workspaces)];
        let ws_w = shown
            .iter()
            .map(|w| w.workspace.len())
            .max()
            .unwrap_or(9)
            .max(18);
        let _ = writeln!(out);
        let _ = writeln!(out, "Workspaces:");
        let _ = writeln!(
            out,
            "  {:<ws_w$}  {:>6}  {:>6}",
            "WORKSPACE", "CALLS", "ERR%"
        );
        for ws in shown {
            let err_pct = format_error_rate(ws.errors, ws.calls);
            let _ = writeln!(
                out,
                "  {:<ws_w$}  {:>6}  {:>6}",
                ws.workspace, ws.calls, err_pct
            );
        }
        if report.workspaces.len() > max_workspaces {
            let _ = writeln!(
                out,
                "  ... and {} more workspace(s)",
                report.workspaces.len() - max_workspaces
            );
        }
    }

    out
}

/// Remove the local usage ledger file if present.
///
/// Returns `Ok(true)` if the file was deleted, or `Ok(false)` if it did not exist.
pub fn clear_stats(path: &Path) -> RebarResult<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(RebarError::Io(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::thread;

    fn assert_send_sync<T: Send + Sync>() {}

    fn sample_event(tool: &str) -> UsageEvent {
        UsageEvent {
            ts: 1_700_000_000,
            session_id: "sess-1".to_string(),
            client_name: Some("antigravity-acp".to_string()),
            client_version: Some("1.5.15".to_string()),
            workspace: Some("rebar".to_string()),
            tool: tool.to_string(),
            sub_action: None,
            ok: true,
            error_kind: None,
            outcome: None,
            duration_ms: 25,
            bytes_out: 512,
            truncated: false,
        }
    }

    #[test]
    fn stats_recorder_is_send_sync_and_path_resolution_rules() {
        assert_send_sync::<StatsRecorder>();

        let default_path = Some(PathBuf::from("/default/rebar/usage.jsonl"));

        for disabled in ["0", "false", "FALSE", "off", "Off", "no", " NO "] {
            assert_eq!(
                resolve_stats_path_with(
                    Some(disabled),
                    Some(OsStr::new("/override/usage.jsonl")),
                    default_path.clone()
                ),
                None,
                "expected disabled for REBAR_STATS={disabled:?}"
            );
        }

        assert_eq!(
            resolve_stats_path_with(
                Some("1"),
                Some(OsStr::new("/custom/ledger.jsonl")),
                default_path.clone()
            ),
            Some(PathBuf::from("/custom/ledger.jsonl"))
        );

        assert_eq!(
            resolve_stats_path_with(None, Some(OsStr::new("   ")), default_path.clone()),
            default_path
        );

        assert_eq!(
            resolve_stats_path_with(Some("true"), None, default_path.clone()),
            default_path
        );

        assert_eq!(
            workspace_basename(Path::new("/Users/alice/Code/rebar")),
            Some("rebar".to_string())
        );
        assert_eq!(
            workspace_basename(Path::new("/Users/alice/Code/rebar/")),
            Some("rebar".to_string())
        );
        assert_eq!(workspace_basename(Path::new("/")), None);
        assert_eq!(workspace_basename(Path::new("")), None);
    }

    #[test]
    fn parse_since_duration_valid_and_invalid_inputs() {
        assert_eq!(parse_since_duration("all").unwrap(), None);
        assert_eq!(parse_since_duration("  ALL  ").unwrap(), None);
        assert_eq!(parse_since_duration("7d").unwrap(), Some(7 * 86_400));
        assert_eq!(parse_since_duration("24h").unwrap(), Some(24 * 3_600));
        assert_eq!(parse_since_duration("30m").unwrap(), Some(30 * 60));
        assert_eq!(parse_since_duration("60s").unwrap(), Some(60));
        assert_eq!(parse_since_duration(" 1D ").unwrap(), Some(86_400));

        for invalid in [
            "",
            "   ",
            "0d",
            "0h",
            "0m",
            "0s",
            "-5d",
            "+5d",
            "42",
            "7w",
            "d",
            "1.5h",
            "9999999999999999999999d",
        ] {
            let err = parse_since_duration(invalid).unwrap_err();
            assert!(
                matches!(err, RebarError::InvalidInput(_)),
                "expected InvalidInput for {invalid:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn extract_sub_action_covers_all_tools_without_leaking_code() {
        // lsp
        assert_eq!(
            extract_sub_action("lsp", &json!({"action": "references", "symbol": "secret"})),
            Some("references".to_string())
        );
        assert_eq!(
            extract_sub_action("lsp", &json!({"action": "impact"})),
            Some("impact".to_string())
        );
        assert_eq!(
            extract_sub_action("lsp", &json!({"action": "diagnostics"})),
            Some("diagnostics".to_string())
        );
        assert_eq!(extract_sub_action("lsp", &json!({})), None);

        // eval
        assert_eq!(
            extract_sub_action("eval", &json!({"language": "py", "code": "print('hi')"})),
            Some("py".to_string())
        );
        assert_eq!(
            extract_sub_action(
                "eval",
                &json!({"language": "js", "reset": true, "code": "1+1"})
            ),
            Some("js:reset".to_string())
        );
        assert_eq!(
            extract_sub_action("eval", &json!({"language": "py", "reset": false})),
            Some("py".to_string())
        );
        assert_eq!(extract_sub_action("eval", &json!({"reset": true})), None);

        // ast_edit & lsp_rename
        assert_eq!(
            extract_sub_action("ast_edit", &json!({"apply": true, "pat": "foo()"})),
            Some("apply".to_string())
        );
        assert_eq!(
            extract_sub_action("ast_edit", &json!({"apply": false})),
            Some("preview".to_string())
        );
        assert_eq!(
            extract_sub_action("ast_edit", &json!({})),
            Some("preview".to_string())
        );
        assert_eq!(
            extract_sub_action("lsp_rename", &json!({"apply": true})),
            Some("apply".to_string())
        );
        assert_eq!(
            extract_sub_action("lsp_rename", &json!({})),
            Some("preview".to_string())
        );

        // undo
        assert_eq!(
            extract_sub_action("undo", &json!({"list": true, "dry_run": true})),
            Some("list".to_string())
        );
        assert_eq!(
            extract_sub_action("undo", &json!({"dry_run": true})),
            Some("dry_run".to_string())
        );
        assert_eq!(
            extract_sub_action("undo", &json!({})),
            Some("apply".to_string())
        );

        // snapshot_read
        assert_eq!(
            extract_sub_action(
                "snapshot_read",
                &json!({"root": "/repo", "path": "src/main.rs:1-20:raw"})
            ),
            Some("cold".to_string())
        );
        assert_eq!(
            extract_sub_action(
                "snapshot_read",
                &json!({"root": "/repo", "path": "src/main.rs:outline"})
            ),
            Some("cold".to_string())
        );
        assert_eq!(
            extract_sub_action(
                "snapshot_read",
                &json!({"root": null, "path": "src/main.rs:outline"})
            ),
            Some("outline".to_string())
        );
        assert_eq!(
            extract_sub_action(
                "snapshot_read",
                &json!({"path": "src/main.rs:outline:budget=2000"})
            ),
            Some("outline".to_string())
        );
        assert_eq!(
            extract_sub_action(
                "snapshot_read",
                &json!({"root": null, "path": "src/main.rs:1-20:raw"})
            ),
            Some("raw".to_string())
        );
        assert_eq!(
            extract_sub_action("snapshot_read", &json!({"path": "src/main.rs:1-20:full"})),
            Some("full".to_string())
        );
        assert_eq!(
            extract_sub_action("snapshot_read", &json!({"path": "src/main.rs:1-20"})),
            Some("tagged".to_string())
        );

        // block_edit
        assert_eq!(
            extract_sub_action("block_edit", &json!({"diagnostics": true})),
            Some("with_diagnostics".to_string())
        );
        assert_eq!(
            extract_sub_action("block_edit", &json!({"diagnostics": false})),
            None
        );
        assert_eq!(extract_sub_action("block_edit", &json!({})), None);

        // others
        assert_eq!(
            extract_sub_action("open_workspace", &json!({"path": "/secret/dir"})),
            None
        );
        assert_eq!(extract_sub_action("close_workspace", &json!({})), None);
        assert_eq!(
            extract_sub_action("ast_grep", &json!({"pat": "fn $X()"})),
            None
        );
        assert_eq!(extract_sub_action("unknown_tool", &json!({})), None);
    }

    #[test]
    fn recorder_summary_percentiles_unused_window_malformed_and_formatting() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("nested").join("usage.jsonl");
        let recorder = StatsRecorder::with_path(Some(ledger.clone()));
        assert_eq!(recorder.path(), Some(ledger.as_path()));

        let now = 1_700_010_000u64;

        // 20 `lsp` events inside the 1h window with durations 10, 20, ..., 200 ms.
        // Nearest-rank p50 = 10th value (100 ms), p95 = 19th value (190 ms).
        for idx in 1..=20u64 {
            let mut ev = sample_event("lsp");
            ev.ts = now - 600 + idx;
            ev.session_id = if idx <= 12 {
                "s1".to_string()
            } else {
                "s2".to_string()
            };
            ev.sub_action = Some(if idx % 2 == 0 {
                "references".to_string()
            } else {
                "diagnostics".to_string()
            });
            ev.ok = idx != 20;
            ev.error_kind = if ev.ok {
                None
            } else {
                Some("Unavailable".to_string())
            };
            ev.duration_ms = idx * 10;
            ev.bytes_out = 1_000;
            ev.truncated = idx <= 2;
            recorder.record(&ev);
        }

        // 3 `snapshot_read` events from a second client and second workspace.
        for (i, (sub, dur, bytes)) in [("cold", 5, 200), ("tagged", 15, 400), ("raw", 50, 600)]
            .into_iter()
            .enumerate()
        {
            let mut ev = sample_event("snapshot_read");
            ev.ts = now - 100 + i as u64;
            ev.session_id = "s3".to_string();
            ev.client_name = Some("t3-code".to_string());
            ev.client_version = Some("0.9.0".to_string());
            ev.workspace = Some("other-repo".to_string());
            ev.sub_action = Some(sub.to_string());
            ev.duration_ms = dur;
            ev.bytes_out = bytes;
            recorder.record(&ev);
        }

        // 1 old event outside the 1h window (should be excluded for 1h, included for all).
        let mut old_ev = sample_event("eval");
        old_ev.ts = now - 7_200;
        old_ev.session_id = "s-old".to_string();
        old_ev.client_name = None;
        old_ev.client_version = None;
        old_ev.workspace = None;
        old_ev.sub_action = Some("py:reset".to_string());
        old_ev.duration_ms = 500;
        old_ev.bytes_out = 2_048;
        recorder.record(&old_ev);

        // Append blank and malformed lines to verify graceful tolerance.
        {
            let mut file = OpenOptions::new().append(true).open(&ledger).unwrap();
            writeln!(file).unwrap();
            writeln!(file, "{{not valid json").unwrap();
            writeln!(file, "   ").unwrap();
        }

        let report_1h = summarize_stats(&ledger, CATALOG_TOOLS, Some(3_600), now, "1h").unwrap();
        assert_eq!(report_1h.total_calls, 23);
        assert_eq!(report_1h.sessions, 3);
        assert_eq!(report_1h.ok_calls, 22);
        assert_eq!(report_1h.error_calls, 1);
        assert_eq!(report_1h.truncated_calls, 2);

        // Tools sorted by calls desc.
        assert_eq!(report_1h.tools.len(), 2);
        let lsp = &report_1h.tools[0];
        assert_eq!(lsp.tool, "lsp");
        assert_eq!(lsp.calls, 20);
        assert_eq!(lsp.ok, 19);
        assert_eq!(lsp.errors, 1);
        assert_eq!(lsp.p50_ms, 100);
        assert_eq!(lsp.p95_ms, 190);
        assert_eq!(lsp.avg_bytes, 1_000);
        assert_eq!(lsp.truncated, 2);
        assert_eq!(
            lsp.sub_actions,
            vec![
                SubActionCount {
                    name: "diagnostics".to_string(),
                    calls: 10
                },
                SubActionCount {
                    name: "references".to_string(),
                    calls: 10
                },
            ]
        );

        let sr = &report_1h.tools[1];
        assert_eq!(sr.tool, "snapshot_read");
        assert_eq!(sr.calls, 3);
        assert_eq!(sr.p50_ms, 15);
        assert_eq!(sr.p95_ms, 50);
        assert_eq!(sr.avg_bytes, 400);

        // `eval` was outside the 1h window so it must be reported as unused.
        assert!(report_1h.unused_tools.contains(&"eval".to_string()));
        assert!(report_1h.unused_tools.contains(&"undo".to_string()));
        assert!(!report_1h.unused_tools.contains(&"lsp".to_string()));
        assert!(!report_1h
            .unused_tools
            .contains(&"snapshot_read".to_string()));
        assert_eq!(report_1h.unused_tools.len(), CATALOG_TOOLS.len() - 2);

        // Per-client grouping.
        assert_eq!(report_1h.clients.len(), 2);
        assert_eq!(report_1h.clients[0].client, "antigravity-acp 1.5.15");
        assert_eq!(report_1h.clients[0].calls, 20);
        assert_eq!(report_1h.clients[0].sessions, 2);
        assert_eq!(report_1h.clients[0].errors, 1);
        assert_eq!(report_1h.clients[1].client, "t3-code 0.9.0");
        assert_eq!(report_1h.clients[1].calls, 3);
        assert_eq!(report_1h.clients[1].sessions, 1);

        // Per-workspace grouping.
        assert_eq!(report_1h.workspaces.len(), 2);
        assert_eq!(report_1h.workspaces[0].workspace, "rebar");
        assert_eq!(report_1h.workspaces[0].calls, 20);
        assert_eq!(report_1h.workspaces[0].errors, 1);
        assert_eq!(report_1h.workspaces[1].workspace, "other-repo");
        assert_eq!(report_1h.workspaces[1].calls, 3);
        assert_eq!(report_1h.workspaces[1].errors, 0);

        // Formatting includes table, unused callout, multi-client section (even with show_clients=false), and workspaces.
        let rendered = format_stats_report(&report_1h, false);
        assert!(rendered.contains("rebar stats (window: 1h)"));
        assert!(rendered.contains("Tools:"));
        assert!(rendered.contains("lsp"));
        assert!(rendered.contains("snapshot_read"));
        assert!(rendered.contains("Unused tools (0 calls):"));
        assert!(rendered.contains("undo"));
        assert!(rendered.contains("Clients:"));
        assert!(rendered.contains("antigravity-acp 1.5.15"));
        assert!(rendered.contains("t3-code 0.9.0"));
        assert!(rendered.contains("Workspaces:"));
        assert!(rendered.contains("other-repo"));

        // Window "all" includes the older `eval` event and anonymous "unknown" client.
        let report_all = summarize_stats(&ledger, CATALOG_TOOLS, None, now, "all").unwrap();
        assert_eq!(report_all.total_calls, 24);
        assert_eq!(report_all.sessions, 4);
        assert!(!report_all.unused_tools.contains(&"eval".to_string()));
        assert!(report_all.clients.iter().any(|c| c.client == "unknown"));
    }

    #[test]
    fn missing_file_returns_empty_report_and_clear_stats_works() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("missing.jsonl");

        let report = summarize_stats(
            &ledger,
            CATALOG_TOOLS,
            Some(7 * 86_400),
            1_700_000_000,
            "7d",
        )
        .unwrap();
        assert_eq!(report.total_calls, 0);
        assert_eq!(report.sessions, 0);
        assert!(report.tools.is_empty());
        assert_eq!(report.unused_tools.len(), CATALOG_TOOLS.len());
        assert!(report.clients.is_empty());
        assert!(report.workspaces.is_empty());

        let rendered = format_stats_report(&report, false);
        assert!(rendered.contains("0 calls recorded in this window."));
        assert!(rendered.contains("Unused tools (0 calls): open_workspace"));

        assert!(!clear_stats(&ledger).unwrap());

        let recorder = StatsRecorder::with_path(Some(ledger.clone()));
        recorder.record(&sample_event("ast_grep"));
        assert!(ledger.exists());

        assert!(clear_stats(&ledger).unwrap());
        assert!(!ledger.exists());
        assert!(!clear_stats(&ledger).unwrap());
    }

    #[test]
    fn concurrent_recorder_writes_never_interleave_lines() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("concurrent.jsonl");
        let recorder = Arc::new(StatsRecorder::with_path(Some(ledger.clone())));

        let mut handles = Vec::new();
        for worker in 0..4usize {
            let rec = Arc::clone(&recorder);
            handles.push(thread::spawn(move || {
                for seq in 0..25usize {
                    let mut ev = sample_event("snapshot_read");
                    ev.session_id = format!("w{worker}");
                    ev.duration_ms = seq as u64;
                    rec.record(&ev);
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let content = fs::read_to_string(&ledger).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 100);
        for line in lines {
            let parsed: UsageEvent = serde_json::from_str(line).unwrap();
            assert_eq!(parsed.tool, "snapshot_read");
        }
    }

    #[test]
    fn otlp_config_endpoint_and_header_parsing_and_payload_schema() {
        assert_eq!(resolve_otlp_endpoint_with(None, None), None);
        assert_eq!(resolve_otlp_endpoint_with(Some("  "), Some("")), None);
        assert_eq!(
            resolve_otlp_endpoint_with(None, Some("http://127.0.0.1:4318")),
            Some("http://127.0.0.1:4318/v1/traces".to_string())
        );
        assert_eq!(
            resolve_otlp_endpoint_with(None, Some("http://127.0.0.1:4318/")),
            Some("http://127.0.0.1:4318/v1/traces".to_string())
        );
        assert_eq!(
            resolve_otlp_endpoint_with(None, Some("http://127.0.0.1:4318/otlp")),
            Some("http://127.0.0.1:4318/otlp/v1/traces".to_string())
        );
        assert_eq!(
            resolve_otlp_endpoint_with(None, Some("http://127.0.0.1:4318/v1/traces")),
            Some("http://127.0.0.1:4318/v1/traces".to_string())
        );
        assert_eq!(
            resolve_otlp_endpoint_with(
                Some("http://127.0.0.1:4318/custom/ingest"),
                Some("http://ignored:4318")
            ),
            Some("http://127.0.0.1:4318/custom/ingest".to_string())
        );

        let headers = parse_otlp_headers(
            "Authorization=Bearer%20tok%2B1%3D%3D, x-team = alpha%2Cbeta , bad_entry, Bad\r\nKey=1, X-Injected=ok\r\nEvil:1",
        );
        assert_eq!(
            headers,
            vec![
                ("Authorization".to_string(), "Bearer tok+1==".to_string()),
                ("x-team".to_string(), "alpha,beta".to_string()),
            ]
        );

        let mut ok_event = sample_event("lsp");
        ok_event.sub_action = Some("references".to_string());
        ok_event.duration_ms = 42;
        ok_event.bytes_out = 1_234;
        ok_event.truncated = true;

        let ok_payload = build_otlp_trace_payload("rebar", "0.2.0", &ok_event);
        let span = &ok_payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["name"], "mcp.tool.lsp");
        assert_eq!(span["status"]["code"], 1);
        let trace_id = span["traceId"].as_str().unwrap();
        let span_id = span["spanId"].as_str().unwrap();
        assert_eq!(trace_id.len(), 32);
        assert!(trace_id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(span_id.len(), 16);
        assert!(span_id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

        // Same session_id produces deterministic traceId; spans get distinct spanIds.
        let second_payload = build_otlp_trace_payload("rebar", "0.2.0", &ok_event);
        let second_span = &second_payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(second_span["traceId"].as_str(), Some(trace_id));
        assert_ne!(second_span["spanId"].as_str(), Some(span_id));

        // OtlpConfig defaults service_name to "rebar" and rejects unsupported schemes.
        let default_cfg =
            OtlpConfig::from_env_values(None, Some("http://127.0.0.1:4318"), None, None, "0.2.0")
                .unwrap();
        assert_eq!(default_cfg.service_name, "rebar");
        assert_eq!(default_cfg.endpoint, "http://127.0.0.1:4318/v1/traces");
        assert!(OtlpConfig::from_env_values(
            Some("grpc://127.0.0.1:4317"),
            None,
            None,
            None,
            "0.2.0"
        )
        .is_none());

        let start_ns: u128 = span["startTimeUnixNano"].as_str().unwrap().parse().unwrap();
        let end_ns: u128 = span["endTimeUnixNano"].as_str().unwrap().parse().unwrap();
        assert_eq!(end_ns - start_ns, 42_000_000);

        let mut err_event = sample_event("block_edit");
        err_event.ok = false;
        err_event.error_kind = Some("StaleSnapshot".to_string());
        let err_payload = build_otlp_trace_payload("rebar", "0.2.0", &err_event);
        let err_span = &err_payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(err_span["name"], "mcp.tool.block_edit");
        assert_eq!(err_span["status"]["code"], 2);
        let err_attrs = err_span["attributes"].as_array().unwrap();
        assert!(err_attrs
            .iter()
            .any(|a| a["key"] == "error.type" && a["value"]["stringValue"] == "StaleSnapshot"));
    }

    #[tokio::test]
    async fn record_with_otlp_posts_valid_http_json_and_custom_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();

        let server_thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();

            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            let header_end = loop {
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0, "unexpected EOF before HTTP headers");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };

            let header_text = std::str::from_utf8(&buf[..header_end]).unwrap();
            let mut lines = header_text.split("\r\n");
            let request_line = lines.next().unwrap().to_string();
            let mut headers = HashMap::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            let content_len: usize = headers
                .get("content-length")
                .expect("missing Content-Length")
                .parse()
                .unwrap();

            while buf.len() < header_end + content_len {
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0, "unexpected EOF before full HTTP body");
                buf.extend_from_slice(&chunk[..n]);
            }
            let body = buf[header_end..header_end + content_len].to_vec();

            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
            let _ = stream.flush();

            let _ = tx.send((request_line, headers, body));
        });

        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("usage.jsonl");
        let otlp = OtlpConfig::from_env_values(
            None,
            Some(&format!("http://{addr}")),
            Some("Authorization=Bearer%20secret%2Btoken,X-Custom-Header=hello%20world"),
            Some("rebar-test"),
            "0.2.0",
        )
        .unwrap();

        let recorder = StatsRecorder::with_path_and_otlp(Some(ledger.clone()), Some(otlp));
        let mut event = sample_event("lsp");
        event.sub_action = Some("impact".to_string());
        event.duration_ms = 75;
        event.bytes_out = 2_048;
        event.truncated = false;

        recorder.record_with_otlp(event);

        // Local JSONL ledger is written synchronously before the background OTLP task completes.
        let local_lines = fs::read_to_string(&ledger).unwrap();
        assert_eq!(local_lines.lines().count(), 1);

        let (request_line, headers, body) = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("timed out waiting for OTLP HTTP POST")
            .unwrap();
        server_thread.join().unwrap();

        assert_eq!(request_line, "POST /v1/traces HTTP/1.1");
        assert_eq!(
            headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some("Bearer secret+token")
        );
        assert_eq!(
            headers.get("x-custom-header").map(String::as_str),
            Some("hello world")
        );

        let json_body: Value = serde_json::from_slice(&body).unwrap();
        let resource_attrs = json_body["resourceSpans"][0]["resource"]["attributes"]
            .as_array()
            .unwrap();
        assert!(resource_attrs
            .iter()
            .any(|a| a["key"] == "service.name" && a["value"]["stringValue"] == "rebar-test"));
        assert!(resource_attrs
            .iter()
            .any(|a| a["key"] == "service.version" && a["value"]["stringValue"] == "0.2.0"));

        let span = &json_body["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["name"], "mcp.tool.lsp");
        assert_eq!(span["status"]["code"], 1);
        let attrs = span["attributes"].as_array().unwrap();
        assert!(attrs
            .iter()
            .any(|a| a["key"] == "mcp.tool.name" && a["value"]["stringValue"] == "lsp"));
        assert!(attrs
            .iter()
            .any(|a| a["key"] == "mcp.tool.sub_action" && a["value"]["stringValue"] == "impact"));
        assert!(attrs.iter().any(
            |a| a["key"] == "mcp.client.name" && a["value"]["stringValue"] == "antigravity-acp"
        ));
        assert!(attrs
            .iter()
            .any(|a| a["key"] == "mcp.client.version" && a["value"]["stringValue"] == "1.5.15"));
        assert!(attrs
            .iter()
            .any(|a| a["key"] == "mcp.workspace" && a["value"]["stringValue"] == "rebar"));
        assert!(attrs
            .iter()
            .any(|a| a["key"] == "mcp.bytes_out" && a["value"]["intValue"] == "2048"));
        assert!(attrs.iter().any(
            |a| a["key"] == "mcp.truncated" && a["value"]["boolValue"].as_bool() == Some(false)
        ));
    }

    #[test]
    fn single_client_hides_client_section_unless_requested_and_error_labels_work() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("single.jsonl");
        let recorder = StatsRecorder::with_path(Some(ledger.clone()));
        recorder.record(&sample_event("ast_grep"));

        let report = summarize_stats(&ledger, CATALOG_TOOLS, None, 1_700_000_100, "all").unwrap();
        assert_eq!(report.clients.len(), 1);

        let default_rendered = format_stats_report(&report, false);
        assert!(!default_rendered.contains("Clients:"));

        let expanded_rendered = format_stats_report(&report, true);
        assert!(expanded_rendered.contains("Clients:"));
        assert!(expanded_rendered.contains("antigravity-acp 1.5.15"));

        assert_eq!(
            error_kind_label(&RebarError::InvalidInput("bad".to_string())),
            "InvalidInput"
        );
        assert_eq!(
            error_kind_label(&RebarError::StaleSnapshot("stale".to_string())),
            "StaleSnapshot"
        );
        assert!(default_stats_file_path().is_some());
    }

    #[test]
    fn parse_traceparent_validates_w3c_format_and_normalizes_hex() {
        assert_eq!(
            parse_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
            Some(TraceContext {
                trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".to_string(),
                parent_span_id: "00f067aa0ba902b7".to_string(),
            })
        );

        // Uppercase hex and surrounding whitespace normalize to lowercase.
        assert_eq!(
            parse_traceparent("  00-4BF92F3577B34DA6A3CE929D0E0E4736-00F067AA0BA902B7-00 \n"),
            Some(TraceContext {
                trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".to_string(),
                parent_span_id: "00f067aa0ba902b7".to_string(),
            })
        );

        // Other non-ff versions (e.g. 01, fe) are valid.
        assert!(
            parse_traceparent("fe-0123456789abcdef0123456789abcdef-0123456789abcdef-01").is_some()
        );

        // Version "ff" / "FF", all-zero trace/parent IDs, wrong lengths, non-hex, and malformed parts fail.
        for invalid in [
            "",
            "   ",
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "FF-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "0-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "000-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e473-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e47360-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b70-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-1",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-010",
            "00-zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902bg-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-gg",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra",
        ] {
            assert_eq!(
                parse_traceparent(invalid),
                None,
                "expected None for traceparent {invalid:?}"
            );
        }
    }

    #[test]
    fn otlp_trace_payload_propagates_trace_id_and_parent_span_id_when_present() {
        let event = sample_event("lsp");

        // Without TraceContext, traceId is session-derived and parentSpanId is omitted.
        let without = build_otlp_trace_payload("rebar", "0.4.0", &event);
        let span_without = &without["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(
            span_without["traceId"].as_str(),
            Some(derive_trace_id(&event.session_id).as_str())
        );
        assert!(span_without.get("parentSpanId").is_none());

        // With TraceContext, span uses propagated traceId and parentSpanId.
        let ctx =
            parse_traceparent("00-4BF92F3577B34DA6A3CE929D0E0E4736-00F067AA0BA902B7-01").unwrap();
        let with = build_otlp_trace_payload_with_trace("rebar", "0.4.0", &event, Some(&ctx));
        let span_with = &with["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(
            span_with["traceId"].as_str(),
            Some("4bf92f3577b34da6a3ce929d0e0e4736")
        );
        assert_eq!(span_with["parentSpanId"].as_str(), Some("00f067aa0ba902b7"));
        let generated_span_id = span_with["spanId"].as_str().unwrap();
        assert_eq!(generated_span_id.len(), 16);
        assert_ne!(generated_span_id, ctx.parent_span_id);
    }

    #[tokio::test]
    async fn record_with_otlp_trace_transmits_trace_id_and_parent_span_id() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();

        let server_thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();

            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            let header_end = loop {
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0, "unexpected EOF before HTTP headers");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };

            let header_text = std::str::from_utf8(&buf[..header_end]).unwrap();
            let content_len: usize = header_text
                .split("\r\n")
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .expect("missing Content-Length");

            while buf.len() < header_end + content_len {
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0, "unexpected EOF before full HTTP body");
                buf.extend_from_slice(&chunk[..n]);
            }
            let body = buf[header_end..header_end + content_len].to_vec();
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
            let _ = stream.flush();
            let _ = tx.send(body);
        });

        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("usage.jsonl");
        let otlp = OtlpConfig::from_env_values(
            None,
            Some(&format!("http://{addr}")),
            None,
            Some("rebar-trace-test"),
            "0.4.0",
        )
        .unwrap();
        let recorder = StatsRecorder::with_path_and_otlp(Some(ledger.clone()), Some(otlp));
        let trace = parse_traceparent("00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01");

        recorder.record_with_otlp_trace(sample_event("eval"), trace);

        let body = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("timed out waiting for OTLP HTTP POST")
            .unwrap();
        server_thread.join().unwrap();

        let json_body: Value = serde_json::from_slice(&body).unwrap();
        let span = &json_body["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["traceId"], "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(span["parentSpanId"], "bbbbbbbbbbbbbbbb");
        assert_eq!(span["name"], "mcp.tool.eval");

        // Local ledger remains standard UsageEvent NDJSON without traceparent fields.
        let local = fs::read_to_string(&ledger).unwrap();
        let parsed: UsageEvent = serde_json::from_str(local.trim()).unwrap();
        assert_eq!(parsed.tool, "eval");
    }
}
