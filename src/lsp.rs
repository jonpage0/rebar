//! Language Server Protocol client pool (`LspManager`), read-only `lsp`, and `lsp_rename`.
//!
//! Manages lazy, reusable stdio LSP clients keyed by `(language_family, root_dir)`, speaks
//! LSP JSON-RPC 2.0 (`Content-Length` framing), supports both LSP 3.17 pull diagnostics
//! (`textDocument/diagnostic`) and push diagnostics (`textDocument/publishDiagnostics`),
//! and implements previewable/applicable `lsp_rename` with rich source-snippet previews.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ast_grep_core::{Doc, Node};
use ast_grep_language::{LanguageExt, SupportLang};
use ignore::WalkBuilder;
use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyItem, CallHierarchyOutgoingCall, Diagnostic,
    DiagnosticSeverity, DocumentChangeOperation, DocumentChanges, DocumentSymbol,
    DocumentSymbolResponse, GotoDefinitionResponse, Hover, HoverContents, Location, MarkedString,
    NumberOrString, OneOf, Position, PublishDiagnosticsParams, Range, ResourceOp,
    SymbolInformation, SymbolKind, TextEdit, Url, WorkspaceEdit,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex, Notify, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::types::{RebarError, RebarResult, ToolResult};

mod reexports;
mod requests;
pub(crate) use requests::{batch, locate, status_for_file};

/// Read-only actions exposed by the `lsp` tool (used for MCP `tools/list` and runtime enforcement).
pub const LSP_READONLY_ACTIONS: &[&str] = &[
    "diagnostics",
    "definition",
    "type_definition",
    "implementation",
    "references",
    "hover",
    "symbols",
    "incoming_calls",
    "outgoing_calls",
    "impact",
    "locate",
    "status",
];

/// Return `true` when `action` is allowed on the read-only `lsp` tool.
pub fn is_readonly_action(action: &str) -> bool {
    LSP_READONLY_ACTIONS.contains(&action) || action == "typeDefinition"
}

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(20);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const EXIT_WAIT_TIMEOUT: Duration = Duration::from_millis(500);
const DIAGNOSTICS_WAIT_TIMEOUT: Duration = Duration::from_secs(8);
const DIAGNOSTICS_SETTLE_WINDOW: Duration = Duration::from_millis(250);
const PROGRESS_WAIT_TIMEOUT: Duration = Duration::from_secs(12);
const FLYCHECK_START_GRACE: Duration = Duration::from_millis(1_200);
const FLYCHECK_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const FLYCHECK_POST_END_SETTLE: Duration = Duration::from_millis(120);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_SHUTDOWN_WAIT: Duration = Duration::from_millis(500);
const PROBE_MAX_STDERR_BYTES: usize = 4_096;
const PROBE_MAX_NON_LSP_STDOUT_BYTES: usize = 2_048;
const MAX_LSP_FRAME_BYTES: usize = 64 * 1024 * 1024;
const STDERR_TAIL_LIMIT: usize = 4096;
const RENAME_PREVIEW_EDIT_LIMIT: usize = 40;
const DEFAULT_PREVIEW_ITEMS: usize = 50;
const REFERENCE_SNIPPET_LIMIT: usize = 50;
const SNIPPET_FILE_CACHE_LIMIT: usize = 200;
const IMPACT_DEFAULT_DEPTH: u32 = 1;
const IMPACT_MIN_DEPTH: u32 = 1;
const COVERAGE_SCAN_MAX_FILE_BYTES: u64 = 512 * 1024;
const COVERAGE_SCAN_MAX_FILES: usize = 10_000;
const COVERAGE_RETRY_OPEN_LIMIT: usize = 32;
const COVERAGE_LOOSE_TS_PRIME_LIMIT: usize = 64;
const COVERAGE_WARNING_FILE_LIMIT: usize = 25;
const COVERAGE_SKIP_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".output",
    ".turbo",
    ".svelte-kit",
    ".generated",
    "__pycache__",
    ".venv",
    "venv",
    "vendor",
];
const IMPACT_MAX_DEPTH: u32 = 4;
const IMPACT_DEFAULT_LIMIT: usize = 50;
const IMPACT_MAX_LIMIT: usize = 200;
const POST_EDIT_DIAGNOSTICS_LIMIT: usize = 30;

/// Arguments for the read-only `lsp` tool (excluding `workspace`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LspArgs {
    /// Read-only LSP action (one of [`LSP_READONLY_ACTIONS`]).
    pub action: String,
    /// File path relative to workspace or absolute. Pass `"*"` with `query` for workspace symbols.
    #[serde(default)]
    pub file: Option<String>,
    /// 1-based line number for position lookups.
    #[serde(default)]
    pub line: Option<u32>,
    /// Optional 1-based column number.
    #[serde(default)]
    pub column: Option<u32>,
    /// Symbol text on `line` used to resolve the column position.
    #[serde(default)]
    pub symbol: Option<String>,
    /// 1-based occurrence of `symbol` on `line` (defaults to 1).
    #[serde(default)]
    pub occurrence: Option<usize>,
    /// Workspace symbol query when `action == "symbols"` and `file == "*"`.
    #[serde(default)]
    pub query: Option<String>,
    /// Optional maximum number of results to return.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Optional traversal depth for `action == "impact"` (default 1, clamped 1..=4).
    #[serde(default)]
    pub depth: Option<u32>,
    /// Optional flag for `action == "impact"` enabling Tier 3 git co-change partners (default `true`).
    #[serde(default)]
    pub cochange: Option<bool>,
}

/// Arguments for the `lsp_rename` tool (excluding `workspace`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LspRenameArgs {
    /// Target file path relative to workspace or absolute.
    pub file: String,
    /// 1-based line number of the symbol.
    pub line: u32,
    /// Symbol text on `line`.
    pub symbol: String,
    /// New identifier name.
    pub new_name: String,
    /// Also rename unaliased public re-exports and their consumers in JS/TS.
    #[serde(default)]
    pub include_reexports: bool,
    /// Omit or pass `false` to preview; pass `true` to recompute and apply workspace edits.
    #[serde(default)]
    pub apply: bool,
    /// When `true` alongside `apply: true`, collect post-edit LSP diagnostics on touched files.
    #[serde(default)]
    pub diagnostics: bool,
    /// When `true` alongside `apply: true`, proceed even when the workspace coverage guard finds
    /// unlisted same-language files containing the symbol name in code (e.g. unrelated same-name
    /// locals or shadowed symbols). Default `false` refuses partial renames until verified.
    #[serde(default)]
    pub force: bool,
}

/// Detailed result returned by [`run_lsp_detailed`], optionally carrying a complete
/// structured dataset for persistence in the workspace result store.
#[derive(Debug, Clone)]
pub struct LspDetailedResult {
    pub tool_result: ToolResult,
    /// Optional structured dataset: `(summary, total_count, shown_count, truncated, full_text, items_json)`.
    pub stored: Option<(String, usize, usize, bool, String, serde_json::Value)>,
    /// Optional 0-based index of the first omitted item in `items_json` when the preview is
    /// non-contiguous (e.g. `impact` showing static callers 1..=50 plus trailing co-change partners).
    pub next_offset: Option<usize>,
}

impl LspDetailedResult {
    fn plain(tool_result: ToolResult) -> Self {
        Self {
            tool_result,
            stored: None,
            next_offset: None,
        }
    }
}

/// Disk mutation captured during an applied `lsp_rename` for transactional undo journaling.
#[derive(Debug, Clone)]
pub struct LspDiskMutation {
    pub original_path: PathBuf,
    pub new_path: Option<PathBuf>,
    pub before_bytes: Option<Vec<u8>>,
    pub before_mode: Option<u32>,
    pub after_hash: Option<String>,
    pub deleted: bool,
}

/// Detailed outcome returned by [`run_lsp_rename_detailed`].
#[derive(Debug, Clone)]
pub struct LspRenameOutcome {
    pub tool_result: ToolResult,
    pub mutations: Vec<LspDiskMutation>,
    pub touched_files: Vec<PathBuf>,
}

// =============================================================================
// Built-in Language Server Registry & Discovery
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LanguageFamily {
    TypeScript,
    Rust,
    Python,
    Go,
    Cpp,
    Swift,
    Zig,
}

impl LanguageFamily {
    const ALL: &'static [LanguageFamily] = &[
        LanguageFamily::TypeScript,
        LanguageFamily::Rust,
        LanguageFamily::Python,
        LanguageFamily::Go,
        LanguageFamily::Cpp,
        LanguageFamily::Swift,
        LanguageFamily::Zig,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::TypeScript => "typescript",
            Self::Rust => "rust",
            Self::Python => "python",
            Self::Go => "go",
            Self::Cpp => "cpp",
            Self::Swift => "swift",
            Self::Zig => "zig",
        }
    }

    fn display_name(self) -> &'static str {
        match self {
            Self::TypeScript => "TypeScript/JavaScript",
            Self::Rust => "Rust",
            Self::Python => "Python",
            Self::Go => "Go",
            Self::Cpp => "C/C++",
            Self::Swift => "Swift",
            Self::Zig => "Zig",
        }
    }

    fn root_markers(self) -> &'static [&'static str] {
        match self {
            Self::TypeScript => &["tsconfig.json", "jsconfig.json", "package.json"],
            Self::Rust => &["Cargo.toml", "rust-analyzer.toml"],
            Self::Python => &[
                "pyproject.toml",
                "pyrightconfig.json",
                "ty.toml",
                "setup.py",
                "setup.cfg",
                "requirements.txt",
            ],
            Self::Go => &["go.work", "go.mod"],
            Self::Cpp => &[
                "compile_commands.json",
                "CMakeLists.txt",
                ".clangd",
                "Makefile",
            ],
            Self::Swift => &[
                "Package.swift",
                "buildServer.json",
                ".bsp",
                "compile_commands.json",
                "compile_flags.txt",
            ],
            Self::Zig => &["build.zig", "build.zig.zon", "zls.json"],
        }
    }

    fn install_hint(self) -> &'static str {
        match self {
            Self::TypeScript => {
                "Install `tsrs`, project-local `effect-tsgo`, `tsgo`, `typescript@7+` (`tsc --lsp`), or `typescript-language-server` (override with `REBAR_TS_SERVER`)."
            }
            Self::Rust => "Run `rustup component add rust-analyzer`.",
            Self::Python => "Install `basedpyright-langserver`, `pyright-langserver`, or `ty`.",
            Self::Go => "Run `go install golang.org/x/tools/gopls@latest`.",
            Self::Cpp => "Install `clangd` (e.g. `xcode-select --install` on macOS).",
            Self::Swift => SWIFT_INSTALL_HINT,
            Self::Zig => "Install `zls` matching your Zig toolchain.",
        }
    }
}

#[derive(Debug, Clone)]
struct ServerCandidate {
    server_id: String,
    command: PathBuf,
    args: Vec<String>,
    init_options: Value,
    settings: Value,
}

pub(crate) const SWIFT_INSTALL_HINT: &str =
    "Install a Swift toolchain with sourcekit-lsp on PATH, or select Xcode with xcode-select on macOS.";

/// Respect an explicitly selected Swift toolchain on PATH. The system shim on
/// macOS resolves via the active developer directory, as does xcrun.
pub(crate) fn sourcekit_lsp_path() -> Option<PathBuf> {
    if let Ok(path) = which::which("sourcekit-lsp") {
        return Some(path);
    }
    #[cfg(target_os = "macos")]
    if let Ok((status, stdout, _)) = run_command_with_timeout_sync(
        Path::new("/usr/bin/xcrun"),
        &["--find", "sourcekit-lsp"],
        Duration::from_secs(3),
    ) {
        let path = PathBuf::from(stdout.trim());
        if status.success() && path.is_absolute() && path.is_file() {
            return Some(path);
        }
    }
    None
}

fn detect_language(path: &Path) -> Option<(LanguageFamily, &'static str)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "ts" | "mts" | "cts" => Some((LanguageFamily::TypeScript, "typescript")),
        "tsx" => Some((LanguageFamily::TypeScript, "typescriptreact")),
        "js" | "mjs" | "cjs" => Some((LanguageFamily::TypeScript, "javascript")),
        "jsx" => Some((LanguageFamily::TypeScript, "javascriptreact")),
        "rs" => Some((LanguageFamily::Rust, "rust")),
        "py" | "pyi" => Some((LanguageFamily::Python, "python")),
        "go" => Some((LanguageFamily::Go, "go")),
        "c" => Some((LanguageFamily::Cpp, "c")),
        "cpp" | "cc" | "cxx" | "h" | "hpp" | "hxx" | "hh" => Some((LanguageFamily::Cpp, "cpp")),
        "swift" => Some((LanguageFamily::Swift, "swift")),
        "zig" => Some((LanguageFamily::Zig, "zig")),
        _ => None,
    }
}

fn has_any_marker(dir: &Path, markers: &[&str]) -> bool {
    markers.iter().any(|m| dir.join(m).exists())
}

/// Walk upward from `target_file`'s parent directory to the nearest directory containing
/// one of `markers`, clamped at `cwd` when `target_file` is inside `cwd`.
fn find_project_root(target_file: &Path, cwd: &Path, markers: &[&str]) -> PathBuf {
    let norm_cwd = canonicalize_or_normalize(cwd);
    let norm_file = canonicalize_or_normalize(target_file);
    let start_dir = norm_file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| norm_cwd.clone());

    let clamped_to_cwd = start_dir.starts_with(&norm_cwd);
    let mut current = start_dir.as_path();

    loop {
        if has_any_marker(current, markers) {
            return current.to_path_buf();
        }
        if clamped_to_cwd && current == norm_cwd.as_path() {
            break;
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent,
            _ => break,
        }
    }

    if clamped_to_cwd {
        norm_cwd
    } else {
        start_dir
    }
}

fn package_json_has_workspaces(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    val.as_object()
        .and_then(|obj| obj.get("workspaces"))
        .is_some_and(|ws| {
            ws.as_array().is_some_and(|a| !a.is_empty())
                || ws
                    .as_object()
                    .and_then(|o| o.get("packages"))
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
        })
}

fn tsconfig_has_references(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    // Tolerate JSONC comments in tsconfig.json.
    if let Ok(val) = serde_json::from_str::<Value>(&text) {
        return val
            .as_object()
            .and_then(|obj| obj.get("references"))
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
    }
    text.contains("\"references\"") && text.contains('[')
}

fn is_ts_monorepo_root(dir: &Path) -> bool {
    const MONOREPO_MARKERS: &[&str] = &[
        "pnpm-workspace.yaml",
        "pnpm-workspace.yml",
        "turbo.json",
        "nx.json",
        "lerna.json",
        "rush.json",
        "tsconfig.base.json",
    ];
    if has_any_marker(dir, MONOREPO_MARKERS) {
        return true;
    }
    let pkg = dir.join("package.json");
    if pkg.is_file() && package_json_has_workspaces(&pkg) {
        return true;
    }
    let tsc = dir.join("tsconfig.json");
    if tsc.is_file() && tsconfig_has_references(&tsc) {
        return true;
    }
    false
}

fn cargo_toml_is_workspace(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    text.lines().any(|line| {
        let trimmed = line.trim();
        trimmed == "[workspace]" || trimmed.starts_with("[workspace.")
    })
}

/// Workspace-aware project root lookup for a [`LanguageFamily`].
///
/// For TypeScript/JavaScript monorepos (`pnpm-workspace.yaml`, `package.json` `workspaces`,
/// `turbo.json`, `nx.json`, `lerna.json`, `rush.json`, `tsconfig.base.json`, or root
/// `tsconfig.json` `references`), Rust Cargo workspaces (`[workspace]`), and Go workspaces
/// (`go.work`), resolves to the outermost workspace root up to `cwd` so cross-package
/// `references`, `impact`, and `lsp_rename` run inside a single language server instead of
/// isolated per-package servers.
fn find_project_root_for_family(family: LanguageFamily, target_file: &Path, cwd: &Path) -> PathBuf {
    let norm_cwd = canonicalize_or_normalize(cwd);
    let norm_file = canonicalize_or_normalize(target_file);
    let start_dir = norm_file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| norm_cwd.clone());
    let clamped_to_cwd = start_dir.starts_with(&norm_cwd);

    match family {
        LanguageFamily::TypeScript | LanguageFamily::Rust | LanguageFamily::Go => {
            let mut workspace_root: Option<PathBuf> = None;
            let mut nearest_marker: Option<PathBuf> = None;
            let mut current = start_dir.as_path();

            loop {
                if nearest_marker.is_none() && has_any_marker(current, family.root_markers()) {
                    nearest_marker = Some(current.to_path_buf());
                }
                let is_ws = match family {
                    LanguageFamily::TypeScript => is_ts_monorepo_root(current),
                    LanguageFamily::Rust => {
                        let cargo = current.join("Cargo.toml");
                        cargo.is_file() && cargo_toml_is_workspace(&cargo)
                    }
                    LanguageFamily::Go => current.join("go.work").is_file(),
                    _ => false,
                };
                if is_ws {
                    workspace_root = Some(current.to_path_buf());
                }
                if clamped_to_cwd && current == norm_cwd.as_path() {
                    break;
                }
                match current.parent() {
                    Some(parent) if parent != current => current = parent,
                    _ => break,
                }
            }

            if let Some(root) = workspace_root {
                return root;
            }
            if let Some(root) = nearest_marker {
                return root;
            }
            if clamped_to_cwd {
                norm_cwd
            } else {
                start_dir
            }
        }
        LanguageFamily::Swift => {
            // Prefer actual build settings over a directory-name hint. Keep
            // fallback iOS clients separate from macOS files in the same repo.
            let root = find_project_root(target_file, cwd, family.root_markers());
            if has_any_marker(&root, family.root_markers()) {
                return root;
            }
            start_dir
                .ancestors()
                .take_while(|dir| !clamped_to_cwd || dir.starts_with(&norm_cwd))
                .find(|dir| is_ios_root(dir))
                .map(Path::to_path_buf)
                .unwrap_or(root)
        }
        _ => find_project_root(target_file, cwd, family.root_markers()),
    }
}

/// Infer the enclosing repository or project root for an absolute file or directory path
/// when a caller omits `workspace`.
///
/// Walks upward from `target` (or its parent directory when `target` is a file), stopping at
/// a `.git` boundary (including worktree `.git` files) and never promoting `$HOME` or `/`
/// unless `target` itself is that directory. Outside a git repository, prefers the outermost
/// monorepo/workspace root (`pnpm-workspace.yaml`, `package.json` `workspaces`, `Cargo.toml`
/// `[workspace]`, `go.work`, etc.), then the nearest project marker, and finally `start_dir`.
pub(crate) fn infer_workspace_root_for_path(target: &Path) -> PathBuf {
    const PROJECT_MARKERS: &[&str] = &[
        "Cargo.toml",
        "Package.swift",
        "buildServer.json",
        ".bsp",
        "compile_flags.txt",
        "package.json",
        "tsconfig.json",
        "jsconfig.json",
        "pyproject.toml",
        "pyrightconfig.json",
        "ty.toml",
        "go.work",
        "go.mod",
        "build.zig",
        "CMakeLists.txt",
        "compile_commands.json",
        "Makefile",
    ];

    let norm_target = crate::edit::canonicalize_existing_or_ancestor(target);
    let start_dir = if norm_target.is_dir() {
        norm_target
    } else {
        norm_target
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(norm_target)
    };
    let canonical_home =
        dirs::home_dir().map(|h| crate::edit::canonicalize_existing_or_ancestor(&h));

    let mut git_root: Option<PathBuf> = None;
    let mut monorepo_root: Option<PathBuf> = None;
    let mut nearest_marker: Option<PathBuf> = None;
    let mut current = start_dir.as_path();

    loop {
        let is_fs_root = current.parent().is_none_or(|p| p == current);
        let is_home_ancestor = current != start_dir.as_path()
            && canonical_home
                .as_deref()
                .is_some_and(|home| home == current);
        if is_fs_root || is_home_ancestor {
            break;
        }

        if nearest_marker.is_none() && has_any_marker(current, PROJECT_MARKERS) {
            nearest_marker = Some(current.to_path_buf());
        }
        let is_cargo_ws = {
            let cargo = current.join("Cargo.toml");
            cargo.is_file() && cargo_toml_is_workspace(&cargo)
        };
        if is_ts_monorepo_root(current) || is_cargo_ws || current.join("go.work").is_file() {
            monorepo_root = Some(current.to_path_buf());
        }
        if current.join(".git").exists() {
            git_root = Some(current.to_path_buf());
            break;
        }

        match current.parent() {
            Some(parent) if parent != current => current = parent,
            _ => break,
        }
    }

    git_root
        .or(monorepo_root)
        .or(nearest_marker)
        .unwrap_or(start_dir)
}

/// Find the nearest directory containing `tsconfig.json` or `jsconfig.json` from `file_path`
/// upward, stopping at `stop_dir` (inclusive).
fn nearest_ts_config_dir(file_path: &Path, stop_dir: &Path) -> Option<PathBuf> {
    let norm_stop = canonicalize_or_normalize(stop_dir);
    let norm_file = canonicalize_or_normalize(file_path);
    let mut cur = norm_file.parent()?;
    let clamped = cur.starts_with(&norm_stop);
    loop {
        if cur.join("tsconfig.json").is_file() || cur.join("jsconfig.json").is_file() {
            return Some(cur.to_path_buf());
        }
        if clamped && cur == norm_stop.as_path() {
            break;
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent,
            _ => break,
        }
    }
    None
}

#[derive(Debug, Clone)]
struct FileSymbolMention {
    abs_path: PathBuf,
    rel_path: String,
    source_hash: [u8; 32],
    first_code: Option<String>,
    code_lines: Vec<u32>,
    text_only_lines: Vec<u32>,
}

#[derive(Debug, Clone, Default)]
struct WorkspaceSymbolScan {
    symbol: String,
    family: Option<LanguageFamily>,
    files: Vec<FileSymbolMention>,
    files_scanned: usize,
    files_skipped_oversized: usize,
    hit_file_cap: bool,
}

#[derive(Debug, Clone, Default)]
struct CoverageGuardReport {
    symbol: String,
    family: Option<LanguageFamily>,
    unlisted_code: Vec<FileSymbolMention>,
    unlisted_text_only: Vec<FileSymbolMention>,
    files_skipped_oversized: usize,
    hit_file_cap: bool,
}

impl CoverageGuardReport {
    fn has_any_notice(&self) -> bool {
        !self.unlisted_code.is_empty()
            || !self.unlisted_text_only.is_empty()
            || self.hit_file_cap
            || self.files_skipped_oversized > 0
    }
}

fn infer_coverage_support_lang(path: &Path) -> Option<SupportLang> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some(SupportLang::Rust),
        "swift" => Some(SupportLang::Swift),
        "ts" | "mts" | "cts" => Some(SupportLang::TypeScript),
        "tsx" => Some(SupportLang::Tsx),
        "js" | "jsx" | "mjs" | "cjs" => Some(SupportLang::JavaScript),
        "py" | "pyi" => Some(SupportLang::Python),
        "go" => Some(SupportLang::Go),
        "c" => Some(SupportLang::C),
        "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Some(SupportLang::Cpp),
        _ => None,
    }
}

fn is_text_literal_node_kind(kind: &str) -> bool {
    matches!(
        kind,
        "comment"
            | "line_comment"
            | "block_comment"
            | "doc_comment"
            | "string"
            | "string_literal"
            | "raw_string_literal"
            | "line_string_literal"
            | "multi_line_string_literal"
            | "multi_line_comment"
            | "string_content"
            | "string_fragment"
            | "interpreted_string_literal"
            | "char_literal"
            | "character_literal"
            | "template_string"
            | "template_chars"
            | "regex"
            | "regex_pattern"
            | "jsx_text"
    )
}

fn is_code_interpolation_node_kind(kind: &str) -> bool {
    matches!(
        kind,
        "template_substitution"
            | "interpolation"
            | "interpolated_expression"
            | "formatted_expression"
            | "jsx_expression"
    )
}

/// Descend from `root` to the deepest syntax node enclosing `byte_start..byte_end` and return
/// `true` if that occurrence lies inside a comment, string/template literal, regex, or JSX text
/// (while respecting `${...}` / `{...}` interpolations as code).
fn span_is_in_text_literal<D: Doc>(root: &Node<'_, D>, byte_start: usize, byte_end: usize) -> bool {
    let mut current = root.clone();
    let mut in_text = false;

    loop {
        let kind = current.kind();
        let kind_ref = kind.as_ref();
        if is_code_interpolation_node_kind(kind_ref) {
            in_text = false;
        } else if is_text_literal_node_kind(kind_ref) {
            in_text = true;
        }

        let next = current.children().find(|child| {
            let r = child.range();
            r.start <= byte_start && byte_end <= r.end && (r.start < r.end)
        });
        match next {
            Some(child) => current = child,
            None => break,
        }
    }

    in_text
}

/// Classify every whole-word occurrence of `symbol` in `content` into 1-based `code_lines` vs
/// `text_only_lines` (comments/strings), deduplicated per line.
fn classify_file_symbol_mentions(path: &Path, content: &str, symbol: &str) -> (Vec<u32>, Vec<u32>) {
    let mut occurrences: Vec<(usize, usize, u32)> = Vec::new();
    let mut line_start_byte = 0usize;
    for (idx, raw_line) in content.split_inclusive('\n').enumerate() {
        let line = raw_line
            .strip_suffix('\n')
            .unwrap_or(raw_line)
            .strip_suffix('\r')
            .unwrap_or(raw_line);
        if line.contains(symbol) {
            for rel_off in find_symbol_byte_offsets(line, symbol, false) {
                let start = line_start_byte + rel_off;
                let end = start + symbol.len();
                occurrences.push((start, end, (idx + 1) as u32));
            }
        }
        line_start_byte += raw_line.len();
    }
    if occurrences.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut code_lines = BTreeSet::new();
    let mut text_lines = BTreeSet::new();

    if let Some(lang) = infer_coverage_support_lang(path) {
        let grep = lang.ast_grep(content);
        let root = grep.root();
        for (start, end, line_1based) in occurrences {
            if span_is_in_text_literal(&root, start, end) {
                text_lines.insert(line_1based);
            } else {
                code_lines.insert(line_1based);
            }
        }
    } else {
        for (_, _, line_1based) in occurrences {
            code_lines.insert(line_1based);
        }
    }

    // Lines with at least one code mention belong exclusively in `code_lines`.
    for line in &code_lines {
        text_lines.remove(line);
    }

    (
        code_lines.into_iter().collect(),
        text_lines.into_iter().collect(),
    )
}

/// Scan `cwd` (respecting `.gitignore` and skipping build/vendor directories) for same-language
/// files containing `symbol` as a whole word, classifying code vs comment/string-only mentions.
async fn scan_workspace_symbol_mentions(
    cwd: &Path,
    family: LanguageFamily,
    symbol: &str,
    cancel: &CancellationToken,
) -> RebarResult<WorkspaceSymbolScan> {
    let norm_cwd = canonicalize_or_normalize(cwd);
    let sym = symbol.to_string();
    let cancel_clone = cancel.clone();

    tokio::task::spawn_blocking(move || {
        let mut scan = WorkspaceSymbolScan {
            symbol: sym.clone(),
            family: Some(family),
            ..WorkspaceSymbolScan::default()
        };

        let walker = WalkBuilder::new(&norm_cwd)
            .standard_filters(true)
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                    if let Some(name) = entry.file_name().to_str() {
                        if COVERAGE_SKIP_DIRS.contains(&name) {
                            return false;
                        }
                    }
                }
                true
            })
            .build();

        for entry_res in walker {
            if cancel_clone.is_cancelled() {
                return Err(RebarError::Cancelled(
                    "coverage scan cancelled.".to_string(),
                ));
            }
            let Ok(entry) = entry_res else {
                continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let path = entry.path();
            if detect_language(path).is_none_or(|(f, _)| f != family) {
                continue;
            }
            if scan.files_scanned >= COVERAGE_SCAN_MAX_FILES {
                scan.hit_file_cap = true;
                break;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.len() > COVERAGE_SCAN_MAX_FILE_BYTES {
                scan.files_skipped_oversized += 1;
                continue;
            }
            scan.files_scanned += 1;
            let Ok(content) = std::fs::read_to_string(path) else {
                continue;
            };
            if !content.contains(&sym) {
                continue;
            }
            let (code_lines, text_only_lines) = classify_file_symbol_mentions(path, &content, &sym);
            if code_lines.is_empty() && text_only_lines.is_empty() {
                continue;
            }
            let abs_path = canonicalize_or_normalize(path);
            let rel_path = format_rel_path(&abs_path, &norm_cwd);
            scan.files.push(FileSymbolMention {
                abs_path,
                rel_path,
                source_hash: sha256_bytes(&content),
                first_code: code_lines
                    .first()
                    .and_then(|line| content.lines().nth(*line as usize - 1))
                    .map(|line| clip_preview_text(line.trim())),
                code_lines,
                text_only_lines,
            });
        }

        scan.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        Ok(scan)
    })
    .await
    .map_err(|err| RebarError::Internal(format!("coverage scan task failed: {err}")))?
}

fn evaluate_coverage_guard(
    scan: &WorkspaceSymbolScan,
    covered_files: &HashSet<PathBuf>,
) -> CoverageGuardReport {
    let mut report = CoverageGuardReport {
        symbol: scan.symbol.clone(),
        family: scan.family,
        files_skipped_oversized: scan.files_skipped_oversized,
        hit_file_cap: scan.hit_file_cap,
        ..CoverageGuardReport::default()
    };

    for m in &scan.files {
        if covered_files.contains(&m.abs_path) {
            continue;
        }
        if !m.code_lines.is_empty() {
            report.unlisted_code.push(m.clone());
        } else if !m.text_only_lines.is_empty() {
            report.unlisted_text_only.push(m.clone());
        }
    }
    report
}

fn format_line_list(lines: &[u32]) -> String {
    const MAX_LINES: usize = 6;
    let shown: Vec<String> = lines
        .iter()
        .take(MAX_LINES)
        .map(std::string::ToString::to_string)
        .collect();
    let noun = if lines.len() == 1 { "line" } else { "lines" };
    if lines.len() > MAX_LINES {
        format!(
            "{noun} {}, +{} more",
            shown.join(", "),
            lines.len() - MAX_LINES
        )
    } else {
        format!("{noun} {}", shown.join(", "))
    }
}

fn format_coverage_guard_notice(
    report: &CoverageGuardReport,
    context_label: &str,
    server_id: &str,
    is_rename_preview: bool,
) -> Option<String> {
    if !report.has_any_notice() {
        return None;
    }

    let lang_label = report
        .family
        .map_or("same-language", LanguageFamily::display_name);
    let mut out = String::new();

    if !report.unlisted_code.is_empty() {
        let total = report.unlisted_code.len();
        let _ = write!(
            out,
            "Coverage warning ({context_label}): {total} other {lang_label} file(s) in this workspace contain `{}` in code but were not returned by `{server_id}` (could be unindexed/excluded files, cross-package references, or unrelated same-name symbols):",
            report.symbol
        );
        for (index, m) in report
            .unlisted_code
            .iter()
            .take(COVERAGE_WARNING_FILE_LIMIT)
            .enumerate()
        {
            let _ = write!(
                out,
                "\n  - {} ({})",
                m.rel_path,
                format_line_list(&m.code_lines)
            );
            if is_rename_preview && index < 4 {
                if let Some(sample) = &m.first_code {
                    let _ = write!(out, "  {sample}");
                }
            }
        }
        if total > COVERAGE_WARNING_FILE_LIMIT {
            let _ = write!(
                out,
                "\n  ... {} more unlisted file(s) not shown.",
                total - COVERAGE_WARNING_FILE_LIMIT
            );
        }
        if is_rename_preview {
            out.push_str(
                "\nApply requires `force: true` only after confirming every unlisted mention is unrelated.",
            );
        }
    }

    if !report.unlisted_text_only.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        let total = report.unlisted_text_only.len();
        let _ = write!(
            out,
            "Note: {total} other {lang_label} file(s) mention `{}` only in comments/strings:",
            report.symbol
        );
        for m in report
            .unlisted_text_only
            .iter()
            .take(COVERAGE_WARNING_FILE_LIMIT)
        {
            let _ = write!(
                out,
                "\n  - {} ({})",
                m.rel_path,
                format_line_list(&m.text_only_lines)
            );
        }
        if total > COVERAGE_WARNING_FILE_LIMIT {
            let _ = write!(
                out,
                "\n  ... {} more file(s) not shown.",
                total - COVERAGE_WARNING_FILE_LIMIT
            );
        }
    }

    if report.hit_file_cap || report.files_skipped_oversized > 0 {
        if !out.is_empty() {
            out.push('\n');
        }
        let mut parts = Vec::new();
        if report.hit_file_cap {
            parts.push(format!(
                "workspace scan capped at {COVERAGE_SCAN_MAX_FILES} files"
            ));
        }
        if report.files_skipped_oversized > 0 {
            parts.push(format!(
                "{} file(s) exceeded {} KiB scan limit",
                report.files_skipped_oversized,
                COVERAGE_SCAN_MAX_FILE_BYTES / 1024
            ));
        }
        let _ = write!(out, "Coverage scan disclosure: {}.", parts.join("; "));
    }

    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn format_rename_coverage_refusal(
    report: &CoverageGuardReport,
    new_name: &str,
    covered_count: usize,
    server_id: &str,
) -> String {
    let lang_label = report
        .family
        .map_or("same-language", LanguageFamily::display_name);
    let total = report.unlisted_code.len();
    let mut out = format!(
        "Refused to apply rename `{}` -> `{new_name}`: `{server_id}` edit covers {covered_count} file(s), but {total} other {lang_label} file(s) in this workspace contain `{}` in code:",
        report.symbol, report.symbol
    );
    for m in report
        .unlisted_code
        .iter()
        .take(COVERAGE_WARNING_FILE_LIMIT)
    {
        let _ = write!(
            out,
            "\n  - {} ({})",
            m.rel_path,
            format_line_list(&m.code_lines)
        );
    }
    if total > COVERAGE_WARNING_FILE_LIMIT {
        let _ = write!(
            out,
            "\n  ... {} more unlisted file(s) not shown.",
            total - COVERAGE_WARNING_FILE_LIMIT
        );
    }
    out.push_str(
        "\nNo files were modified. Inspect these files first (the server may have missed cross-package/excluded files, or they may be unrelated same-name symbols). Re-run `lsp_rename` with `apply: true` and `force: true` ONLY after confirming the unlisted mentions should not be renamed.",
    );
    out
}

fn workspace_edit_covered_files(edit: &WorkspaceEdit) -> HashSet<PathBuf> {
    let mut covered = HashSet::new();
    for op in extract_workspace_ops(edit) {
        match op {
            PlannedWorkspaceOp::TextEdits { uri, edits } if !edits.is_empty() => {
                if let Some(path) = url_to_path(&uri) {
                    covered.insert(canonicalize_or_normalize(&path));
                }
            }
            PlannedWorkspaceOp::CreateFile { uri, .. }
            | PlannedWorkspaceOp::DeleteFile { uri, .. } => {
                if let Some(path) = url_to_path(&uri) {
                    covered.insert(canonicalize_or_normalize(&path));
                }
            }
            PlannedWorkspaceOp::RenameFile {
                old_uri, new_uri, ..
            } => {
                if let Some(path) = url_to_path(&old_uri) {
                    covered.insert(canonicalize_or_normalize(&path));
                }
                if let Some(path) = url_to_path(&new_uri) {
                    covered.insert(canonicalize_or_normalize(&path));
                }
            }
            _ => {}
        }
    }
    covered
}

fn locations_covered_files(locations: &[Location]) -> HashSet<PathBuf> {
    let mut covered = HashSet::new();
    for loc in locations {
        if let Some(path) = url_to_path(&loc.uri) {
            covered.insert(canonicalize_or_normalize(&path));
        }
    }
    covered
}

fn resolve_query_symbol_name(
    text: &str,
    position: Position,
    symbol_arg: Option<&str>,
    occurrence: Option<usize>,
) -> Option<String> {
    symbol_arg
        .and_then(|spec| {
            parse_symbol_and_occurrence(spec, occurrence)
                .ok()
                .map(|(sym, _)| sym)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| extract_symbol_at_position(text, position))
        .filter(|s| is_bare_identifier(s))
}

fn find_local_executable(bin_dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = bin_dir.join(name);
    if direct.is_file() {
        return Some(direct);
    }
    #[cfg(windows)]
    {
        for ext in [".exe", ".cmd", ".bat"] {
            let candidate = bin_dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn collect_bundled_node_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent();
        for _ in 0..5 {
            let Some(dir) = cur else { break };
            let candidate = dir.join("node_modules").join(".bin");
            if candidate.is_dir() && seen.insert(candidate.clone()) {
                dirs.push(candidate);
            }
            cur = dir.parent();
        }
    }

    if let Ok(proc_cwd) = std::env::current_dir() {
        let candidate = proc_cwd.join("node_modules").join(".bin");
        if candidate.is_dir() && seen.insert(candidate.clone()) {
            dirs.push(candidate);
        }
    }

    dirs
}

fn parse_tsc_major_version(version_output: &str) -> Option<u32> {
    for token in version_output.split_whitespace() {
        if let Some((major_str, rest)) = token.split_once('.') {
            if rest.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                if let Ok(major) = major_str.parse::<u32>() {
                    return Some(major);
                }
            }
        }
    }
    None
}

/// Result of actively probing a candidate language server binary via an LSP `initialize` handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    Healthy { version: Option<String> },
    Broken { reason: String },
}

/// Environment variable allowing users to force a specific TypeScript LSP backend
/// (`auto`, `effect-tsgo`, `tsrs`, `tsgo`, `tsc`, `typescript-language-server`, or a binary path).
pub const TS_SERVER_ENV_VAR: &str = "REBAR_TS_SERVER";

/// Return the standard stdio LSP CLI arguments for a known language server binary name.
#[must_use]
pub fn lsp_probe_args_for_binary(binary_name: &str) -> &'static [&'static str] {
    match binary_name {
        "effect-tsgo" | "effect-tsgo-tsrs" => &["tsrs", "--lsp", "--stdio"],
        "tsrs" | "tsgo" | "tsc" | "tsc-lsp" => &["--lsp", "--stdio"],
        "typescript-language-server"
        | "basedpyright-langserver"
        | "basedpyright"
        | "pyright-langserver"
        | "pyright" => &["--stdio"],
        "ty" => &["server"],
        "gopls" => &["serve"],
        "rust-analyzer" | "clangd" | "sourcekit-lsp" | "zls" => &[],
        _ => &[],
    }
}

/// Structured report describing which TypeScript LSP server would be chosen for a project
/// directory and why (used by `rebar doctor`).
#[derive(Debug, Clone, Serialize)]
pub struct TypeScriptServerCandidateCheck {
    pub server_id: String,
    pub path: String,
    pub origin: String,
    pub healthy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TypeScriptServerSelection {
    pub project_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub override_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_server: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_version: Option<String>,
    pub reason: String,
    pub candidates_checked: Vec<TypeScriptServerCandidateCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TsServerOverride {
    Auto,
    Named(&'static str),
    Path(PathBuf),
}

fn parse_ts_server_override(raw: Option<&str>) -> RebarResult<TsServerOverride> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(TsServerOverride::Auto);
    };
    match trimmed.to_ascii_lowercase().as_str() {
        "auto" => Ok(TsServerOverride::Auto),
        "effect-tsgo" | "effect-tsgo-tsrs" => Ok(TsServerOverride::Named("effect-tsgo-tsrs")),
        "tsrs" => Ok(TsServerOverride::Named("tsrs")),
        "tsgo" => Ok(TsServerOverride::Named("tsgo")),
        "tsc" | "tsc-lsp" => Ok(TsServerOverride::Named("tsc-lsp")),
        "typescript-language-server" | "tsserver" => {
            Ok(TsServerOverride::Named("typescript-language-server"))
        }
        _ => {
            let candidate = PathBuf::from(trimmed);
            let looks_like_path = trimmed.contains('/')
                || trimmed.contains('\\')
                || trimmed.starts_with('.')
                || candidate.exists();
            if looks_like_path {
                Ok(TsServerOverride::Path(candidate))
            } else {
                Err(RebarError::InvalidInput(format!(
                    "Invalid {TS_SERVER_ENV_VAR}='{trimmed}'. Expected one of: auto, effect-tsgo, tsrs, tsgo, tsc, typescript-language-server, or a path to an executable."
                )))
            }
        }
    }
}

fn infer_ts_override_path_spec(path: &Path) -> (&'static str, &'static [&'static str], Value) {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if stem.starts_with("effect-tsgo") {
        ("effect-tsgo-tsrs", &["tsrs", "--lsp", "--stdio"], json!({}))
    } else if stem.starts_with("typescript-language-server") {
        (
            "typescript-language-server",
            &["--stdio"],
            json!({ "hostInfo": "rebar" }),
        )
    } else if stem.starts_with("tsrs") {
        ("tsrs", &["--lsp", "--stdio"], json!({}))
    } else if stem.starts_with("tsgo") {
        ("tsgo", &["--lsp", "--stdio"], json!({}))
    } else if stem.starts_with("tsc") {
        ("tsc-lsp", &["--lsp", "--stdio"], json!({}))
    } else {
        ("custom-ts-lsp", &["--lsp", "--stdio"], json!({}))
    }
}

fn collect_local_node_bin_dirs(root_dir: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    let norm_root = canonicalize_or_normalize(root_dir);
    let norm_cwd = canonicalize_or_normalize(cwd);

    // Walk from root_dir up to cwd (handling monorepo packages whose node_modules/.bin sits at workspace root).
    let mut cur = Some(norm_root.as_path());
    while let Some(dir) = cur {
        let nm = dir.join("node_modules").join(".bin");
        if nm.is_dir() && seen.insert(nm.clone()) {
            dirs.push(nm);
        }
        if dir == norm_cwd.as_path() || !dir.starts_with(&norm_cwd) {
            break;
        }
        cur = dir.parent();
    }

    let cwd_nm = norm_cwd.join("node_modules").join(".bin");
    if cwd_nm.is_dir() && seen.insert(cwd_nm.clone()) {
        dirs.push(cwd_nm);
    }

    dirs
}

/// Locate the native Rust `tsrs` executable packaged inside `@effect/tsgo-<os>-<arch>` under
/// `node_modules` (supporting both flat npm/yarn/bun and pnpm symlink store layouts).
///
/// Running the native `tsrs` binary directly avoids the Node.js `effect-tsgo` wrapper setting
/// `O_NONBLOCK` on inherited stdin fd 0 before `execve`, which causes `tsrs`'s blocking JSON-RPC
/// reader to exit with `Resource temporarily unavailable (os error 35)`.
fn resolve_effect_tsgo_native_tsrs(node_modules_dir: &Path) -> Option<PathBuf> {
    let platform_pkgs: &[&str] = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        &["tsgo-darwin-arm64"]
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        &["tsgo-darwin-x64"]
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        &["tsgo-linux-x64", "tsgo-linux-x64-musl"]
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        &["tsgo-linux-arm64", "tsgo-linux-arm64-musl"]
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        &["tsgo-win32-x64"]
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        &["tsgo-win32-arm64"]
    } else {
        &[]
    };
    if platform_pkgs.is_empty() {
        return None;
    }

    let bin_name = if cfg!(windows) { "tsrs.exe" } else { "tsrs" };
    let direct_scope = node_modules_dir.join("@effect");
    let mut scope_dirs = Vec::with_capacity(2);
    if let Ok(canon_pkg) = std::fs::canonicalize(direct_scope.join("tsgo")) {
        if let Some(pnpm_scope) = canon_pkg.parent() {
            scope_dirs.push(pnpm_scope.to_path_buf());
        }
    }
    if direct_scope.is_dir() && !scope_dirs.contains(&direct_scope) {
        scope_dirs.push(direct_scope);
    }

    for scope_dir in scope_dirs {
        for pkg in platform_pkgs {
            let artifacts_dir = scope_dir.join(pkg).join("artifacts").join("tsrs");
            let Ok(entries) = std::fs::read_dir(&artifacts_dir) else {
                continue;
            };
            let mut version_dirs: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            version_dirs.sort();
            version_dirs.reverse();
            for ver_dir in version_dirs {
                let candidate = ver_dir.join(bin_name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn find_effect_tsgo_tsrs_for_bin_dir(bin_dir: &Path) -> Option<(PathBuf, &'static [&'static str])> {
    if let Some(node_modules_dir) = bin_dir.parent() {
        if let Some(native_tsrs) = resolve_effect_tsgo_native_tsrs(node_modules_dir) {
            return Some((native_tsrs, &["--lsp", "--stdio"]));
        }
    }
    find_local_executable(bin_dir, "effect-tsgo")
        .map(|p| (p, &["tsrs", "--lsp", "--stdio"] as &[&str]))
}

#[derive(Debug, Clone)]
struct AnnotatedTsCandidate {
    candidate: ServerCandidate,
    origin: String,
}

fn discover_typescript_candidates_with_override(
    root_dir: &Path,
    cwd: &Path,
    override_raw: Option<&str>,
) -> RebarResult<Vec<AnnotatedTsCandidate>> {
    let override_spec = parse_ts_server_override(override_raw)?;
    let local_bin_dirs = collect_local_node_bin_dirs(root_dir, cwd);
    let bundled_bin_dirs = collect_bundled_node_bin_dirs();
    let ts_ls_init = json!({ "hostInfo": "rebar" });

    let mut out = Vec::new();
    let mut seen_paths = HashSet::new();
    let mut push_unique =
        |server_id: &str, command: PathBuf, args: &[&str], init_options: Value, origin: &str| {
            let dedup_key = (server_id.to_string(), canonicalize_or_normalize(&command));
            if seen_paths.insert(dedup_key) {
                out.push(AnnotatedTsCandidate {
                    candidate: ServerCandidate {
                        server_id: server_id.to_string(),
                        command,
                        args: args.iter().map(|s| (*s).to_string()).collect(),
                        init_options,
                        settings: json!({}),
                    },
                    origin: origin.to_string(),
                });
            }
        };

    match override_spec {
        TsServerOverride::Path(raw_path) => {
            let resolved = if raw_path.is_absolute() {
                raw_path
            } else {
                cwd.join(raw_path)
            };
            if !resolved.is_file() {
                return Err(RebarError::Unavailable(format!(
                    "{TS_SERVER_ENV_VAR} points to '{}', which does not exist or is not a file.",
                    resolved.display()
                )));
            }
            let (server_id, args, init_opts) = infer_ts_override_path_spec(&resolved);
            // If override points at `.../node_modules/.bin/effect-tsgo`, prefer the packaged
            // native `tsrs` binary directly so Node.js doesn't set O_NONBLOCK on stdin.
            if server_id == "effect-tsgo-tsrs" {
                if let Some(bin_dir) = resolved.parent() {
                    if bin_dir.file_name().is_some_and(|n| n == ".bin") {
                        if let Some(nm_dir) = bin_dir.parent() {
                            if let Some(native_tsrs) = resolve_effect_tsgo_native_tsrs(nm_dir) {
                                push_unique(
                                    server_id,
                                    native_tsrs,
                                    &["--lsp", "--stdio"],
                                    init_opts,
                                    &format!("override ({TS_SERVER_ENV_VAR})"),
                                );
                                return Ok(out);
                            }
                        }
                    }
                }
            }
            push_unique(
                server_id,
                resolved,
                args,
                init_opts,
                &format!("override ({TS_SERVER_ENV_VAR})"),
            );
            return Ok(out);
        }
        TsServerOverride::Named(forced_id) => {
            if forced_id == "effect-tsgo-tsrs" {
                for bin_dir in &local_bin_dirs {
                    if let Some((cmd, args)) = find_effect_tsgo_tsrs_for_bin_dir(bin_dir) {
                        push_unique(forced_id, cmd, args, json!({}), "project-local");
                    }
                }
                if let Ok(p) = which::which("effect-tsgo") {
                    push_unique(
                        forced_id,
                        p,
                        &["tsrs", "--lsp", "--stdio"],
                        json!({}),
                        "PATH",
                    );
                }
                return Ok(out);
            }
            let (bin_name, args, init_opts): (&str, &[&str], Value) = match forced_id {
                "tsrs" => ("tsrs", &["--lsp", "--stdio"], json!({})),
                "tsgo" => ("tsgo", &["--lsp", "--stdio"], json!({})),
                "tsc-lsp" => ("tsc", &["--lsp", "--stdio"], json!({})),
                "typescript-language-server" => (
                    "typescript-language-server",
                    &["--stdio"],
                    ts_ls_init.clone(),
                ),
                _ => unreachable!("validated by parse_ts_server_override"),
            };
            for bin_dir in &local_bin_dirs {
                if let Some(p) = find_local_executable(bin_dir, bin_name) {
                    push_unique(forced_id, p, args, init_opts.clone(), "project-local");
                }
            }
            if let Ok(p) = which::which(bin_name) {
                push_unique(forced_id, p, args, init_opts.clone(), "PATH");
            }
            for bin_dir in &bundled_bin_dirs {
                if let Some(p) = find_local_executable(bin_dir, bin_name) {
                    push_unique(forced_id, p, args, init_opts.clone(), "bundled");
                }
            }
            return Ok(out);
        }
        TsServerOverride::Auto => {}
    }

    // Default priority:
    // 1. Project-local `effect-tsgo` native `tsrs` (or `effect-tsgo tsrs --lsp --stdio`)
    // 2. Project-local `tsrs` (`tsrs --lsp --stdio`)
    // 3. `tsrs` on PATH (`tsrs --lsp --stdio`)
    // 4. Existing tsgo / tsc / typescript-language-server chain (project-local -> PATH -> bundled).
    for bin_dir in &local_bin_dirs {
        if let Some((cmd, args)) = find_effect_tsgo_tsrs_for_bin_dir(bin_dir) {
            push_unique("effect-tsgo-tsrs", cmd, args, json!({}), "project-local");
        }
        if let Some(p) = find_local_executable(bin_dir, "tsrs") {
            push_unique("tsrs", p, &["--lsp", "--stdio"], json!({}), "project-local");
        }
    }
    if let Ok(p) = which::which("tsrs") {
        push_unique("tsrs", p, &["--lsp", "--stdio"], json!({}), "PATH");
    }

    for bin_dir in &local_bin_dirs {
        if let Some(p) = find_local_executable(bin_dir, "tsgo") {
            push_unique("tsgo", p, &["--lsp", "--stdio"], json!({}), "project-local");
        }
        if let Some(p) = find_local_executable(bin_dir, "tsc") {
            push_unique(
                "tsc-lsp",
                p,
                &["--lsp", "--stdio"],
                json!({}),
                "project-local",
            );
        }
        if let Some(p) = find_local_executable(bin_dir, "typescript-language-server") {
            push_unique(
                "typescript-language-server",
                p,
                &["--stdio"],
                ts_ls_init.clone(),
                "project-local",
            );
        }
    }

    if let Ok(p) = which::which("tsgo") {
        push_unique("tsgo", p, &["--lsp", "--stdio"], json!({}), "PATH");
    }
    if let Ok(p) = which::which("tsc") {
        push_unique("tsc-lsp", p, &["--lsp", "--stdio"], json!({}), "PATH");
    }
    if let Ok(p) = which::which("typescript-language-server") {
        push_unique(
            "typescript-language-server",
            p,
            &["--stdio"],
            ts_ls_init.clone(),
            "PATH",
        );
    }

    for bin_dir in &bundled_bin_dirs {
        if let Some(p) = find_local_executable(bin_dir, "tsgo") {
            push_unique("tsgo", p, &["--lsp", "--stdio"], json!({}), "bundled");
        }
        if let Some(p) = find_local_executable(bin_dir, "tsc") {
            push_unique("tsc-lsp", p, &["--lsp", "--stdio"], json!({}), "bundled");
        }
        if let Some(p) = find_local_executable(bin_dir, "typescript-language-server") {
            push_unique(
                "typescript-language-server",
                p,
                &["--stdio"],
                ts_ls_init.clone(),
                "bundled",
            );
        }
    }

    Ok(out)
}

/// Resolve and actively probe which TypeScript language server Rebar would select for `project_dir`,
/// honoring `override_env` (`REBAR_TS_SERVER`) and explaining why (used by `rebar doctor`).
#[must_use]
pub fn resolve_typescript_server_for_project(
    project_dir: &Path,
    override_env: Option<&str>,
) -> TypeScriptServerSelection {
    let norm_dir = canonicalize_or_normalize(project_dir);
    let trimmed_override = override_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let candidates = match discover_typescript_candidates_with_override(
        &norm_dir,
        &norm_dir,
        trimmed_override.as_deref(),
    ) {
        Ok(c) => c,
        Err(err) => {
            return TypeScriptServerSelection {
                project_dir: norm_dir.display().to_string(),
                override_env: trimmed_override,
                selected_server: None,
                selected_path: None,
                selected_version: None,
                reason: err.to_string(),
                candidates_checked: Vec::new(),
            };
        }
    };

    if candidates.is_empty() {
        let reason = match trimmed_override {
            Some(ref ov) => format!(
                "override {TS_SERVER_ENV_VAR}={ov} matched no installed binary in {} or PATH",
                norm_dir.display()
            ),
            None => "no TypeScript language server found in project node_modules/.bin or PATH"
                .to_string(),
        };
        return TypeScriptServerSelection {
            project_dir: norm_dir.display().to_string(),
            override_env: trimmed_override,
            selected_server: None,
            selected_path: None,
            selected_version: None,
            reason,
            candidates_checked: Vec::new(),
        };
    }

    let mut checked = Vec::new();
    let mut skipped_broken = Vec::new();
    for item in candidates {
        let arg_refs: Vec<&str> = item.candidate.args.iter().map(String::as_str).collect();
        match probe_lsp_binary_sync(
            &item.candidate.server_id,
            &item.candidate.command,
            &arg_refs,
            &item.candidate.init_options,
        ) {
            ProbeOutcome::Healthy { version } => {
                let path_str = item.candidate.command.display().to_string();
                checked.push(TypeScriptServerCandidateCheck {
                    server_id: item.candidate.server_id.clone(),
                    path: path_str.clone(),
                    origin: item.origin.clone(),
                    healthy: true,
                    version: version.clone(),
                    error: None,
                });
                let reason = if let Some(ref ov) = trimmed_override {
                    if ov.eq_ignore_ascii_case("auto") {
                        format!(
                            "selected {} ({}) via default priority ({TS_SERVER_ENV_VAR}=auto)",
                            item.candidate.server_id, item.origin
                        )
                    } else {
                        format!("forced by {TS_SERVER_ENV_VAR}={ov} ({})", item.origin)
                    }
                } else if !skipped_broken.is_empty() {
                    format!(
                        "selected {} ({}) after higher-priority candidate(s) failed probe: {}",
                        item.candidate.server_id,
                        item.origin,
                        skipped_broken.join("; ")
                    )
                } else if matches!(
                    item.candidate.server_id.as_str(),
                    "effect-tsgo-tsrs" | "tsrs"
                ) {
                    format!(
                        "selected {} ({}) via default tsrs-first priority ({TS_SERVER_ENV_VAR} unset)",
                        item.candidate.server_id, item.origin
                    )
                } else {
                    format!(
                        "selected {} ({}) because neither project-local effect-tsgo nor tsrs was found ({TS_SERVER_ENV_VAR} unset)",
                        item.candidate.server_id, item.origin
                    )
                };
                return TypeScriptServerSelection {
                    project_dir: norm_dir.display().to_string(),
                    override_env: trimmed_override,
                    selected_server: Some(item.candidate.server_id),
                    selected_path: Some(path_str),
                    selected_version: version,
                    reason,
                    candidates_checked: checked,
                };
            }
            ProbeOutcome::Broken { reason } => {
                skipped_broken.push(format!("{} ({reason})", item.candidate.server_id));
                checked.push(TypeScriptServerCandidateCheck {
                    server_id: item.candidate.server_id,
                    path: item.candidate.command.display().to_string(),
                    origin: item.origin,
                    healthy: false,
                    version: None,
                    error: Some(reason),
                });
            }
        }
    }

    TypeScriptServerSelection {
        project_dir: norm_dir.display().to_string(),
        override_env: trimmed_override,
        selected_server: None,
        selected_path: None,
        selected_version: None,
        reason: format!(
            "all discovered TypeScript server candidates failed probe: {}",
            skipped_broken.join("; ")
        ),
        candidates_checked: checked,
    }
}

/// Return default LSP `initializationOptions` suitable for probing a known language server.
#[must_use]
pub fn lsp_probe_init_options_for_binary(binary_name: &str) -> Value {
    match binary_name {
        "typescript-language-server" => json!({ "hostInfo": "rebar" }),
        _ => json!({}),
    }
}

/// Collapse multiline stderr/stdout output into a concise single-line diagnostic excerpt.
fn compact_probe_output(raw: &str) -> String {
    let joined = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    const MAX_LEN: usize = 240;
    if joined.len() <= MAX_LEN {
        joined
    } else {
        let mut cut = MAX_LEN;
        while cut > 0 && !joined.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}...", &joined[..cut])
    }
}

/// Read up to `max_bytes` from `reader` while draining the remainder until EOF so the child never blocks.
fn drain_bounded_stream<R: std::io::Read>(mut reader: R, max_bytes: usize) -> String {
    let mut kept = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if kept.len() < max_bytes {
                    let take = (max_bytes - kept.len()).min(n);
                    kept.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

/// Run a short blocking command with a timeout (used for `--version` pre-checks).
pub(crate) fn run_command_with_timeout_sync(
    command: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<(std::process::ExitStatus, String, String), String> {
    let mut child = std::process::Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn: {err}"))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_handle = std::thread::spawn(move || {
        stdout_pipe.map_or_else(String::new, |r| {
            drain_bounded_stream(r, PROBE_MAX_STDERR_BYTES)
        })
    });
    let stderr_handle = std::thread::spawn(move || {
        stderr_pipe.map_or_else(String::new, |r| {
            drain_bounded_stream(r, PROBE_MAX_STDERR_BYTES)
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(format!("timed out after {}s", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(format!("failed waiting on process: {err}"));
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok((status, stdout, stderr))
}

enum SyncFrameRead {
    Frame(Vec<u8>),
    Eof,
    NonLsp(String),
}

fn read_lsp_frame_sync<R: std::io::BufRead>(reader: &mut R) -> SyncFrameRead {
    let mut content_length: Option<usize> = None;
    let mut saw_any_header = false;
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return SyncFrameRead::Eof,
            Ok(_) => {}
            Err(_) => return SyncFrameRead::Eof,
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_any_header {
                break;
            }
            continue;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = val.trim().parse::<usize>() {
                    content_length = Some(len);
                    saw_any_header = true;
                    continue;
                }
            } else if name.eq_ignore_ascii_case("content-type") {
                saw_any_header = true;
                continue;
            }
        }
        if !saw_any_header {
            // Child printed plain text instead of LSP headers (e.g. CLI error on stdout).
            let mut captured = line.clone();
            if captured.len() < PROBE_MAX_NON_LSP_STDOUT_BYTES {
                let rest = drain_bounded_stream(
                    reader,
                    PROBE_MAX_NON_LSP_STDOUT_BYTES.saturating_sub(captured.len()),
                );
                captured.push_str(&rest);
            }
            return SyncFrameRead::NonLsp(captured);
        }
    }

    let Some(len) = content_length else {
        return SyncFrameRead::NonLsp("missing Content-Length header".to_string());
    };
    if len > 4 * 1024 * 1024 {
        return SyncFrameRead::NonLsp(format!("oversized LSP frame ({len} bytes)"));
    }
    let mut body = vec![0u8; len];
    if reader.read_exact(&mut body).is_err() {
        return SyncFrameRead::Eof;
    }
    SyncFrameRead::Frame(body)
}

enum ProbeReaderOutcome {
    Healthy(Option<String>),
    InitError(String),
    NonLspOutput(String),
    Eof,
}

/// Actively probe a language server binary by running a real LSP `initialize` -> `shutdown` -> `exit`
/// handshake inside an empty temporary directory.
///
/// Catches broken shims (such as a `rustup` proxy with the `rust-analyzer` component missing),
/// incompatible compiler versions (such as `tsc` < 7 without `--lsp`), missing runtime libraries,
/// and hanging binaries.
pub fn probe_lsp_binary_sync(
    server_id: &str,
    command: &Path,
    args: &[&str],
    init_options: &Value,
) -> ProbeOutcome {
    // Fast pre-check for `tsc`: TypeScript < 7 lacks `--lsp --stdio` and fails with TS5023.
    if server_id == "tsc" || server_id == "tsc-lsp" {
        match run_command_with_timeout_sync(command, &["--version"], Duration::from_secs(3)) {
            Ok((status, stdout, stderr)) => {
                if !status.success() {
                    let detail = compact_probe_output(if !stderr.trim().is_empty() {
                        &stderr
                    } else {
                        &stdout
                    });
                    return ProbeOutcome::Broken {
                        reason: format_exit_reason(status, &detail),
                    };
                }
                if let Some(major) = parse_tsc_major_version(&stdout) {
                    if major < 7 {
                        let ver = compact_probe_output(&stdout);
                        return ProbeOutcome::Broken {
                            reason: format!(
                                "tsc ({ver}) does not support native --lsp (requires TypeScript 7+)"
                            ),
                        };
                    }
                }
            }
            Err(err) => {
                return ProbeOutcome::Broken { reason: err };
            }
        }
    }

    let tempdir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(err) => {
            return ProbeOutcome::Broken {
                reason: format!("failed creating probe tempdir: {err}"),
            };
        }
    };
    let root_uri = match path_to_url(tempdir.path()) {
        Ok(uri) => uri.to_string(),
        Err(err) => {
            return ProbeOutcome::Broken {
                reason: format!("failed encoding probe root URI: {err}"),
            };
        }
    };

    let mut child = match std::process::Command::new(command)
        .args(args)
        .current_dir(tempdir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            return ProbeOutcome::Broken {
                reason: format!("failed to spawn: {err}"),
            };
        }
    };

    let Some(mut child_stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return ProbeOutcome::Broken {
            reason: "failed to capture stdin".to_string(),
        };
    };
    let Some(child_stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return ProbeOutcome::Broken {
            reason: "failed to capture stdout".to_string(),
        };
    };
    let child_stderr = child.stderr.take();

    let stderr_handle = std::thread::spawn(move || {
        child_stderr.map_or_else(String::new, |r| {
            drain_bounded_stream(r, PROBE_MAX_STDERR_BYTES)
        })
    });

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "processId": std::process::id(),
            "rootUri": root_uri,
            "capabilities": {},
            "initializationOptions": init_options,
        }
    });
    if let Ok(body) = serde_json::to_vec(&init_req) {
        use std::io::Write as _;
        let frame = encode_lsp_frame(&body);
        let _ = child_stdin.write_all(&frame);
        let _ = child_stdin.flush();
    }

    let (tx, rx) = std::sync::mpsc::channel::<ProbeReaderOutcome>();
    let reader_handle = std::thread::spawn(move || {
        use std::io::Write as _;
        let mut reader = std::io::BufReader::new(child_stdout);
        let outcome = loop {
            match read_lsp_frame_sync(&mut reader) {
                SyncFrameRead::Eof => break ProbeReaderOutcome::Eof,
                SyncFrameRead::NonLsp(out) => break ProbeReaderOutcome::NonLspOutput(out),
                SyncFrameRead::Frame(body) => {
                    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                        continue;
                    };
                    if msg.get("id") == Some(&json!(1)) {
                        if let Some(err) = msg.get("error") {
                            break ProbeReaderOutcome::InitError(format!(
                                "LSP initialize error: {err}"
                            ));
                        }
                        if let Some(result) = msg.get("result") {
                            if result.get("capabilities").is_some() {
                                let version = result.get("serverInfo").and_then(|info| {
                                    info.get("version")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_string)
                                });
                                // Best-effort clean shutdown.
                                if let Ok(s_body) = serde_json::to_vec(&json!({
                                    "jsonrpc": "2.0",
                                    "id": 2,
                                    "method": "shutdown",
                                    "params": Value::Null,
                                })) {
                                    let _ = child_stdin.write_all(&encode_lsp_frame(&s_body));
                                }
                                if let Ok(e_body) = serde_json::to_vec(&json!({
                                    "jsonrpc": "2.0",
                                    "method": "exit",
                                    "params": Value::Null,
                                })) {
                                    let _ = child_stdin.write_all(&encode_lsp_frame(&e_body));
                                }
                                let _ = child_stdin.flush();
                                drop(child_stdin);
                                break ProbeReaderOutcome::Healthy(version);
                            }
                        }
                        break ProbeReaderOutcome::InitError(
                            "LSP initialize response missing capabilities".to_string(),
                        );
                    }
                    // Reply null to any server->client request arriving before initialize completes.
                    if let (Some(req_id), Some(_)) = (msg.get("id"), msg.get("method")) {
                        if let Ok(resp) = serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": Value::Null,
                        })) {
                            let _ = child_stdin.write_all(&encode_lsp_frame(&resp));
                            let _ = child_stdin.flush();
                        }
                    }
                }
            }
        };
        let _ = tx.send(outcome);
    });

    let wait_or_kill = |child: &mut std::process::Child,
                        wait_budget: Duration|
     -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + wait_budget;
        loop {
            match child.try_wait() {
                Ok(Some(st)) => return Some(st),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                _ => {
                    let _ = child.kill();
                    return child.wait().ok();
                }
            }
        }
    };

    match rx.recv_timeout(PROBE_TIMEOUT) {
        Ok(ProbeReaderOutcome::Healthy(version)) => {
            let _ = wait_or_kill(&mut child, PROBE_SHUTDOWN_WAIT);
            let _ = reader_handle.join();
            let _ = stderr_handle.join();
            ProbeOutcome::Healthy { version }
        }
        Ok(ProbeReaderOutcome::InitError(msg)) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader_handle.join();
            let stderr = compact_probe_output(&stderr_handle.join().unwrap_or_default());
            let reason = if stderr.is_empty() {
                msg
            } else {
                format!("{msg} ({stderr})")
            };
            ProbeOutcome::Broken { reason }
        }
        Ok(ProbeReaderOutcome::NonLspOutput(out)) => {
            let status = wait_or_kill(&mut child, PROBE_SHUTDOWN_WAIT);
            let _ = reader_handle.join();
            let stderr = compact_probe_output(&stderr_handle.join().unwrap_or_default());
            let stdout_clean = compact_probe_output(&out);
            let detail = match (stderr.is_empty(), stdout_clean.is_empty()) {
                (false, false) => format!("{stderr} | {stdout_clean}"),
                (false, true) => stderr,
                (true, false) => stdout_clean,
                (true, true) => "unexpected non-LSP output".to_string(),
            };
            let reason = match status {
                Some(st) if !st.success() => format_exit_reason(st, &detail),
                _ => format!("non-LSP output: {detail}"),
            };
            ProbeOutcome::Broken { reason }
        }
        Ok(ProbeReaderOutcome::Eof) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            let status = wait_or_kill(&mut child, PROBE_SHUTDOWN_WAIT);
            let _ = reader_handle.join();
            let stderr = compact_probe_output(&stderr_handle.join().unwrap_or_default());
            let reason = match status {
                Some(st) if !st.success() => format_exit_reason(st, &stderr),
                _ if !stderr.is_empty() => {
                    format!("exited before LSP initialize response: {stderr}")
                }
                _ => "exited without LSP initialize response".to_string(),
            };
            ProbeOutcome::Broken { reason }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader_handle.join();
            let stderr = compact_probe_output(&stderr_handle.join().unwrap_or_default());
            let reason = if stderr.is_empty() {
                format!(
                    "timed out after {}s waiting for LSP initialize response",
                    PROBE_TIMEOUT.as_secs()
                )
            } else {
                format!(
                    "timed out after {}s waiting for LSP initialize response ({stderr})",
                    PROBE_TIMEOUT.as_secs()
                )
            };
            ProbeOutcome::Broken { reason }
        }
    }
}

fn format_exit_reason(status: std::process::ExitStatus, detail: &str) -> String {
    let code_label = match status.code() {
        Some(code) => format!("exited with status {code}"),
        None => "terminated by signal".to_string(),
    };
    if detail.is_empty() {
        code_label
    } else {
        format!("{code_label}: {detail}")
    }
}

/// Async wrapper around [`probe_lsp_binary_sync`] for use inside Tokio tasks.
pub async fn probe_lsp_binary(
    server_id: &str,
    command: &Path,
    args: &[String],
    init_options: &Value,
) -> ProbeOutcome {
    let sid = server_id.to_string();
    let cmd = command.to_path_buf();
    let owned_args = args.to_vec();
    let init = init_options.clone();
    tokio::task::spawn_blocking(move || {
        let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
        probe_lsp_binary_sync(&sid, &cmd, &arg_refs, &init)
    })
    .await
    .unwrap_or_else(|err| ProbeOutcome::Broken {
        reason: format!("probe task failed: {err}"),
    })
}

fn is_ios_root(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("ios"))
}

/// Read literal deployment settings only. Never evaluate a Podfile or podspec.
fn ios_deployment_target(root: &Path, sdk: &Path) -> Option<String> {
    let version = regex::Regex::new(r#"(?m)^\s*(?::ios\s*=>|platform\s+:ios\s*,|\w+\.ios\.deployment_target\s*=|\w+\.platform\s*=\s*:ios\s*,)\s*['"](\d+(?:\.\d+){0,2})['"]"#).ok()?;
    let mut specs = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|s| s == "podspec")
                || path.file_name().is_some_and(|s| s == "Podfile")
        })
        .collect::<Vec<_>>();
    specs.sort();
    for spec in specs {
        if let Some(v) = std::fs::read_to_string(spec)
            .ok()
            .and_then(|s| version.captures(&s).map(|c| c[1].to_owned()))
        {
            return Some(v);
        }
    }
    let settings: Value =
        serde_json::from_slice(&std::fs::read(sdk.join("SDKSettings.json")).ok()?).ok()?;
    settings["DefaultDeploymentTarget"]
        .as_str()
        .map(str::to_owned)
}

/// Only infer an entire directory when a literal CocoaPods pattern includes
/// every Swift file in it. Never execute Ruby or widen a nested source set.
fn podspec_includes_flat_swift(spec: &str) -> bool {
    static SOURCE_FILES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?m)^[ \t]*\w+\.(?:ios\.)?source_files[ \t]*=[ \t]*(?:'([^'\r\n]*)'|"([^"\r\n]*)")[ \t]*(?:#[^\n]*)?\r?$"#,
        )
        .expect("valid source_files pattern")
    });
    SOURCE_FILES.captures_iter(spec).any(|caps| {
        let (_, [pattern]) = caps.extract();
        if pattern == "*.swift" {
            return true;
        }
        // A flat mixed-language pod can declare, for example, '*.{swift,m}'.
        // The caller still passes only its .swift siblings to SourceKit.
        let Some(list) = pattern
            .strip_prefix("*.{")
            .and_then(|s| s.strip_suffix('}'))
        else {
            return false;
        };
        let mut swift = false;
        for ext in list.split(',') {
            if ext.is_empty() || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return false;
            }
            swift |= ext == "swift";
        }
        swift
    })
}

async fn swift_init_options(root: &Path) -> RebarResult<Value> {
    if !cfg!(target_os = "macos")
        || !is_ios_root(root)
        || has_any_marker(root, LanguageFamily::Swift.root_markers())
    {
        return Ok(json!({}));
    }
    let sdk = tokio::time::timeout(Duration::from_secs(5),
        Command::new("/usr/bin/xcrun").args(["--sdk", "iphonesimulator", "--show-sdk-path"])
            .kill_on_drop(true).output())
        .await.ok().and_then(Result::ok).filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|s| s.trim().to_owned()).filter(|p| Path::new(p).is_dir())
        .ok_or_else(|| RebarError::Unavailable(
            "Swift iOS file unchecked: xcrun could not resolve the iPhone Simulator SDK. Select Xcode or configure a build server.".into()))?;
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    let deployment = ios_deployment_target(root, Path::new(&sdk)).ok_or_else(||
        RebarError::Unavailable("Swift iOS file unchecked: could not resolve an iOS deployment target. Configure a build server.".into()))?;
    let mut flags = vec![
        "-target".to_owned(),
        format!("{arch}-apple-ios{deployment}-simulator"),
    ];
    // Only include siblings when the podspec declares the whole flat Swift source set.
    if let Ok(entries) = std::fs::read_dir(root) {
        let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        if paths.iter().any(|p| {
            p.extension().is_some_and(|e| e == "podspec")
                && std::fs::read_to_string(p).is_ok_and(|s| podspec_includes_flat_swift(&s))
        }) {
            flags.extend(
                paths
                    .iter()
                    .filter(|p| p.extension().is_some_and(|e| e == "swift") && p.is_file())
                    .map(|p| p.to_string_lossy().into_owned()),
            );
        }
    }
    Ok(json!({"fallbackBuildSystem": {
        "sdk": sdk,
        "swiftCompilerFlags": flags
    }}))
}

/// Some workspaces keep large local data stores next to Cargo.toml. Only
/// exclude a top-level .noindex directory if the project also ignores it.
/// Keep ordinary ignored Rust source and explicit workspace settings intact.
fn rust_init_options(root: &Path) -> Value {
    let ignore_file = root.join(".gitignore");
    if !ignore_file.is_file() || root.join("rust-analyzer.toml").is_file() {
        return json!({});
    }
    let (ignored, error) = ignore::gitignore::Gitignore::new(ignore_file);
    if error.is_some() {
        return json!({});
    }
    let mut exclude = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.ends_with(".noindex")
                && entry.file_type().is_ok_and(|t| t.is_dir())
                && ignored.matched(entry.path(), true).is_ignore()
            {
                exclude.push(name);
            }
        }
    }
    if exclude.is_empty() {
        json!({})
    } else {
        exclude.sort();
        json!({"files":{"exclude":exclude}})
    }
}

async fn discover_candidates(
    family: LanguageFamily,
    root_dir: &Path,
    cwd: &Path,
) -> RebarResult<Vec<ServerCandidate>> {
    let mut candidates = Vec::new();
    let mut seen_paths = HashSet::new();

    let mut push_unique =
        |server_id: &str, command: PathBuf, args: &[&str], init_options: Value, settings: Value| {
            let dedup_key = canonicalize_or_normalize(&command);
            if seen_paths.insert(dedup_key) {
                candidates.push(ServerCandidate {
                    server_id: server_id.to_string(),
                    command,
                    args: args.iter().map(|s| (*s).to_string()).collect(),
                    init_options,
                    settings,
                });
            }
        };

    match family {
        LanguageFamily::TypeScript => {
            let override_raw = std::env::var(TS_SERVER_ENV_VAR).ok();
            let ts_candidates = discover_typescript_candidates_with_override(
                root_dir,
                cwd,
                override_raw.as_deref(),
            )?;
            return Ok(ts_candidates.into_iter().map(|c| c.candidate).collect());
        }
        LanguageFamily::Rust => {
            if let Ok(p) = which::which("rust-analyzer") {
                push_unique(
                    "rust-analyzer",
                    p,
                    &[],
                    rust_init_options(root_dir),
                    json!({}),
                );
            }
        }
        LanguageFamily::Python => {
            let mut venv_dirs = Vec::new();
            for base in [root_dir, cwd] {
                for rel in [
                    ".venv/bin",
                    ".venv/Scripts",
                    "venv/bin",
                    "venv/Scripts",
                    ".env/bin",
                    ".env/Scripts",
                ] {
                    let dir = base.join(rel);
                    if dir.is_dir() && !venv_dirs.contains(&dir) {
                        venv_dirs.push(dir);
                    }
                }
            }

            let basedpyright_settings = json!({
                "basedpyright": {
                    "analysis": {
                        "autoSearchPaths": true,
                        "diagnosticMode": "openFilesOnly",
                        "useLibraryCodeForTypes": true
                    }
                }
            });
            let pyright_settings = json!({
                "python": {
                    "analysis": {
                        "autoSearchPaths": true,
                        "diagnosticMode": "openFilesOnly",
                        "useLibraryCodeForTypes": true
                    }
                }
            });

            let specs: &[(&str, &str, &[&str], &Value)] = &[
                (
                    "basedpyright",
                    "basedpyright-langserver",
                    &["--stdio"],
                    &basedpyright_settings,
                ),
                (
                    "pyright",
                    "pyright-langserver",
                    &["--stdio"],
                    &pyright_settings,
                ),
                ("ty", "ty", &["server"], &Value::Null),
            ];

            for (id, bin, args, settings) in specs {
                let effective_settings = if settings.is_null() {
                    json!({})
                } else {
                    (*settings).clone()
                };
                for dir in &venv_dirs {
                    if let Some(p) = find_local_executable(dir, bin) {
                        push_unique(id, p, args, json!({}), effective_settings.clone());
                    }
                }
                if let Ok(p) = which::which(bin) {
                    push_unique(id, p, args, json!({}), effective_settings);
                }
            }
        }
        LanguageFamily::Go => {
            for base in [root_dir, cwd] {
                let dir = base.join("bin");
                if let Some(p) = find_local_executable(&dir, "gopls") {
                    push_unique("gopls", p, &["serve"], json!({}), json!({}));
                }
            }
            if let Ok(p) = which::which("gopls") {
                push_unique("gopls", p, &["serve"], json!({}), json!({}));
            }
        }
        LanguageFamily::Cpp => {
            if let Ok(p) = which::which("clangd") {
                push_unique("clangd", p, &["--background-index"], json!({}), json!({}));
            }
        }
        LanguageFamily::Swift => {
            if let Some(path) = sourcekit_lsp_path() {
                push_unique(
                    "sourcekit-lsp",
                    path,
                    &[],
                    swift_init_options(root_dir).await?,
                    json!({}),
                );
            }
        }
        LanguageFamily::Zig => {
            if let Ok(p) = which::which("zls") {
                push_unique("zls", p, &[], json!({}), json!({}));
            }
        }
    }

    Ok(candidates)
}

// =============================================================================
// JSON-RPC 2.0 Content-Length Framing
// =============================================================================

/// Encode a JSON-RPC payload with an LSP `Content-Length` header.
fn encode_lsp_frame(body: &[u8]) -> Vec<u8> {
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut frame = Vec::with_capacity(header.len() + body.len());
    frame.extend_from_slice(header.as_bytes());
    frame.extend_from_slice(body);
    frame
}

/// Read one `Content-Length`-framed LSP message from an async buffered reader.
/// Returns `Ok(None)` on clean EOF before the start of a frame.
async fn read_lsp_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    let mut saw_any_header = false;
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            if !saw_any_header && content_length.is_none() {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Unexpected EOF while reading LSP headers",
            ));
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if let Some(len) = content_length {
                if len > MAX_LSP_FRAME_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("LSP frame exceeds maximum size ({len} bytes)"),
                    ));
                }
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body).await?;
                return Ok(Some(body));
            }
            // Ignore leading blank lines or non-protocol lines before a real header block.
            saw_any_header = false;
            continue;
        }

        saw_any_header = true;
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let parsed = value.trim().parse::<usize>().map_err(|err| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Invalid Content-Length header '{}': {err}", value.trim()),
                    )
                })?;
                content_length = Some(parsed);
            }
        }
    }
}

async fn write_json_message(writer: &Arc<Mutex<ChildStdin>>, message: &Value) -> RebarResult<()> {
    let body = serde_json::to_vec(message)?;
    let frame = encode_lsp_frame(&body);
    let mut guard = writer.lock().await;
    guard
        .write_all(&frame)
        .await
        .map_err(|err| RebarError::External(format!("Failed writing to LSP stdin: {err}")))?;
    guard
        .flush()
        .await
        .map_err(|err| RebarError::External(format!("Failed flushing LSP stdin: {err}")))?;
    Ok(())
}

// =============================================================================
// LSP Client & Manager Pool
// =============================================================================

#[derive(Debug, Clone)]
struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LSP error {}: {}", self.code, self.message)
    }
}

impl RpcError {
    fn is_method_not_found(&self) -> bool {
        let lower = self.message.to_ascii_lowercase();
        self.code == -32601
            || lower.contains("method not found")
            || lower.contains("unhandled method")
            || lower.contains("not supported")
    }

    fn is_content_modified(&self) -> bool {
        self.code == -32801
    }

    fn should_retrigger_diagnostic_pull(&self) -> bool {
        if self.code == -32801 {
            return true;
        }
        if self.code == -32802 {
            let explicitly_false = self
                .data
                .as_ref()
                .and_then(|d| d.get("retriggerRequest"))
                .and_then(Value::as_bool)
                == Some(false);
            return !explicitly_false;
        }
        false
    }
}

#[derive(Debug, Clone)]
struct PublishedDiagnosticsRecord {
    diagnostics: Vec<Diagnostic>,
    version: Option<i32>,
    revision: u64,
}

#[derive(Debug, Default)]
struct DiagnosticsStore {
    revision: u64,
    published: HashMap<String, PublishedDiagnosticsRecord>,
    pulled: HashMap<String, Vec<Diagnostic>>,
}

#[derive(Debug, Clone)]
struct OpenDocState {
    path: PathBuf,
    language_id: String,
    version: i32,
    content_hash: [u8; 32],
}

type RpcResponseTx = oneshot::Sender<Result<Value, RpcError>>;
type PendingRequestMap = HashMap<i64, RpcResponseTx>;
type ClientKey = (String, PathBuf);
type StartLockMap = HashMap<ClientKey, Arc<Mutex<()>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingFlycheck {
    min_completed_seq: u64,
    require_new_start_after: Option<u64>,
}

#[derive(Debug, Default)]
struct ProgressState {
    active: HashSet<String>,
    flycheck_active: HashSet<String>,
    flycheck_started_seq: u64,
    flycheck_completed_seq: u64,
    pending_flycheck: Option<PendingFlycheck>,
}

#[derive(Debug, Clone, Copy)]
struct ProgressSnapshot {
    flycheck_started_seq: u64,
    flycheck_completed_seq: u64,
}

#[derive(Debug, Clone)]
struct DiagnosticsReport {
    diagnostics: Vec<Diagnostic>,
    /// Present when the language server was still running a background check (e.g. rust-analyzer
    /// flycheck / `cargo check`) at timeout, so results may be incomplete.
    incomplete_reason: Option<String>,
    /// For Rust workspaces, other files in the same workspace that currently have compile errors
    /// when the requested file reported no `rustc` errors (Cargo skips downstream targets like
    /// binaries/tests when the library target fails to compile).
    workspace_blocking_errors: Vec<(String, usize)>,
}

fn is_flycheck_progress_token(token: &str) -> bool {
    token.to_ascii_lowercase().contains("flycheck")
}

struct LspClient {
    server_id: String,
    command_path: PathBuf,
    command_display: String,
    root_dir: PathBuf,
    language_family: LanguageFamily,
    writer: Arc<Mutex<ChildStdin>>,
    child: Mutex<Child>,
    next_id: AtomicI64,
    pending: Arc<Mutex<PendingRequestMap>>,
    diagnostics: Arc<Mutex<DiagnosticsStore>>,
    diagnostics_notify: Arc<Notify>,
    open_docs: Mutex<HashMap<String, OpenDocState>>,
    /// Distinct TypeScript/JavaScript `tsconfig.json`/`jsconfig.json` directories already primed
    /// with at least one `didOpen` document in this long-lived server process.
    primed_ts_projects: Mutex<HashSet<PathBuf>>,
    swift_index_ready: tokio::sync::OnceCell<bool>,
    server_capabilities: RwLock<Value>,
    dynamic_capabilities: Arc<Mutex<HashMap<String, String>>>,
    progress: Arc<Mutex<ProgressState>>,
    progress_notify: Arc<Notify>,
    alive: Arc<AtomicBool>,
    reader_task: std::sync::Mutex<Option<JoinHandle<()>>>,
    stderr_task: std::sync::Mutex<Option<JoinHandle<()>>>,
    stderr_tail: Arc<Mutex<String>>,
    settings: Value,
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        if let Some(handle) = self
            .reader_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
        if let Some(handle) = self
            .stderr_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

impl fmt::Debug for LspClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LspClient")
            .field("server_id", &self.server_id)
            .field("command", &self.command_display)
            .field("root_dir", &self.root_dir)
            .field("language_family", &self.language_family)
            .field("alive", &self.alive.load(Ordering::Acquire))
            .finish()
    }
}

impl LspClient {
    async fn spawn_and_initialize(
        candidate: &ServerCandidate,
        root_dir: &Path,
        family: LanguageFamily,
        cancel: &CancellationToken,
    ) -> RebarResult<Arc<Self>> {
        let mut child = Command::new(&candidate.command)
            .args(&candidate.args)
            .current_dir(root_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| {
                RebarError::Unavailable(format!(
                    "Failed to spawn LSP server '{}' ({}): {err}",
                    candidate.server_id,
                    candidate.command.display()
                ))
            })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            RebarError::Internal("LSP child stdin pipe was not captured.".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            RebarError::Internal("LSP child stdout pipe was not captured.".to_string())
        })?;
        let stderr = child.stderr.take();

        let writer = Arc::new(Mutex::new(stdin));
        let pending: Arc<Mutex<PendingRequestMap>> = Arc::new(Mutex::new(HashMap::new()));
        let diagnostics = Arc::new(Mutex::new(DiagnosticsStore::default()));
        let diagnostics_notify = Arc::new(Notify::new());
        let dynamic_capabilities = Arc::new(Mutex::new(HashMap::new()));
        let progress = Arc::new(Mutex::new(ProgressState::default()));
        let progress_notify = Arc::new(Notify::new());
        let alive = Arc::new(AtomicBool::new(true));
        let stderr_tail = Arc::new(Mutex::new(String::new()));

        let stderr_task = stderr.map(|err_stream| {
            let tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut reader = BufReader::new(err_stream);
                let mut buf = [0u8; 1024];
                loop {
                    match reader.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let chunk = String::from_utf8_lossy(&buf[..n]);
                            let mut guard = tail.lock().await;
                            guard.push_str(&chunk);
                            if guard.len() > STDERR_TAIL_LIMIT {
                                let trim_from = guard.len() - STDERR_TAIL_LIMIT;
                                let mut boundary = trim_from;
                                while boundary < guard.len() && !guard.is_char_boundary(boundary) {
                                    boundary += 1;
                                }
                                guard.drain(..boundary);
                            }
                        }
                    }
                }
            })
        });

        let root_uri = path_to_url(root_dir)?;
        let root_name = root_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace")
            .to_string();

        let reader_handle = {
            let writer = Arc::clone(&writer);
            let pending = Arc::clone(&pending);
            let diagnostics = Arc::clone(&diagnostics);
            let diagnostics_notify = Arc::clone(&diagnostics_notify);
            let dynamic_capabilities = Arc::clone(&dynamic_capabilities);
            let progress = Arc::clone(&progress);
            let progress_notify = Arc::clone(&progress_notify);
            let alive = Arc::clone(&alive);
            let stderr_tail = Arc::clone(&stderr_tail);
            let settings = candidate.settings.clone();
            let root_uri_str = root_uri.as_str().to_string();
            let root_name = root_name.clone();

            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout);
                loop {
                    let frame = match read_lsp_frame(&mut reader).await {
                        Ok(Some(bytes)) => bytes,
                        Ok(None) => break,
                        Err(_) => break,
                    };

                    let msg: Value = match serde_json::from_slice(&frame) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };

                    // Disambiguate on `method` FIRST: server request IDs live in their own
                    // ID space and can collide with our pending client request IDs.
                    if let Some(method) = msg.get("method").and_then(Value::as_str) {
                        if let Some(req_id) = msg.get("id").filter(|v| !v.is_null()).cloned() {
                            let params = msg.get("params").cloned().unwrap_or(Value::Null);
                            handle_server_request(
                                &writer,
                                &dynamic_capabilities,
                                &settings,
                                &root_uri_str,
                                &root_name,
                                req_id,
                                method,
                                params,
                            )
                            .await;
                        } else {
                            let params = msg.get("params").cloned().unwrap_or(Value::Null);
                            handle_server_notification(
                                &diagnostics,
                                &diagnostics_notify,
                                &progress,
                                &progress_notify,
                                method,
                                params,
                            )
                            .await;
                        }
                    } else if let Some(id_val) = msg.get("id") {
                        let maybe_id = id_val
                            .as_i64()
                            .or_else(|| id_val.as_str().and_then(|s| s.parse::<i64>().ok()));
                        if let Some(id) = maybe_id {
                            if let Some(tx) = pending.lock().await.remove(&id) {
                                if let Some(err_obj) = msg.get("error").filter(|v| !v.is_null()) {
                                    let code = err_obj
                                        .get("code")
                                        .and_then(Value::as_i64)
                                        .unwrap_or(-32603);
                                    let message = err_obj
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("Unknown LSP error")
                                        .to_string();
                                    let data = err_obj.get("data").cloned();
                                    let _ = tx.send(Err(RpcError {
                                        code,
                                        message,
                                        data,
                                    }));
                                } else {
                                    let result = msg.get("result").cloned().unwrap_or(Value::Null);
                                    let _ = tx.send(Ok(result));
                                }
                            }
                        }
                    }
                }

                let tail_text = stderr_tail.lock().await.trim().to_string();
                let exit_msg = if tail_text.is_empty() {
                    "LSP server connection closed unexpectedly.".to_string()
                } else {
                    format!("LSP server connection closed: {tail_text}")
                };

                {
                    let mut pending_guard = pending.lock().await;
                    alive.store(false, Ordering::Release);
                    for (_, tx) in pending_guard.drain() {
                        let _ = tx.send(Err(RpcError {
                            code: -32099,
                            message: exit_msg.clone(),
                            data: None,
                        }));
                    }
                }
                diagnostics_notify.notify_waiters();
                progress_notify.notify_waiters();
            })
        };

        let client = Arc::new(Self {
            server_id: candidate.server_id.clone(),
            command_path: canonicalize_or_normalize(&candidate.command),
            command_display: candidate.command.display().to_string(),
            root_dir: root_dir.to_path_buf(),
            language_family: family,
            writer,
            child: Mutex::new(child),
            next_id: AtomicI64::new(1),
            pending,
            diagnostics,
            diagnostics_notify,
            open_docs: Mutex::new(HashMap::new()),
            primed_ts_projects: Mutex::new(HashSet::new()),
            swift_index_ready: tokio::sync::OnceCell::new(),
            server_capabilities: RwLock::new(json!({})),
            dynamic_capabilities,
            progress,
            progress_notify,
            alive,
            reader_task: std::sync::Mutex::new(Some(reader_handle)),
            stderr_task: std::sync::Mutex::new(stderr_task),
            stderr_tail,
            settings: candidate.settings.clone(),
        });

        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri.as_str(),
            "rootPath": root_dir.to_string_lossy(),
            "workspaceFolders": [{
                "uri": root_uri.as_str(),
                "name": root_name,
            }],
            "capabilities": {
                "textDocument": {
                    "synchronization": {
                        "dynamicRegistration": false,
                        "willSave": false,
                        "willSaveWaitUntil": false,
                        "didSave": true
                    },
                    "hover": {
                        "dynamicRegistration": false,
                        "contentFormat": ["markdown", "plaintext"]
                    },
                    "definition": {
                        "dynamicRegistration": false,
                        "linkSupport": true
                    },
                    "typeDefinition": {
                        "dynamicRegistration": false,
                        "linkSupport": true
                    },
                    "implementation": {
                        "dynamicRegistration": false,
                        "linkSupport": true
                    },
                    "references": {
                        "dynamicRegistration": false
                    },
                    "documentSymbol": {
                        "dynamicRegistration": false,
                        "hierarchicalDocumentSymbolSupport": true
                    },
                    "callHierarchy": {
                        "dynamicRegistration": false
                    },
                    "rename": {
                        "dynamicRegistration": false,
                        "prepareSupport": true
                    },
                    "publishDiagnostics": {
                        "relatedInformation": true,
                        "versionSupport": true,
                        "codeDescriptionSupport": true,
                        "dataSupport": true
                    },
                    "diagnostic": {
                        "dynamicRegistration": true,
                        "relatedDocumentSupport": false
                    }
                },
                "workspace": {
                    "applyEdit": false,
                    "workspaceEdit": {
                        "documentChanges": true,
                        "resourceOperations": ["create", "rename", "delete"],
                        "failureHandling": "abort"
                    },
                    "configuration": true,
                    "workspaceFolders": true,
                    "symbol": {
                        "dynamicRegistration": false
                    }
                },
                "window": {
                    "workDoneProgress": true
                }
            },
            "initializationOptions": candidate.init_options
        });

        let init_res = client
            .request_raw("initialize", init_params, INITIALIZE_TIMEOUT, cancel)
            .await;

        match init_res {
            Ok(result) => {
                let caps = result
                    .get("capabilities")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                *client.server_capabilities.write().await = caps;
                if let Err(err) = client.notify("initialized", json!({})).await {
                    client.shutdown().await;
                    return Err(err);
                }
                let _ = client
                    .notify(
                        "workspace/didChangeConfiguration",
                        json!({ "settings": client.settings }),
                    )
                    .await;
                Ok(client)
            }
            Err(err) => {
                client.shutdown().await;
                Err(err)
            }
        }
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    async fn notify(&self, method: &str, params: Value) -> RebarResult<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        write_json_message(&self.writer, &msg).await
    }

    async fn request_rpc(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Result<Value, RpcError>, RebarError> {
        if cancel.is_cancelled() {
            return Err(RebarError::Cancelled(format!("LSP '{method}' cancelled.")));
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending_guard = self.pending.lock().await;
            if !self.is_alive() {
                drop(pending_guard);
                let tail = self.stderr_tail.lock().await.trim().to_string();
                return Err(RebarError::External(if tail.is_empty() {
                    format!("LSP server '{}' is no longer running.", self.server_id)
                } else {
                    format!("LSP server '{}' exited: {tail}", self.server_id)
                }));
            }
            pending_guard.insert(id, tx);
        }

        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });

        if let Err(err) = write_json_message(&self.writer, &msg).await {
            self.pending.lock().await.remove(&id);
            return Err(err);
        }

        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                self.pending.lock().await.remove(&id);
                let _ = self.notify("$/cancelRequest", json!({ "id": id })).await;
                Err(RebarError::Cancelled(format!("LSP '{method}' cancelled.")))
            }
            res = rx => {
                match res {
                    Ok(rpc_res) => Ok(rpc_res),
                    Err(_) => {
                        let mut tail = self.stderr_tail.lock().await.trim().to_string();
                        if tail.is_empty() {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            tail = self.stderr_tail.lock().await.trim().to_string();
                        }
                        if tail.is_empty() {
                            Err(RebarError::External(format!(
                                "LSP server '{}' closed while handling '{method}'.",
                                self.server_id
                            )))
                        } else {
                            Err(RebarError::External(format!(
                                "LSP server '{}' closed while handling '{method}': {}",
                                self.server_id,
                                compact_probe_output(&tail)
                            )))
                        }
                    }
                }
            }
            _ = tokio::time::sleep(timeout) => {
                self.pending.lock().await.remove(&id);
                let _ = self.notify("$/cancelRequest", json!({ "id": id })).await;
                Err(RebarError::External(format!(
                    "LSP request '{method}' on '{}' timed out after {}s.",
                    self.server_id,
                    timeout.as_secs()
                )))
            }
        }
    }

    async fn request_raw(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> RebarResult<Value> {
        let mut attempts = 0u32;
        loop {
            attempts += 1;
            match self
                .request_rpc(method, params.clone(), timeout, cancel)
                .await?
            {
                Ok(val) => return Ok(val),
                Err(rpc_err)
                    if rpc_err.is_content_modified() && method != "shutdown" && attempts < 6 =>
                {
                    let backoff_ms = match attempts {
                        1 => 150,
                        2 => 300,
                        3 => 500,
                        4 => 800,
                        _ => 1200,
                    };
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            return Err(RebarError::Cancelled(format!("LSP '{method}' cancelled.")));
                        }
                        _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    }
                    self.wait_for_progress_idle(Duration::from_secs(3), cancel)
                        .await;
                }
                Err(rpc_err) => {
                    return Err(RebarError::External(format!(
                        "{} ({}): {}",
                        self.server_id, method, rpc_err
                    )));
                }
            }
        }
    }

    async fn supports_capability(&self, cap_key: &str, dynamic_method: &str) -> bool {
        let static_supported = {
            let caps = self.server_capabilities.read().await;
            match caps.get(cap_key) {
                Some(Value::Bool(b)) => *b,
                Some(Value::Null) | None => false,
                Some(_) => true,
            }
        };
        if static_supported {
            return true;
        }
        let dyn_caps = self.dynamic_capabilities.lock().await;
        dyn_caps.values().any(|m| m == dynamic_method)
    }

    /// A newly opened SwiftPM package can return an empty diagnostic pull
    /// before its build settings and cross-file index become available. Wait
    /// once per process, after didOpen, without imposing a fixed sleep.
    async fn ensure_swift_index(&self, cancel: &CancellationToken) -> RebarResult<bool> {
        if self.language_family != LanguageFamily::Swift
            || !self.root_dir.join("Package.swift").is_file()
        {
            return Ok(true);
        }
        self.swift_index_ready
            .get_or_try_init(|| async {
                match self
                    .request_rpc(
                        "workspace/synchronize",
                        json!({"index":true}),
                        DEFAULT_REQUEST_TIMEOUT,
                        cancel,
                    )
                    .await?
                {
                    Ok(_) => Ok(true),
                    Err(err) if err.is_method_not_found() => Ok(false),
                    Err(err) => Err(RebarError::External(format!(
                        "SourceKit-LSP index synchronization failed: {err}"
                    ))),
                }
            })
            .await
            .copied()
    }

    async fn supports_pull_diagnostics(&self) -> bool {
        // SourceKit-LSP registers diagnostic pulls after the first didOpen.
        // The cold request must not wait for a publish that will never come.
        self.language_family == LanguageFamily::Swift
            || self
                .supports_capability("diagnosticProvider", "textDocument/diagnostic")
                .await
    }

    async fn save_includes_text(&self) -> bool {
        let caps = self.server_capabilities.read().await;
        caps.get("textDocumentSync")
            .and_then(|sync| sync.get("save"))
            .and_then(|save| save.get("includeText"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    async fn progress_snapshot(&self) -> ProgressSnapshot {
        let state = self.progress.lock().await;
        ProgressSnapshot {
            flycheck_started_seq: state.flycheck_started_seq,
            flycheck_completed_seq: state.flycheck_completed_seq,
        }
    }

    async fn wait_for_progress_idle(&self, budget: Duration, cancel: &CancellationToken) {
        let deadline = Instant::now() + budget;
        loop {
            let notified = self.progress_notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();

            let is_busy = !self.progress.lock().await.active.is_empty();
            if !is_busy || !self.is_alive() {
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = &mut notified => {}
                _ = tokio::time::sleep(remaining) => return,
            }
        }
    }

    async fn mark_rust_flycheck_pending(&self, triggered_by_save: bool) {
        if self.language_family != LanguageFamily::Rust {
            return;
        }
        let mut st = self.progress.lock().await;
        let require_new_start_after = if triggered_by_save && !st.flycheck_active.is_empty() {
            Some(st.flycheck_started_seq)
        } else {
            None
        };
        st.pending_flycheck = Some(PendingFlycheck {
            min_completed_seq: st.flycheck_completed_seq,
            require_new_start_after,
        });
    }

    /// Wait for `rust-analyzer` flycheck (`cargo check`) triggered by a save/open to finish so
    /// compiler-only errors (borrow checker, typeck, unused warnings) are never missed.
    ///
    /// Returns `Ok(None)` once flycheck finishes cleanly (or was not running / disabled after the
    /// start grace window), or `Ok(Some(reason))` if the check is still running at timeout.
    async fn wait_for_rust_flycheck(
        &self,
        before: ProgressSnapshot,
        expect_new_run: bool,
        cancel: &CancellationToken,
    ) -> RebarResult<Option<String>> {
        self.wait_for_rust_flycheck_with_timeouts(
            before,
            expect_new_run,
            FLYCHECK_START_GRACE,
            FLYCHECK_WAIT_TIMEOUT,
            FLYCHECK_POST_END_SETTLE,
            cancel,
        )
        .await
    }

    async fn wait_for_rust_flycheck_with_timeouts(
        &self,
        before: ProgressSnapshot,
        expect_new_run: bool,
        start_grace: Duration,
        wait_timeout: Duration,
        post_end_settle: Duration,
        cancel: &CancellationToken,
    ) -> RebarResult<Option<String>> {
        let pending_at_entry = self.progress.lock().await.pending_flycheck;
        let effective_expect = expect_new_run || pending_at_entry.is_some();
        let target_completed_seq = match pending_at_entry {
            Some(p) => p.min_completed_seq,
            None => before.flycheck_completed_seq,
        };
        let require_new_start_after = pending_at_entry.and_then(|p| p.require_new_start_after);

        let total_deadline = Instant::now() + wait_timeout;
        let mut idle_grace_since: Option<Instant> = None;
        let mut settled_since: Option<Instant> = None;

        loop {
            if cancel.is_cancelled() {
                return Err(RebarError::Cancelled("diagnostics cancelled.".to_string()));
            }

            let notified = self.progress_notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();

            if !self.is_alive() {
                let tail = compact_probe_output(&self.stderr_tail.lock().await);
                return Err(RebarError::External(if tail.is_empty() {
                    format!(
                        "LSP server '{}' exited before completing cargo check.",
                        self.server_id
                    )
                } else {
                    format!(
                        "LSP server '{}' exited before completing cargo check: {tail}",
                        self.server_id
                    )
                }));
            }

            let (active_empty, flycheck_empty, started_seq, completed_seq) = {
                let st = self.progress.lock().await;
                (
                    st.active.is_empty(),
                    st.flycheck_active.is_empty(),
                    st.flycheck_started_seq,
                    st.flycheck_completed_seq,
                )
            };

            let now = Instant::now();

            // Unchanged file and a prior flycheck already finished with nothing running now.
            if !effective_expect && flycheck_empty && completed_seq > 0 && active_empty {
                return Ok(None);
            }

            let start_satisfied = require_new_start_after.is_none_or(|s| started_seq > s);
            let finished_after_target =
                flycheck_empty && start_satisfied && completed_seq > target_completed_seq;

            // A flycheck completed after `target_completed_seq` and none is currently active: wait
            // a brief settle window so cancelled-and-restarted flychecks or in-flight
            // publishDiagnostics notifications arrive before we read the diagnostics store.
            if finished_after_target {
                idle_grace_since = None;
                match settled_since {
                    None => settled_since = Some(now),
                    Some(since) if now.duration_since(since) >= post_end_settle => {
                        let mut st = self.progress.lock().await;
                        if st.pending_flycheck == pending_at_entry {
                            st.pending_flycheck = None;
                        }
                        return Ok(None);
                    }
                    Some(_) => {}
                }
            } else {
                settled_since = None;
                let flycheck_in_progress = !flycheck_empty
                    || (started_seq > before.flycheck_started_seq && start_satisfied);
                if !flycheck_in_progress && active_empty {
                    // Server is completely idle and hasn't launched flycheck yet: allow
                    // `start_grace` for `didSave` -> `flycheck/0 begin`, then proceed
                    // (handles workspaces with `checkOnSave = false`).
                    match idle_grace_since {
                        None => idle_grace_since = Some(now),
                        Some(since) if now.duration_since(since) >= start_grace => {
                            let mut st = self.progress.lock().await;
                            if st.pending_flycheck == pending_at_entry {
                                st.pending_flycheck = None;
                            }
                            return Ok(None);
                        }
                        Some(_) => {}
                    }
                } else {
                    // Either flycheck is running or startup indexing (`Fetching`/`cachePriming`)
                    // is in progress: don't let startup indexing consume the start grace window.
                    idle_grace_since = None;
                }
            }

            if now >= total_deadline {
                let still_running = !flycheck_empty
                    || !active_empty
                    || (started_seq > before.flycheck_started_seq
                        && completed_seq <= target_completed_seq);
                if still_running {
                    let stage = if flycheck_empty {
                        "workspace indexing or startup"
                    } else {
                        "cargo check (flycheck)"
                    };
                    return Ok(Some(format!(
                        "{} {stage} is still running after {}s, results may be incomplete",
                        self.server_id,
                        wait_timeout.as_secs()
                    )));
                }
                return Ok(None);
            }

            let remaining = total_deadline.saturating_duration_since(now);
            let sleep_dur = if let Some(since) = settled_since {
                post_end_settle
                    .saturating_sub(now.duration_since(since))
                    .min(remaining)
            } else if let Some(since) = idle_grace_since {
                start_grace
                    .saturating_sub(now.duration_since(since))
                    .min(remaining)
            } else {
                Duration::from_millis(100).min(remaining)
            };

            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(RebarError::Cancelled("diagnostics cancelled.".to_string()));
                }
                _ = &mut notified => {}
                _ = tokio::time::sleep(sleep_dur) => {}
            }
        }
    }

    /// Ensure `file_path` is open and synchronized with its current disk content.
    /// Returns `(uri, version, changed_or_opened)`.
    async fn sync_file_from_disk(
        &self,
        file_path: &Path,
        language_id: &str,
        force_republish: bool,
    ) -> RebarResult<(Url, i32, bool)> {
        let content = tokio::fs::read_to_string(file_path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                RebarError::NotFound(format!("File not found: {}", file_path.display()))
            } else {
                RebarError::Io(err)
            }
        })?;
        self.sync_file_content(file_path, language_id, &content, force_republish)
            .await
    }

    /// Push explicit in-memory text for `file_path` to the LSP (`didOpen` or `didChange`).
    async fn sync_file_content(
        &self,
        file_path: &Path,
        language_id: &str,
        content: &str,
        force_republish: bool,
    ) -> RebarResult<(Url, i32, bool)> {
        let uri = path_to_url(file_path)?;
        let key = uri_norm_key(&uri);
        let hash = sha256_bytes(content);

        let mut docs = self.open_docs.lock().await;
        if let Some(existing) = docs.get_mut(&key) {
            if existing.content_hash == hash && !force_republish {
                return Ok((uri, existing.version, false));
            }
            existing.version += 1;
            let version = existing.version;
            existing.content_hash = hash;
            drop(docs);

            {
                let mut store = self.diagnostics.lock().await;
                store.published.remove(&key);
                store.pulled.remove(&key);
            }

            self.mark_rust_flycheck_pending(true).await;

            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri.as_str(), "version": version },
                    "contentChanges": [{ "text": content }]
                }),
            )
            .await?;

            let save_params = if self.save_includes_text().await {
                json!({ "textDocument": { "uri": uri.as_str() }, "text": content })
            } else {
                json!({ "textDocument": { "uri": uri.as_str() } })
            };
            let _ = self.notify("textDocument/didSave", save_params).await;

            Ok((uri, version, true))
        } else {
            let version = 1;
            docs.insert(
                key,
                OpenDocState {
                    path: file_path.to_path_buf(),
                    language_id: language_id.to_string(),
                    version,
                    content_hash: hash,
                },
            );
            drop(docs);

            let trigger_save_after_open = self.language_family == LanguageFamily::Rust
                && self.progress.lock().await.flycheck_completed_seq > 0;
            if self.language_family == LanguageFamily::Rust {
                self.mark_rust_flycheck_pending(trigger_save_after_open)
                    .await;
            }

            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri.as_str(),
                        "languageId": language_id,
                        "version": version,
                        "text": content
                    }
                }),
            )
            .await?;

            // For Rust (`rust-analyzer`), also notify `didSave` on initial open when a prior
            // flycheck has already finished so externally modified files trigger a fresh check.
            if trigger_save_after_open {
                let save_params = if self.save_includes_text().await {
                    json!({ "textDocument": { "uri": uri.as_str() }, "text": content })
                } else {
                    json!({ "textDocument": { "uri": uri.as_str() } })
                };
                let _ = self.notify("textDocument/didSave", save_params).await;
            }

            Ok((uri, version, true))
        }
    }

    /// Reconcile every already-open document against current disk contents so external
    /// edits (`block_edit`, `ast_edit`, or user writes) are never shadowed by stale overlays.
    /// Returns `true` if any open document changed or was closed.
    async fn reconcile_open_docs(&self, exclude_key: Option<&str>) -> bool {
        let mut any_changed = false;
        let snapshot: Vec<(String, PathBuf, String, [u8; 32])> = {
            let docs = self.open_docs.lock().await;
            docs.iter()
                .filter(|(k, _)| exclude_key != Some(k.as_str()))
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.path.clone(),
                        v.language_id.clone(),
                        v.content_hash,
                    )
                })
                .collect()
        };

        for (key, path, language_id, prev_hash) in snapshot {
            match tokio::fs::read_to_string(&path).await {
                Ok(content) => {
                    if sha256_bytes(&content) != prev_hash {
                        any_changed = true;
                        let _ = self
                            .sync_file_content(&path, &language_id, &content, false)
                            .await;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    any_changed = true;
                    if let Ok(uri) = path_to_url(&path) {
                        let _ = self
                            .notify(
                                "textDocument/didClose",
                                json!({ "textDocument": { "uri": uri.as_str() } }),
                            )
                            .await;
                    }
                    self.open_docs.lock().await.remove(&key);
                    let mut store = self.diagnostics.lock().await;
                    store.published.remove(&key);
                    store.pulled.remove(&key);
                }
                Err(_) => {}
            }
        }
        any_changed
    }

    /// For TypeScript/JavaScript monorepos (`tsrs` / `tsgo` load each package's `tsconfig.json`
    /// lazily on first open), prime every workspace package mentioning the queried symbol by
    /// opening one seed file per unprimed `tsconfig.json`/`jsconfig.json` directory (plus any
    /// loose mentioning files outside a config).
    async fn prime_ts_projects_for_scan(
        &self,
        scan: &WorkspaceSymbolScan,
        cancel: &CancellationToken,
    ) -> usize {
        if self.language_family != LanguageFamily::TypeScript {
            return 0;
        }
        let norm_root = canonicalize_or_normalize(&self.root_dir);
        let mut seeds: Vec<(PathBuf, &'static str)> = Vec::new();
        let mut loose_count = 0usize;

        {
            let mut primed = self.primed_ts_projects.lock().await;
            let open_docs = self.open_docs.lock().await;
            for mention in &scan.files {
                if mention.code_lines.is_empty() {
                    continue;
                }
                if !mention.abs_path.starts_with(&norm_root) {
                    continue;
                }
                let Some((_, lang_id)) = detect_language(&mention.abs_path) else {
                    continue;
                };
                if let Some(cfg_dir) = nearest_ts_config_dir(&mention.abs_path, &norm_root) {
                    if primed.insert(cfg_dir) {
                        seeds.push((mention.abs_path.clone(), lang_id));
                    }
                } else if loose_count < COVERAGE_LOOSE_TS_PRIME_LIMIT {
                    let already_open = path_to_url(&mention.abs_path)
                        .ok()
                        .is_some_and(|u| open_docs.contains_key(&uri_norm_key(&u)));
                    if !already_open {
                        loose_count += 1;
                        seeds.push((mention.abs_path.clone(), lang_id));
                    }
                }
            }
        }

        let mut opened = 0usize;
        for (path, lang_id) in seeds {
            if cancel.is_cancelled() {
                break;
            }
            if self
                .sync_file_from_disk(&path, lang_id, false)
                .await
                .is_ok()
            {
                opened += 1;
            }
        }
        if opened > 0 {
            self.wait_for_progress_idle(Duration::from_secs(3), cancel)
                .await;
        }
        opened
    }

    /// Open up to `COVERAGE_RETRY_OPEN_LIMIT` unlisted same-language files that are not yet open
    /// in this client so a single retry can catch excluded/inferred-project files or lazily
    /// loaded packages.
    async fn open_unlisted_files_for_retry(
        &self,
        unlisted: &[FileSymbolMention],
        cancel: &CancellationToken,
    ) -> usize {
        let norm_root = canonicalize_or_normalize(&self.root_dir);
        let mut to_open: Vec<(PathBuf, &'static str)> = Vec::new();

        {
            let open_docs = self.open_docs.lock().await;
            for mention in unlisted {
                if to_open.len() >= COVERAGE_RETRY_OPEN_LIMIT {
                    break;
                }
                if !mention.abs_path.starts_with(&norm_root) {
                    continue;
                }
                let Some((family, lang_id)) = detect_language(&mention.abs_path) else {
                    continue;
                };
                if family != self.language_family {
                    continue;
                }
                let already_open = path_to_url(&mention.abs_path)
                    .ok()
                    .is_some_and(|u| open_docs.contains_key(&uri_norm_key(&u)));
                if !already_open {
                    to_open.push((mention.abs_path.clone(), lang_id));
                }
            }
        }

        let mut opened = 0usize;
        for (path, lang_id) in to_open {
            if cancel.is_cancelled() {
                break;
            }
            if self
                .sync_file_from_disk(&path, lang_id, false)
                .await
                .is_ok()
            {
                opened += 1;
            }
        }
        if opened > 0 {
            self.wait_for_progress_idle(Duration::from_secs(3), cancel)
                .await;
        }
        opened
    }

    /// Close any open document at or under `target_path` (`didClose`) and clear its diagnostics.
    async fn close_open_docs_under(&self, target_path: &Path) {
        let norm_target = canonicalize_or_normalize(target_path);
        let to_close: Vec<(String, PathBuf)> = {
            let mut docs = self.open_docs.lock().await;
            let keys: Vec<String> = docs
                .iter()
                .filter(|(_, state)| {
                    let norm_doc = canonicalize_or_normalize(&state.path);
                    norm_doc == norm_target || norm_doc.starts_with(&norm_target)
                })
                .map(|(k, _)| k.clone())
                .collect();
            let mut removed = Vec::with_capacity(keys.len());
            for k in keys {
                if let Some(state) = docs.remove(&k) {
                    removed.push((k, state.path));
                }
            }
            removed
        };

        if to_close.is_empty() {
            return;
        }

        {
            let mut store = self.diagnostics.lock().await;
            for (key, _) in &to_close {
                store.published.remove(key);
                store.pulled.remove(key);
            }
        }

        for (_, path) in to_close {
            if let Ok(uri) = path_to_url(&path) {
                let _ = self
                    .notify(
                        "textDocument/didClose",
                        json!({ "textDocument": { "uri": uri.as_str() } }),
                    )
                    .await;
            }
        }
    }

    async fn diagnostics_revision(&self) -> u64 {
        self.diagnostics.lock().await.revision
    }

    /// Inspect other files in the same Rust workspace for compile errors that can prevent
    /// `cargo check` from compiling downstream targets (such as binaries/tests when `lib.rs` fails).
    async fn rust_workspace_blocking_errors(
        &self,
        target_key: &str,
        target_diags: &[Diagnostic],
        cwd: &Path,
    ) -> Vec<(String, usize)> {
        if self.language_family != LanguageFamily::Rust {
            return Vec::new();
        }
        // If `rustc` emitted any diagnostic (error or warning) on the target file itself,
        // rustc definitely compiled this target.
        let target_has_rustc_diag = target_diags.iter().any(|d| {
            d.source
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("rustc"))
        });
        if target_has_rustc_diag {
            return Vec::new();
        }

        let store = self.diagnostics.lock().await;
        let mut blocking: Vec<(String, usize)> = Vec::new();
        for (other_key, rec) in &store.published {
            if other_key == target_key {
                continue;
            }
            let err_count = rec
                .diagnostics
                .iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .count();
            if err_count > 0 {
                blocking.push((format_rel_path(Path::new(other_key), cwd), err_count));
            }
        }
        blocking.sort();
        blocking
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_diagnostics(
        &self,
        uri: &Url,
        expected_version: i32,
        min_revision: u64,
        before_progress: ProgressSnapshot,
        expect_flycheck_run: bool,
        batch_wait: Option<&tokio::sync::OnceCell<Option<String>>>,
        cwd: &Path,
        cancel: &CancellationToken,
    ) -> RebarResult<DiagnosticsReport> {
        let key = uri_norm_key(uri);

        // For Rust (`rust-analyzer`), `textDocument/diagnostic` only returns native rust-analyzer
        // diagnostics; `rustc` errors (borrow checker, typeck, warnings) arrive asynchronously via
        // `textDocument/publishDiagnostics` bracketed by `$/progress` `flycheck` tokens. Wait for
        // flycheck to finish BEFORE reading published diagnostics or pulling native diagnostics.
        let mut incomplete_reason = if self.language_family == LanguageFamily::Rust {
            let wait = || self.wait_for_rust_flycheck(before_progress, expect_flycheck_run, cancel);
            match batch_wait {
                Some(cell) => cell.get_or_try_init(wait).await?.clone(),
                None => wait().await?,
            }
        } else if !self.ensure_swift_index(cancel).await? {
            Some("SourceKit-LSP could not confirm SwiftPM index readiness".to_string())
        } else if self.language_family == LanguageFamily::Swift
            && !has_any_marker(&self.root_dir, LanguageFamily::Swift.root_markers())
        {
            Some(if cfg!(target_os="macos") && is_ios_root(&self.root_dir) {
                "iOS Simulator SDK fallback, no project build settings. Verify target, dependencies and signing with Xcode"
            } else {
                "standalone Swift without project build settings. Verify project dependencies and target separately"
            }.to_string())
        } else {
            None
        };

        // Prefer LSP 3.17 pull diagnostics when advertised (e.g. TypeScript 7 `tsrs` / `tsgo` / `tsc --lsp`,
        // and native rust-analyzer diagnostics merged with flycheck's published diagnostics).
        if self.supports_pull_diagnostics().await {
            if self.language_family != LanguageFamily::Rust {
                self.wait_for_progress_idle(PROGRESS_WAIT_TIMEOUT, cancel)
                    .await;
            }

            let deadline = Instant::now() + DIAGNOSTICS_WAIT_TIMEOUT;
            let mut pull_fallback = false;
            loop {
                if cancel.is_cancelled() {
                    return Err(RebarError::Cancelled("diagnostics cancelled.".to_string()));
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }

                match self
                    .request_rpc(
                        "textDocument/diagnostic",
                        json!({ "textDocument": { "uri": uri.as_str() } }),
                        remaining,
                        cancel,
                    )
                    .await?
                {
                    Ok(report) => {
                        if report.is_null() {
                            pull_fallback = true;
                            break;
                        }
                        let kind = report.get("kind").and_then(Value::as_str).unwrap_or("");
                        if kind == "full" {
                            let items_val =
                                report.get("items").cloned().unwrap_or_else(|| json!([]));
                            let pulled: Vec<Diagnostic> =
                                serde_json::from_value(items_val).unwrap_or_default();
                            let merged = {
                                let mut store = self.diagnostics.lock().await;
                                store.pulled.insert(key.clone(), pulled.clone());
                                let published = store
                                    .published
                                    .get(&key)
                                    .map(|r| r.diagnostics.clone())
                                    .unwrap_or_default();
                                merge_diagnostics(pulled, published)
                            };
                            let workspace_blocking_errors = self
                                .rust_workspace_blocking_errors(&key, &merged, cwd)
                                .await;
                            return Ok(DiagnosticsReport {
                                diagnostics: merged,
                                incomplete_reason,
                                workspace_blocking_errors,
                            });
                        } else if kind == "unchanged" {
                            let merged = {
                                let store = self.diagnostics.lock().await;
                                let pulled = store.pulled.get(&key).cloned().unwrap_or_default();
                                let published = store
                                    .published
                                    .get(&key)
                                    .map(|r| r.diagnostics.clone())
                                    .unwrap_or_default();
                                merge_diagnostics(pulled, published)
                            };
                            let workspace_blocking_errors = self
                                .rust_workspace_blocking_errors(&key, &merged, cwd)
                                .await;
                            return Ok(DiagnosticsReport {
                                diagnostics: merged,
                                incomplete_reason,
                                workspace_blocking_errors,
                            });
                        } else {
                            pull_fallback = true;
                            break;
                        }
                    }
                    Err(rpc_err) if rpc_err.should_retrigger_diagnostic_pull() => {
                        tokio::select! {
                            _ = cancel.cancelled() => {
                                return Err(RebarError::Cancelled("diagnostics cancelled.".to_string()));
                            }
                            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                        }
                    }
                    Err(rpc_err) if rpc_err.is_method_not_found() => {
                        pull_fallback = true;
                        break;
                    }
                    Err(rpc_err) => {
                        return Err(RebarError::External(format!(
                            "{} (textDocument/diagnostic): {rpc_err}",
                            self.server_id
                        )));
                    }
                }
            }

            if !pull_fallback {
                return Err(RebarError::External(format!(
                    "{} timed out after {}s waiting for pull diagnostics.",
                    self.server_id,
                    DIAGNOSTICS_WAIT_TIMEOUT.as_secs()
                )));
            }
        }

        // Push diagnostics (`textDocument/publishDiagnostics`) wait with settle window.
        let deadline = Instant::now() + DIAGNOSTICS_WAIT_TIMEOUT;
        let mut last_seen_rev: Option<u64> = None;
        let mut settled_since: Option<Instant> = None;

        loop {
            if cancel.is_cancelled() {
                return Err(RebarError::Cancelled("diagnostics cancelled.".to_string()));
            }

            let notified = self.diagnostics_notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();

            if !self.is_alive() {
                let maybe_fresh = {
                    let store = self.diagnostics.lock().await;
                    store
                        .published
                        .get(&key)
                        .filter(|r| r.revision > min_revision)
                        .map(|r| r.diagnostics.clone())
                };
                if let Some(diags) = maybe_fresh {
                    let workspace_blocking_errors =
                        self.rust_workspace_blocking_errors(&key, &diags, cwd).await;
                    return Ok(DiagnosticsReport {
                        diagnostics: diags,
                        incomplete_reason,
                        workspace_blocking_errors,
                    });
                }
                let tail = compact_probe_output(&self.stderr_tail.lock().await);
                return Err(RebarError::External(if tail.is_empty() {
                    format!(
                        "LSP server '{}' exited before publishing diagnostics.",
                        self.server_id
                    )
                } else {
                    format!(
                        "LSP server '{}' exited before publishing diagnostics: {tail}",
                        self.server_id
                    )
                }));
            }

            let maybe_record = {
                let store = self.diagnostics.lock().await;
                store.published.get(&key).cloned()
            };

            if let Some(record) = maybe_record {
                if record.revision > min_revision
                    && record.version.is_none_or(|v| v == expected_version)
                {
                    if record.version == Some(expected_version) {
                        let workspace_blocking_errors = self
                            .rust_workspace_blocking_errors(&key, &record.diagnostics, cwd)
                            .await;
                        return Ok(DiagnosticsReport {
                            diagnostics: record.diagnostics,
                            incomplete_reason,
                            workspace_blocking_errors,
                        });
                    }
                    let now = Instant::now();
                    if last_seen_rev != Some(record.revision) {
                        last_seen_rev = Some(record.revision);
                        settled_since = Some(now);
                    } else if let Some(since) = settled_since {
                        if now.duration_since(since) >= DIAGNOSTICS_SETTLE_WINDOW {
                            let workspace_blocking_errors = self
                                .rust_workspace_blocking_errors(&key, &record.diagnostics, cwd)
                                .await;
                            return Ok(DiagnosticsReport {
                                diagnostics: record.diagnostics,
                                incomplete_reason,
                                workspace_blocking_errors,
                            });
                        }
                    }
                }
            }

            let now = Instant::now();
            if now >= deadline {
                if !self
                    .diagnostics
                    .lock()
                    .await
                    .published
                    .get(&key)
                    .is_some_and(|r| {
                        r.revision > min_revision && r.version.is_none_or(|v| v == expected_version)
                    })
                {
                    return Err(RebarError::External(format!(
                        "{} timed out waiting for current diagnostics. File unchecked.",
                        self.server_id
                    )));
                }
                let still_busy = !self.progress.lock().await.active.is_empty();
                if still_busy && incomplete_reason.is_none() {
                    incomplete_reason = Some(format!(
                        "{} check is still running after {}s; results may be incomplete",
                        self.server_id,
                        DIAGNOSTICS_WAIT_TIMEOUT.as_secs()
                    ));
                }
                let diags = {
                    let store = self.diagnostics.lock().await;
                    store
                        .published
                        .get(&key)
                        .map(|r| r.diagnostics.clone())
                        .unwrap_or_default()
                };
                let workspace_blocking_errors =
                    self.rust_workspace_blocking_errors(&key, &diags, cwd).await;
                return Ok(DiagnosticsReport {
                    diagnostics: diags,
                    incomplete_reason,
                    workspace_blocking_errors,
                });
            }

            let sleep_dur = match settled_since {
                Some(since) => {
                    let settle_rem =
                        DIAGNOSTICS_SETTLE_WINDOW.saturating_sub(now.duration_since(since));
                    settle_rem.min(deadline.saturating_duration_since(now))
                }
                None => Duration::from_millis(100).min(deadline.saturating_duration_since(now)),
            };

            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(RebarError::Cancelled("diagnostics cancelled.".to_string()));
                }
                _ = &mut notified => {}
                _ = tokio::time::sleep(sleep_dur) => {}
            }
        }
    }

    async fn capability_summary(&self) -> Vec<&'static str> {
        let caps = self.server_capabilities.read().await;
        let checks = [
            ("definitionProvider", "definition"),
            ("typeDefinitionProvider", "type_definition"),
            ("implementationProvider", "implementation"),
            ("referencesProvider", "references"),
            ("hoverProvider", "hover"),
            ("documentSymbolProvider", "document_symbols"),
            ("workspaceSymbolProvider", "workspace_symbols"),
            ("callHierarchyProvider", "call_hierarchy"),
            ("renameProvider", "rename"),
            ("diagnosticProvider", "pull_diagnostics"),
        ];
        let mut out = Vec::new();
        for (key, label) in checks {
            let supported = match caps.get(key) {
                Some(Value::Bool(b)) => *b,
                Some(Value::Null) | None => false,
                Some(_) => true,
            };
            if supported {
                out.push(label);
            }
        }
        out
    }

    async fn shutdown(&self) {
        if self.is_alive() {
            let cancel = CancellationToken::new();
            let _ = self
                .request_rpc("shutdown", Value::Null, SHUTDOWN_TIMEOUT, &cancel)
                .await;
            let _ = self.notify("exit", Value::Null).await;
        }

        self.alive.store(false, Ordering::Release);

        {
            let mut child = self.child.lock().await;
            let exited = tokio::time::timeout(EXIT_WAIT_TIMEOUT, child.wait())
                .await
                .is_ok();
            if !exited {
                let _ = child.kill().await;
                let _ = tokio::time::timeout(EXIT_WAIT_TIMEOUT, child.wait()).await;
            }
        }

        if let Some(handle) = self
            .reader_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
        if let Some(handle) = self
            .stderr_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_server_request(
    writer: &Arc<Mutex<ChildStdin>>,
    dynamic_capabilities: &Arc<Mutex<HashMap<String, String>>>,
    settings: &Value,
    root_uri: &str,
    root_name: &str,
    id: Value,
    method: &str,
    params: Value,
) {
    let response = match method {
        "workspace/configuration" => {
            let items = params
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let results: Vec<Value> = if items.is_empty() {
                vec![json!({})]
            } else {
                items
                    .into_iter()
                    .map(|item| {
                        let section = item.get("section").and_then(Value::as_str).unwrap_or("");
                        if section.is_empty() {
                            if settings.is_object() {
                                settings.clone()
                            } else {
                                json!({})
                            }
                        } else {
                            settings.get(section).cloned().unwrap_or_else(|| json!({}))
                        }
                    })
                    .collect()
            };
            json!({ "jsonrpc": "2.0", "id": id, "result": results })
        }
        "workspace/workspaceFolders" => {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": [{ "uri": root_uri, "name": root_name }]
            })
        }
        "client/registerCapability" => {
            if let Some(regs) = params.get("registrations").and_then(Value::as_array) {
                let mut guard = dynamic_capabilities.lock().await;
                for reg in regs {
                    if let (Some(reg_id), Some(reg_method)) = (
                        reg.get("id").and_then(Value::as_str),
                        reg.get("method").and_then(Value::as_str),
                    ) {
                        guard.insert(reg_id.to_string(), reg_method.to_string());
                    }
                }
            }
            json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null })
        }
        "client/unregisterCapability" => {
            let unregs = params
                .get("unregisterations")
                .or_else(|| params.get("unregistrations"))
                .and_then(Value::as_array);
            if let Some(unregs) = unregs {
                let mut guard = dynamic_capabilities.lock().await;
                for reg in unregs {
                    if let Some(reg_id) = reg.get("id").and_then(Value::as_str) {
                        guard.remove(reg_id);
                    }
                }
            }
            json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null })
        }
        "window/workDoneProgress/create"
        | "window/showMessageRequest"
        | "workspace/semanticTokens/refresh"
        | "workspace/inlayHint/refresh"
        | "workspace/codeLens/refresh"
        | "workspace/codeAction/refresh"
        | "workspace/inlineValue/refresh"
        | "workspace/foldingRange/refresh"
        | "workspace/diagnostic/refresh" => {
            json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null })
        }
        "window/showDocument" => {
            json!({ "jsonrpc": "2.0", "id": id, "result": { "success": false } })
        }
        "workspace/applyEdit" => {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "applied": false, "failureReason": "Client manages workspace edits explicitly" }
            })
        }
        _ => {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            })
        }
    };

    // Spawn the response write so the reader loop never stalls on stdin backpressure.
    let writer = Arc::clone(writer);
    tokio::spawn(async move {
        let _ = write_json_message(&writer, &response).await;
    });
}

async fn handle_server_notification(
    diagnostics: &Arc<Mutex<DiagnosticsStore>>,
    diagnostics_notify: &Arc<Notify>,
    progress: &Arc<Mutex<ProgressState>>,
    progress_notify: &Arc<Notify>,
    method: &str,
    params: Value,
) {
    match method {
        "textDocument/publishDiagnostics" => {
            if let Ok(parsed) = serde_json::from_value::<PublishDiagnosticsParams>(params) {
                let key = uri_norm_key(&parsed.uri);
                let mut store = diagnostics.lock().await;
                store.revision += 1;
                let rev = store.revision;
                store.published.insert(
                    key,
                    PublishedDiagnosticsRecord {
                        diagnostics: parsed.diagnostics,
                        version: parsed.version,
                        revision: rev,
                    },
                );
                drop(store);
                diagnostics_notify.notify_waiters();
            }
        }
        "$/progress" => {
            let token = params
                .get("token")
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            let kind = params
                .get("value")
                .and_then(|v| v.get("kind"))
                .and_then(Value::as_str);
            match kind {
                Some("begin") => {
                    let mut guard = progress.lock().await;
                    guard.active.insert(token.clone());
                    if is_flycheck_progress_token(&token) {
                        guard.flycheck_active.insert(token);
                        guard.flycheck_started_seq += 1;
                    }
                    drop(guard);
                    progress_notify.notify_waiters();
                }
                Some("end") => {
                    let mut guard = progress.lock().await;
                    guard.active.remove(&token);
                    if is_flycheck_progress_token(&token) {
                        guard.flycheck_active.remove(&token);
                        guard.flycheck_completed_seq += 1;
                        if let Some(pending) = guard.pending_flycheck {
                            let start_ok = pending
                                .require_new_start_after
                                .is_none_or(|s| guard.flycheck_started_seq > s);
                            if guard.flycheck_active.is_empty()
                                && start_ok
                                && guard.flycheck_completed_seq > pending.min_completed_seq
                            {
                                guard.pending_flycheck = None;
                            }
                        }
                    }
                    drop(guard);
                    progress_notify.notify_waiters();
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Shared pool of running language server processes across workspace handles.
pub struct LspManager {
    clients: RwLock<HashMap<ClientKey, Arc<LspClient>>>,
    /// Candidates that crashed after initialization for `(family_id, norm_root, command_path)` —
    /// demoted behind healthy fallback candidates (e.g. `tsrs` segfault -> fall back to `tsgo`).
    crashed_candidates: RwLock<HashSet<(String, PathBuf, PathBuf)>>,
    start_locks: Mutex<StartLockMap>,
    shutting_down: AtomicBool,
}

impl Default for LspManager {
    fn default() -> Self {
        Self {
            clients: RwLock::new(HashMap::new()),
            crashed_candidates: RwLock::new(HashSet::new()),
            start_locks: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
        }
    }
}

impl fmt::Debug for LspManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LspManager").finish()
    }
}

impl LspManager {
    pub fn new() -> Self {
        Self::default()
    }

    async fn record_crashed_client(&self, client: &LspClient) {
        let key = (
            client.language_family.id().to_string(),
            canonicalize_or_normalize(&client.root_dir),
        );
        let crash_key = (key.0.clone(), key.1.clone(), client.command_path.clone());
        eprintln!(
            "rebar: LSP server '{}' ({}) exited unexpectedly; demoting for {} and falling back to next candidate.",
            client.server_id,
            client.command_display,
            client.root_dir.display()
        );
        self.crashed_candidates.write().await.insert(crash_key);
        let mut clients = self.clients.write().await;
        if clients
            .get(&key)
            .is_some_and(|existing| !existing.is_alive())
        {
            clients.remove(&key);
        }
    }

    async fn get_or_start_for_family(
        &self,
        family: LanguageFamily,
        root_dir: &Path,
        cwd: &Path,
        cancel: &CancellationToken,
    ) -> RebarResult<Arc<LspClient>> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(RebarError::Cancelled(
                "LSP manager is shutting down.".to_string(),
            ));
        }

        let norm_root = canonicalize_or_normalize(root_dir);
        let key = (family.id().to_string(), norm_root.clone());

        // Fast path: check existing live client.
        if let Some(existing) = self.clients.read().await.get(&key).cloned() {
            if existing.is_alive() {
                return Ok(existing);
            }
        }

        // Serialize cold-start per (language_family, root_dir), respecting cancellation.
        let lock = {
            let mut locks = self.start_locks.lock().await;
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(RebarError::Cancelled(
                    "LSP server startup cancelled.".to_string(),
                ));
            }
            guard = lock.lock() => guard,
        };

        if self.shutting_down.load(Ordering::Acquire) {
            return Err(RebarError::Cancelled(
                "LSP manager is shutting down.".to_string(),
            ));
        }

        // Re-check after acquiring per-key lock; if the previous server crashed, demote it
        // so the next candidate in the priority chain takes over automatically.
        if let Some(existing) = self.clients.read().await.get(&key).cloned() {
            if existing.is_alive() {
                return Ok(existing);
            }
            self.record_crashed_client(&existing).await;
        }

        let candidates = discover_candidates(family, &norm_root, cwd).await?;
        self.start_from_candidates(key, family, &candidates, &norm_root, cancel)
            .await
    }

    async fn start_from_candidates(
        &self,
        key: (String, PathBuf),
        family: LanguageFamily,
        candidates: &[ServerCandidate],
        norm_root: &Path,
        cancel: &CancellationToken,
    ) -> RebarResult<Arc<LspClient>> {
        if candidates.is_empty() {
            return Err(RebarError::Unavailable(format!(
                "No language server found for {}. {} Run `rebar doctor` to inspect detected servers.",
                family.display_name(),
                family.install_hint()
            )));
        }

        // Try non-crashed candidates first; only fall back to a previously crashed candidate if
        // every healthier fallback failed.
        let (preferred, demoted): (Vec<&ServerCandidate>, Vec<&ServerCandidate>) = {
            let crashed = self.crashed_candidates.read().await;
            candidates.iter().partition(|cand| {
                !crashed.contains(&(
                    key.0.clone(),
                    key.1.clone(),
                    canonicalize_or_normalize(&cand.command),
                ))
            })
        };
        let ordered: Vec<&ServerCandidate> = preferred.into_iter().chain(demoted).collect();

        let mut errors = Vec::new();
        for candidate in ordered {
            if self.shutting_down.load(Ordering::Acquire) || cancel.is_cancelled() {
                return Err(RebarError::Cancelled(
                    "LSP server startup cancelled.".to_string(),
                ));
            }
            let probe_args: Vec<String> = if candidate.server_id == "clangd" {
                Vec::new()
            } else {
                candidate.args.clone()
            };
            if let ProbeOutcome::Broken { reason } = probe_lsp_binary(
                &candidate.server_id,
                &candidate.command,
                &probe_args,
                &candidate.init_options,
            )
            .await
            {
                eprintln!(
                    "rebar: LSP candidate '{}' ({}) failed probe: {reason}",
                    candidate.server_id,
                    candidate.command.display()
                );
                errors.push(format!(
                    "{} ({}): {reason}",
                    candidate.server_id,
                    candidate.command.display()
                ));
                continue;
            }
            match LspClient::spawn_and_initialize(candidate, norm_root, family, cancel).await {
                Ok(client) => {
                    let aborted = {
                        let mut guard = self.clients.write().await;
                        if self.shutting_down.load(Ordering::Acquire) || cancel.is_cancelled() {
                            true
                        } else {
                            guard.insert(key, Arc::clone(&client));
                            false
                        }
                    };
                    if aborted {
                        client.shutdown().await;
                        return Err(RebarError::Cancelled(
                            "LSP server startup cancelled.".to_string(),
                        ));
                    }
                    return Ok(client);
                }
                Err(RebarError::Cancelled(msg)) => return Err(RebarError::Cancelled(msg)),
                Err(err) => {
                    eprintln!(
                        "rebar: LSP candidate '{}' ({}) failed to initialize: {err}",
                        candidate.server_id,
                        candidate.command.display()
                    );
                    errors.push(format!(
                        "{} ({}): {err}",
                        candidate.server_id,
                        candidate.command.display()
                    ));
                }
            }
        }

        Err(RebarError::Unavailable(format!(
            "Failed to start any {} language server ({}). {} Run `rebar doctor` to inspect detected servers.",
            family.display_name(),
            errors.join("; "),
            family.install_hint(),
        )))
    }

    async fn get_or_start_for_file(
        &self,
        file_path: &Path,
        cwd: &Path,
        cancel: &CancellationToken,
    ) -> RebarResult<(Arc<LspClient>, &'static str)> {
        let (family, language_id) = detect_language(file_path).ok_or_else(|| {
            RebarError::Unavailable(format!(
                "No built-in language server mapping for '{}'.",
                file_path.display()
            ))
        })?;
        let root_dir = find_project_root_for_family(family, file_path, cwd);
        let client = self
            .get_or_start_for_family(family, &root_dir, cwd, cancel)
            .await?;
        Ok((client, language_id))
    }

    async fn active_clients_snapshot(&self) -> Vec<Arc<LspClient>> {
        self.clients.read().await.values().cloned().collect()
    }

    /// Gracefully shut down all running language servers (called during MCP server shutdown).
    pub async fn shutdown_all(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let active: Vec<Arc<LspClient>> = {
            let mut guard = self.clients.write().await;
            guard.drain().map(|(_, client)| client).collect()
        };
        let mut tasks = Vec::with_capacity(active.len());
        for client in active {
            tasks.push(tokio::spawn(async move {
                client.shutdown().await;
            }));
        }
        for task in tasks {
            let _ = task.await;
        }
    }
}

// =============================================================================
// Path, URI, UTF-16, and Symbol Position Utilities
// =============================================================================

fn sha256_bytes(text: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher.finalize().into()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn read_file_mode(meta: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// Classify whether a relative or absolute source path looks like a test file.
///
/// Matches `/tests?/`, `^tests?/`, `/__tests__/`, `.test.`, `.spec.`, `_test.`,
/// and `test_` filename prefixes (case-insensitive, slash-normalized).
pub fn is_test_path(rel_path: &str) -> bool {
    let normalized = rel_path.replace('\\', "/").to_ascii_lowercase();
    let mut trimmed = normalized.as_str();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }

    let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return false;
    }

    // Check directory segments (`^tests?/`, `/tests?/`, `/__tests__/`).
    for &dir in &segments[..segments.len().saturating_sub(1)] {
        if matches!(dir, "test" | "tests" | "__tests__" | "__test__") {
            return true;
        }
    }

    // Check filename conventions (`.test.`, `.spec.`, `_test.`, `test_*`).
    if let Some(&file_name) = segments.last() {
        if file_name.contains(".test.")
            || file_name.contains(".spec.")
            || file_name.contains("_test.")
            || file_name.starts_with("test_")
            || file_name.ends_with("tests.swift")
        {
            return true;
        }
    }

    false
}

/// Extract the identifier token surrounding `pos` in `text`, if any.
fn extract_symbol_at_position(text: &str, pos: Position) -> Option<String> {
    let raw_line = text.split('\n').nth(pos.line as usize)?;
    let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
    let byte_idx = utf16_to_utf8_byte(line, pos.character);

    let mut start = byte_idx;
    for (idx, ch) in line[..byte_idx].char_indices().rev() {
        if is_ident_char(ch) {
            start = idx;
        } else {
            break;
        }
    }

    let mut end = byte_idx;
    for (rel_idx, ch) in line[byte_idx..].char_indices() {
        if is_ident_char(ch) {
            end = byte_idx + rel_idx + ch.len_utf8();
        } else {
            break;
        }
    }

    let token = &line[start..end];
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

fn position_in_range(pos: Position, range: Range) -> bool {
    let p = (pos.line, pos.character);
    let s = (range.start.line, range.start.character);
    let e = (range.end.line, range.end.character);
    p >= s && p <= e
}

fn ranges_overlap(a: Range, b: Range) -> bool {
    let a_start = (a.start.line, a.start.character);
    let a_end = (a.end.line, a.end.character);
    let b_start = (b.start.line, b.start.character);
    let b_end = (b.end.line, b.end.character);
    a_start <= b_end && b_start <= a_end
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_or_normalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path))
}

async fn resolve_target_file(cwd: &Path, raw_file: &str) -> RebarResult<PathBuf> {
    if raw_file.is_empty() {
        return Err(RebarError::InvalidInput(
            "file must be non-empty.".to_string(),
        ));
    }
    let candidate = if Path::new(raw_file).is_absolute() {
        PathBuf::from(raw_file)
    } else {
        cwd.join(raw_file)
    };
    let canonical = tokio::fs::canonicalize(&candidate).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            RebarError::NotFound(format!("File not found: {raw_file}"))
        } else {
            RebarError::Io(err)
        }
    })?;
    let meta = tokio::fs::metadata(&canonical).await?;
    if !meta.is_file() {
        return Err(RebarError::InvalidInput(format!(
            "Target is not a regular file: {raw_file}"
        )));
    }
    Ok(canonical)
}

fn path_to_url(path: &Path) -> RebarResult<Url> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Url::from_file_path(&abs).map_err(|()| {
        RebarError::InvalidInput(format!(
            "Cannot convert path to file:// URI: {}",
            abs.display()
        ))
    })
}

fn url_to_path(url: &Url) -> Option<PathBuf> {
    url.to_file_path().ok()
}

fn uri_norm_key(url: &Url) -> String {
    if let Some(path) = url_to_path(url) {
        let norm = canonicalize_or_normalize(&path);
        #[cfg(windows)]
        {
            return norm.to_string_lossy().to_ascii_lowercase();
        }
        #[cfg(not(windows))]
        {
            return norm.to_string_lossy().into_owned();
        }
    }
    url.as_str().to_string()
}

fn format_rel_path(path: &Path, cwd: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(cwd) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    let norm_path = canonicalize_or_normalize(path);
    let norm_cwd = canonicalize_or_normalize(cwd);
    if let Ok(rel) = norm_path.strip_prefix(&norm_cwd) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    path.to_string_lossy().replace('\\', "/")
}

fn format_url_rel(url: &Url, cwd: &Path) -> String {
    match url_to_path(url) {
        Some(path) => format_rel_path(&path, cwd),
        None => url.as_str().to_string(),
    }
}

/// Convert a UTF-8 byte offset within `line` into an LSP UTF-16 code-unit offset.
fn utf8_byte_to_utf16(line: &str, byte_idx: usize) -> u32 {
    let clamped = byte_idx.min(line.len());
    let mut utf16 = 0u32;
    for (idx, ch) in line.char_indices() {
        if idx >= clamped {
            break;
        }
        utf16 += ch.len_utf16() as u32;
    }
    utf16
}

/// Convert an LSP UTF-16 code-unit offset within `line` into a UTF-8 byte offset (clamped at EOL).
fn utf16_to_utf8_byte(line: &str, utf16_col: u32) -> usize {
    let mut utf16 = 0u32;
    for (idx, ch) in line.char_indices() {
        if utf16 >= utf16_col {
            return idx;
        }
        utf16 += ch.len_utf16() as u32;
    }
    line.len()
}

/// Strict variant returning `None` if `utf16_col` exceeds the line's UTF-16 length.
fn utf16_to_utf8_byte_strict(line: &str, utf16_col: u32) -> Option<usize> {
    let mut utf16 = 0u32;
    for (idx, ch) in line.char_indices() {
        if utf16 == utf16_col {
            return Some(idx);
        }
        if utf16 > utf16_col {
            // Landed inside a surrogate pair; snap to char boundary.
            return Some(idx);
        }
        utf16 += ch.len_utf16() as u32;
    }
    if utf16 == utf16_col {
        Some(line.len())
    } else {
        None
    }
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn is_bare_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(is_ident_char)
}

/// Parse `"name"` or `"name#N"` into `(symbol, occurrence)`.
/// Explicit `occurrence_override` takes precedence when `Some`.
fn parse_symbol_and_occurrence(
    spec: &str,
    occurrence_override: Option<usize>,
) -> RebarResult<(String, usize)> {
    if let Some(occ) = occurrence_override {
        if occ == 0 {
            return Err(RebarError::InvalidInput(
                "occurrence must be >= 1 (1-based).".to_string(),
            ));
        }
        return Ok((spec.to_string(), occ));
    }

    if let Some((head, tail)) = spec.rsplit_once('#') {
        if !head.is_empty() && !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
            let occ = tail.parse::<usize>().unwrap_or(1);
            if occ == 0 {
                return Err(RebarError::InvalidInput(
                    "symbol occurrence suffix must be >= 1.".to_string(),
                ));
            }
            return Ok((head.to_string(), occ));
        }
    }

    Ok((spec.to_string(), 1))
}

/// Find all UTF-8 byte offsets of `symbol` in `line`, enforcing identifier word boundaries
/// when `symbol` is a bare identifier.
fn find_symbol_byte_offsets(line: &str, symbol: &str, case_insensitive: bool) -> Vec<usize> {
    if symbol.is_empty() {
        return Vec::new();
    }
    let require_boundary = is_bare_identifier(symbol);
    let mut matches = Vec::new();

    if !case_insensitive {
        let mut from = 0;
        while from <= line.len().saturating_sub(symbol.len()) {
            let Some(rel) = line[from..].find(symbol) else {
                break;
            };
            let start = from + rel;
            let end = start + symbol.len();
            let boundary_ok = if require_boundary {
                let before_ok = line[..start]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !is_ident_char(c));
                let after_ok = line[end..].chars().next().is_none_or(|c| !is_ident_char(c));
                before_ok && after_ok
            } else {
                true
            };
            if boundary_ok {
                matches.push(start);
                from = end;
            } else {
                let step = line[start..].chars().next().map_or(1, char::len_utf8);
                from = start + step;
            }
        }
        return matches;
    }

    // Unicode-safe case-insensitive scan preserving exact UTF-8 byte offsets in `line`.
    let needle_chars: Vec<char> = symbol.chars().flat_map(char::to_lowercase).collect();
    if needle_chars.is_empty() {
        return Vec::new();
    }
    let line_chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut i = 0;
    while i < line_chars.len() {
        let start_byte = line_chars[i].0;
        let mut j = i;
        let mut k = 0;
        let mut matched = true;
        while k < needle_chars.len() {
            if j >= line_chars.len() {
                matched = false;
                break;
            }
            let lower_chunk: Vec<char> = line_chars[j].1.to_lowercase().collect();
            if k + lower_chunk.len() > needle_chars.len()
                || lower_chunk[..] != needle_chars[k..k + lower_chunk.len()]
            {
                matched = false;
                break;
            }
            k += lower_chunk.len();
            j += 1;
        }

        if matched {
            let boundary_ok = if require_boundary {
                let before_ok = i == 0 || !is_ident_char(line_chars[i - 1].1);
                let after_ok = j >= line_chars.len() || !is_ident_char(line_chars[j].1);
                before_ok && after_ok
            } else {
                true
            };
            if boundary_ok {
                matches.push(start_byte);
                i = j;
                continue;
            }
        }
        i += 1;
    }

    matches
}

/// Resolve an LSP 0-based `Position` (line, UTF-16 character) from file contents and user args.
fn resolve_position_in_text(
    text: &str,
    line_1based: Option<u32>,
    column_1based: Option<u32>,
    symbol_spec: Option<&str>,
    occurrence: Option<usize>,
) -> RebarResult<Position> {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();

    if let Some(line_num) = line_1based {
        if line_num == 0 || (line_num as usize) > lines.len() {
            return Err(RebarError::InvalidInput(format!(
                "line {} is out of range (file has {} lines).",
                line_num,
                lines.len()
            )));
        }
        let target_line = lines[(line_num - 1) as usize];

        if let Some(spec) = symbol_spec {
            let (sym, occ) = parse_symbol_and_occurrence(spec, occurrence)?;
            let mut offsets = find_symbol_byte_offsets(target_line, &sym, false);
            if offsets.is_empty() {
                offsets = find_symbol_byte_offsets(target_line, &sym, true);
            }
            if offsets.is_empty() {
                return Err(RebarError::NotFound(format!(
                    "Symbol '{sym}' not found on line {line_num}."
                )));
            }
            if occ > offsets.len() {
                return Err(RebarError::InvalidInput(format!(
                    "Symbol '{sym}' occurrence {occ} is out of bounds on line {line_num} (found {}).",
                    offsets.len()
                )));
            }
            let utf16_col = utf8_byte_to_utf16(target_line, offsets[occ - 1]);
            return Ok(Position {
                line: line_num - 1,
                character: utf16_col,
            });
        }

        if let Some(col) = column_1based {
            if col == 0 {
                return Err(RebarError::InvalidInput(
                    "column must be >= 1 (1-based).".to_string(),
                ));
            }
            return Ok(Position {
                line: line_num - 1,
                character: col - 1,
            });
        }

        let first_non_ws = target_line
            .char_indices()
            .find(|(_, c)| !c.is_whitespace())
            .map_or(0, |(idx, _)| idx);
        return Ok(Position {
            line: line_num - 1,
            character: utf8_byte_to_utf16(target_line, first_non_ws),
        });
    }

    // No line specified: allow locating `symbol` across the file.
    if let Some(spec) = symbol_spec {
        let (sym, occ) = parse_symbol_and_occurrence(spec, occurrence)?;
        for case_insensitive in [false, true] {
            let mut seen = 0usize;
            for (idx, line_text) in lines.iter().enumerate() {
                for byte_off in find_symbol_byte_offsets(line_text, &sym, case_insensitive) {
                    seen += 1;
                    if seen == occ {
                        return Ok(Position {
                            line: idx as u32,
                            character: utf8_byte_to_utf16(line_text, byte_off),
                        });
                    }
                }
            }
            if seen > 0 {
                return Err(RebarError::InvalidInput(format!(
                    "Symbol '{sym}' occurrence {occ} is out of bounds in file (found {seen})."
                )));
            }
        }
        return Err(RebarError::NotFound(format!(
            "Symbol '{sym}' not found in file."
        )));
    }

    Err(RebarError::InvalidInput(
        "Position lookup requires `line` (1-based) or `symbol`.".to_string(),
    ))
}

async fn resolve_position_in_file(
    file_path: &Path,
    line_1based: Option<u32>,
    column_1based: Option<u32>,
    symbol_spec: Option<&str>,
    occurrence: Option<usize>,
) -> RebarResult<Position> {
    let text = tokio::fs::read_to_string(file_path).await?;
    resolve_position_in_text(&text, line_1based, column_1based, symbol_spec, occurrence)
}

// =============================================================================
// Formatting Helpers
// =============================================================================

fn severity_rank(severity: Option<DiagnosticSeverity>) -> u8 {
    match severity {
        Some(s) if s == DiagnosticSeverity::ERROR => 1,
        Some(s) if s == DiagnosticSeverity::WARNING => 2,
        Some(s) if s == DiagnosticSeverity::INFORMATION => 3,
        Some(s) if s == DiagnosticSeverity::HINT => 4,
        _ => 1,
    }
}

fn severity_label(severity: Option<DiagnosticSeverity>) -> &'static str {
    match severity {
        Some(s) if s == DiagnosticSeverity::ERROR => "error",
        Some(s) if s == DiagnosticSeverity::WARNING => "warning",
        Some(s) if s == DiagnosticSeverity::INFORMATION => "info",
        Some(s) if s == DiagnosticSeverity::HINT => "hint",
        _ => "error",
    }
}

fn diagnostic_fingerprint(d: &Diagnostic) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}",
        d.range.start.line,
        d.range.start.character,
        d.range.end.line,
        d.range.end.character,
        d.source.as_deref().unwrap_or(""),
        d.message
    )
}

fn merge_diagnostics(primary: Vec<Diagnostic>, secondary: Vec<Diagnostic>) -> Vec<Diagnostic> {
    let mut seen = HashSet::new();
    let mut merged = Vec::with_capacity(primary.len() + secondary.len());
    for d in primary.into_iter().chain(secondary) {
        if seen.insert(diagnostic_fingerprint(&d)) {
            merged.push(d);
        }
    }
    merged
}

fn sort_diagnostics(diags: &mut [Diagnostic]) {
    diags.sort_by(|a, b| {
        severity_rank(a.severity)
            .cmp(&severity_rank(b.severity))
            .then_with(|| a.range.start.line.cmp(&b.range.start.line))
            .then_with(|| a.range.start.character.cmp(&b.range.start.character))
            .then_with(|| a.message.cmp(&b.message))
    });
}

fn diagnostic_code_string(code: Option<&NumberOrString>) -> Option<String> {
    match code {
        Some(NumberOrString::Number(n)) => Some(n.to_string()),
        Some(NumberOrString::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn diagnostic_to_json(d: &Diagnostic, rel_path: &str) -> Value {
    json!({
        "path": rel_path,
        "line": d.range.start.line.saturating_add(1),
        "column": d.range.start.character.saturating_add(1),
        "severity": severity_label(d.severity),
        "message": d.message.trim(),
        "code": diagnostic_code_string(d.code.as_ref()),
        "source": d.source.as_deref().filter(|s| !s.is_empty()),
    })
}

fn is_error_or_warning(severity: Option<DiagnosticSeverity>) -> bool {
    !matches!(
        severity,
        Some(s) if s == DiagnosticSeverity::INFORMATION || s == DiagnosticSeverity::HINT
    )
}

fn format_diagnostic_line(d: &Diagnostic, rel_path: &str) -> String {
    let line = d.range.start.line.saturating_add(1);
    let col = d.range.start.character.saturating_add(1);
    let sev = severity_label(d.severity);
    let source = d
        .source
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| format!("[{s}] "))
        .unwrap_or_default();
    let code = diagnostic_code_string(d.code.as_ref())
        .map(|c| format!(" ({c})"))
        .unwrap_or_default();
    let message = d.message.trim();
    format!("{rel_path}:{line}:{col} [{sev}] {source}{message}{code}")
}

fn format_post_edit_diagnostics(
    checked_files: usize,
    items: &[(String, Diagnostic)],
    unchecked: &[(String, String)],
    checked_servers: &[String],
) -> String {
    let mut filtered: Vec<(&str, &Diagnostic)> = items
        .iter()
        .filter(|(_, d)| is_error_or_warning(d.severity))
        .map(|(rel, d)| (rel.as_str(), d))
        .collect();

    filtered.sort_by(|(rel_a, a), (rel_b, b)| {
        severity_rank(a.severity)
            .cmp(&severity_rank(b.severity))
            .then_with(|| rel_a.cmp(rel_b))
            .then_with(|| a.range.start.line.cmp(&b.range.start.line))
            .then_with(|| a.range.start.character.cmp(&b.range.start.character))
            .then_with(|| a.message.cmp(&b.message))
    });

    let server_tag = if checked_servers.is_empty() {
        String::new()
    } else {
        format!(" [via {}]", checked_servers.join(", "))
    };

    let mut out = if checked_files == 0 && filtered.is_empty() {
        format!(
            "Diagnostics (post-edit): could not check {} file(s) (0 checked)",
            unchecked.len()
        )
    } else if filtered.is_empty() {
        format!(
            "Diagnostics (post-edit): 0 errors, 0 warnings across {checked_files} checked file(s){server_tag}."
        )
    } else {
        let mut errors = 0usize;
        let mut warnings = 0usize;
        for (_, d) in &filtered {
            if d.severity == Some(DiagnosticSeverity::WARNING) {
                warnings += 1;
            } else {
                errors += 1;
            }
        }
        let mut header = if checked_files == 0 {
            format!(
                "Diagnostics (post-edit): {errors} error(s), {warnings} warning(s) reported so far (0 fully checked){server_tag}"
            )
        } else {
            format!(
                "Diagnostics (post-edit): {errors} error(s), {warnings} warning(s) across {checked_files} checked file(s){server_tag}"
            )
        };
        let shown = filtered.len().min(POST_EDIT_DIAGNOSTICS_LIMIT);
        for (rel, d) in filtered.iter().take(shown) {
            let _ = write!(header, "\n  {}", format_diagnostic_line(d, rel));
        }
        if filtered.len() > shown {
            let _ = write!(
                header,
                "\n  ... {} more diagnostic(s) not shown.",
                filtered.len() - shown
            );
        }
        header
    };

    if !unchecked.is_empty() {
        if checked_files > 0 || !filtered.is_empty() {
            let _ = write!(
                out,
                "\nUnchecked file(s) ({} could not be checked):",
                unchecked.len()
            );
        }
        for (rel, reason) in unchecked {
            let _ = write!(out, "\n  - {rel}: {reason}");
        }
    }

    out
}

const SYMBOL_KIND_NAMES: &[(SymbolKind, &str)] = &[
    (SymbolKind::FILE, "File"),
    (SymbolKind::MODULE, "Module"),
    (SymbolKind::NAMESPACE, "Namespace"),
    (SymbolKind::PACKAGE, "Package"),
    (SymbolKind::CLASS, "Class"),
    (SymbolKind::METHOD, "Method"),
    (SymbolKind::PROPERTY, "Property"),
    (SymbolKind::FIELD, "Field"),
    (SymbolKind::CONSTRUCTOR, "Constructor"),
    (SymbolKind::ENUM, "Enum"),
    (SymbolKind::INTERFACE, "Interface"),
    (SymbolKind::FUNCTION, "Function"),
    (SymbolKind::VARIABLE, "Variable"),
    (SymbolKind::CONSTANT, "Constant"),
    (SymbolKind::STRING, "String"),
    (SymbolKind::NUMBER, "Number"),
    (SymbolKind::BOOLEAN, "Boolean"),
    (SymbolKind::ARRAY, "Array"),
    (SymbolKind::OBJECT, "Object"),
    (SymbolKind::KEY, "Key"),
    (SymbolKind::NULL, "Null"),
    (SymbolKind::ENUM_MEMBER, "EnumMember"),
    (SymbolKind::STRUCT, "Struct"),
    (SymbolKind::EVENT, "Event"),
    (SymbolKind::OPERATOR, "Operator"),
    (SymbolKind::TYPE_PARAMETER, "TypeParameter"),
];

fn symbol_kind_name(kind: SymbolKind) -> &'static str {
    SYMBOL_KIND_NAMES
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or("Symbol", |(_, name)| *name)
}

fn normalize_goto_response(resp: Option<GotoDefinitionResponse>) -> Vec<Location> {
    match resp {
        None => Vec::new(),
        Some(GotoDefinitionResponse::Scalar(loc)) => vec![loc],
        Some(GotoDefinitionResponse::Array(locs)) => locs,
        Some(GotoDefinitionResponse::Link(links)) => links
            .into_iter()
            .map(|link| Location {
                uri: link.target_uri,
                range: link.target_selection_range,
            })
            .collect(),
    }
}

#[derive(Default)]
struct SourceLineCache {
    files: HashMap<PathBuf, Option<Vec<String>>>,
}

impl SourceLineCache {
    async fn get_trimmed_line(&mut self, path: &Path, line_0based: u32) -> Option<String> {
        if !self.files.contains_key(path) {
            if self.files.len() >= SNIPPET_FILE_CACHE_LIMIT {
                return None;
            }
            let lines = tokio::fs::read_to_string(path).await.ok().map(|text| {
                text.split('\n')
                    .map(|l| l.strip_suffix('\r').unwrap_or(l).trim().to_string())
                    .collect::<Vec<_>>()
            });
            self.files.insert(path.to_path_buf(), lines);
        }
        self.files
            .get(path)
            .and_then(Option::as_deref)
            .and_then(|lines| lines.get(line_0based as usize))
            .cloned()
    }
}

async fn format_locations(
    locations: &[Location],
    cwd: &Path,
    label_singular: &str,
    limit: Option<usize>,
) -> String {
    if locations.is_empty() {
        return format!("No {label_singular} found.");
    }

    let total = locations.len();
    let shown = limit.map_or(total, |n| total.min(n));
    let mut out = format!("Found {total} {label_singular}(s):");
    let mut cache = SourceLineCache::default();

    for (idx, loc) in locations.iter().take(shown).enumerate() {
        let rel = format_url_rel(&loc.uri, cwd);
        let line = loc.range.start.line.saturating_add(1);
        let col = loc.range.start.character.saturating_add(1);
        let snippet = if idx < REFERENCE_SNIPPET_LIMIT {
            match url_to_path(&loc.uri) {
                Some(path) => cache.get_trimmed_line(&path, loc.range.start.line).await,
                None => None,
            }
        } else {
            None
        };
        match snippet {
            Some(s) if !s.is_empty() => {
                let _ = write!(out, "\n  {rel}:{line}:{col}  {s}");
            }
            _ => {
                let _ = write!(out, "\n  {rel}:{line}:{col}");
            }
        }
    }

    if total > shown {
        let _ = write!(out, "\n  ... {} more not shown.", total - shown);
    }
    out
}

struct BudgetedListPreview {
    preview_text: String,
    shown: usize,
    truncated: bool,
}

/// Render a list of rows capped by both `max_items` and `preview_bytes`, always keeping at
/// least the first row when non-empty and appending a consistent `... N more ... not shown.`
/// footer whenever items are omitted.
fn render_budgeted_list(
    header: Option<&str>,
    rows: &[String],
    max_items: usize,
    preview_bytes: usize,
    more_noun: &str,
) -> BudgetedListPreview {
    let total = rows.len();
    if total == 0 {
        return BudgetedListPreview {
            preview_text: header.unwrap_or("").to_string(),
            shown: 0,
            truncated: false,
        };
    }

    let item_cap = total.min(max_items.max(1));
    let indent = if header.is_some() { "\n  " } else { "\n" };
    let format_more = |rem: usize| -> String {
        let prefix = if header.is_some() { "\n  ..." } else { "\n..." };
        if more_noun.is_empty() {
            format!("{prefix} {rem} more not shown.")
        } else {
            format!("{prefix} {rem} more {more_noun} not shown.")
        }
    };

    let mut preview = header.unwrap_or("").to_string();
    let mut shown = 0usize;

    for row in rows.iter().take(item_cap) {
        let sep = if header.is_none() && shown == 0 {
            ""
        } else {
            indent
        };
        let rem_if_stop_after = total.saturating_sub(shown + 1);
        let footer_len = if rem_if_stop_after > 0 {
            format_more(rem_if_stop_after).len()
        } else {
            0
        };
        let candidate_len = preview.len() + sep.len() + row.len() + footer_len;
        if shown > 0 && candidate_len > preview_bytes {
            break;
        }
        preview.push_str(sep);
        preview.push_str(row);
        shown += 1;
    }

    let truncated = shown < total;
    if truncated {
        preview.push_str(&format_more(total - shown));
    }

    BudgetedListPreview {
        preview_text: preview,
        shown,
        truncated,
    }
}

struct FormattedLocations {
    preview_text: String,
    full_text: String,
    total: usize,
    shown: usize,
    truncated: bool,
    items_json: Value,
}

async fn format_locations_detailed(
    locations: &[Location],
    cwd: &Path,
    label_singular: &str,
    preview_limit: usize,
    preview_bytes: usize,
) -> FormattedLocations {
    if locations.is_empty() {
        let msg = format!("No {label_singular} found.");
        return FormattedLocations {
            preview_text: msg.clone(),
            full_text: msg,
            total: 0,
            shown: 0,
            truncated: false,
            items_json: Value::Array(Vec::new()),
        };
    }

    let total = locations.len();
    let mut cache = SourceLineCache::default();
    let mut rows = Vec::with_capacity(total);
    let mut items = Vec::with_capacity(total);

    for loc in locations {
        let rel = format_url_rel(&loc.uri, cwd);
        let line = loc.range.start.line.saturating_add(1);
        let col = loc.range.start.character.saturating_add(1);
        let snippet = match url_to_path(&loc.uri) {
            Some(path) => cache
                .get_trimmed_line(&path, loc.range.start.line)
                .await
                .unwrap_or_default(),
            None => String::new(),
        };
        if snippet.is_empty() {
            rows.push(format!("{rel}:{line}:{col}"));
        } else {
            rows.push(format!("{rel}:{line}:{col}  {snippet}"));
        }
        items.push(json!({
            "path": rel,
            "line": line,
            "column": col,
            "snippet": snippet,
        }));
    }

    let header = format!("Found {total} {label_singular}(s):");
    let mut full_text = header.clone();
    for row in &rows {
        let _ = write!(full_text, "\n  {row}");
    }

    let budgeted = render_budgeted_list(Some(&header), &rows, preview_limit, preview_bytes, "");

    FormattedLocations {
        preview_text: if budgeted.truncated {
            budgeted.preview_text
        } else {
            full_text.clone()
        },
        full_text,
        total,
        shown: budgeted.shown,
        truncated: budgeted.truncated,
        items_json: Value::Array(items),
    }
}

fn extract_hover_text(hover: &Hover) -> String {
    match &hover.contents {
        HoverContents::Markup(markup) => markup.value.trim().to_string(),
        HoverContents::Scalar(ms) => marked_string_to_text(ms),
        HoverContents::Array(items) => items
            .iter()
            .map(marked_string_to_text)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

fn marked_string_to_text(ms: &MarkedString) -> String {
    match ms {
        MarkedString::String(s) => s.trim().to_string(),
        MarkedString::LanguageString(ls) => {
            if ls.language.is_empty() {
                ls.value.trim().to_string()
            } else {
                format!("```{}\n{}\n```", ls.language, ls.value.trim())
            }
        }
    }
}

#[derive(Debug, Clone)]
struct StructuredSymbol {
    name: String,
    kind: &'static str,
    path: String,
    line: Option<u32>,
    column: Option<u32>,
    container: Option<String>,
}

fn structured_symbol_to_json(sym: &StructuredSymbol) -> Value {
    json!({
        "name": sym.name,
        "kind": sym.kind,
        "path": sym.path,
        "line": sym.line,
        "column": sym.column,
        "container": sym.container,
    })
}

fn collect_document_symbol_tree(
    sym: &DocumentSymbol,
    rel_path: &str,
    indent: usize,
    containers: &mut Vec<String>,
    out_lines: &mut Vec<String>,
    out_items: &mut Vec<StructuredSymbol>,
) {
    let pad = "  ".repeat(indent);
    let kind = symbol_kind_name(sym.kind);
    let line = sym.selection_range.start.line.saturating_add(1);
    let column = sym.selection_range.start.character.saturating_add(1);
    let detail = sym
        .detail
        .as_deref()
        .filter(|d| !d.is_empty())
        .map(|d| format!(" {d}"))
        .unwrap_or_default();
    out_lines.push(format!("{pad}[{kind}] {}{detail} @ line {line}", sym.name));
    out_items.push(StructuredSymbol {
        name: sym.name.clone(),
        kind,
        path: rel_path.to_string(),
        line: Some(line),
        column: Some(column),
        container: (!containers.is_empty()).then(|| containers.join(".")),
    });
    if let Some(children) = &sym.children {
        containers.push(sym.name.clone());
        for child in children {
            collect_document_symbol_tree(
                child,
                rel_path,
                indent + 1,
                containers,
                out_lines,
                out_items,
            );
        }
        containers.pop();
    }
}

fn collect_matching_document_symbols(
    symbols: &[DocumentSymbol],
    rel_path: &str,
    needle_lower: &str,
    containers: &mut Vec<String>,
    out_lines: &mut Vec<String>,
    out_items: &mut Vec<StructuredSymbol>,
) {
    for sym in symbols {
        if sym.name.to_ascii_lowercase().contains(needle_lower) {
            let start_idx = out_lines.len();
            collect_document_symbol_tree(sym, rel_path, 0, containers, out_lines, out_items);
            if !containers.is_empty() {
                if let Some(first) = out_lines.get_mut(start_idx) {
                    let _ = write!(first, " (in {})", containers.join("."));
                }
            }
        } else if let Some(children) = &sym.children {
            containers.push(sym.name.clone());
            collect_matching_document_symbols(
                children,
                rel_path,
                needle_lower,
                containers,
                out_lines,
                out_items,
            );
            containers.pop();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImpactEntry {
    depth: u32,
    rel_path: String,
    line: u32,
    column: u32,
    symbol: String,
    snippet: String,
    is_test: bool,
    via: String,
}

#[derive(Debug, Clone)]
struct ImpactTreeNode {
    entry: ImpactEntry,
    children: Vec<usize>,
}

/// Cycle-safe bounded BFS graph builder for `lsp` `action: "impact"`.
struct ImpactBfsGraph {
    visited: HashSet<(String, u32, String)>,
    nodes: Vec<ImpactTreeNode>,
    roots: Vec<usize>,
    max_depth: u32,
    collect_limit: usize,
}

impl ImpactBfsGraph {
    fn new(root_key: (String, u32, String), max_depth: u32, collect_limit: usize) -> Self {
        let mut visited = HashSet::new();
        visited.insert(root_key);
        Self {
            visited,
            nodes: Vec::new(),
            roots: Vec::new(),
            max_depth,
            collect_limit,
        }
    }

    fn is_full(&self) -> bool {
        self.nodes.len() >= self.collect_limit
    }

    fn can_expand(&self, current_depth: u32) -> bool {
        current_depth < self.max_depth && !self.is_full()
    }

    fn try_add_caller(
        &mut self,
        caller_key: (String, u32, String),
        parent_idx: Option<usize>,
        entry: ImpactEntry,
    ) -> Option<usize> {
        if self.is_full() || !self.visited.insert(caller_key) {
            return None;
        }
        let idx = self.nodes.len();
        self.nodes.push(ImpactTreeNode {
            entry,
            children: Vec::new(),
        });
        if let Some(parent) = parent_idx {
            self.nodes[parent].children.push(idx);
        } else {
            self.roots.push(idx);
        }
        Some(idx)
    }

    fn flatten(&self) -> Vec<ImpactEntry> {
        let mut out = Vec::with_capacity(self.nodes.len());
        let mut stack: Vec<usize> = self.roots.iter().rev().copied().collect();
        let mut emitted = vec![false; self.nodes.len()];
        while let Some(idx) = stack.pop() {
            if emitted[idx] {
                continue;
            }
            emitted[idx] = true;
            out.push(self.nodes[idx].entry.clone());
            for &child in self.nodes[idx].children.iter().rev() {
                stack.push(child);
            }
        }
        out
    }
}

#[derive(Debug, Clone)]
enum ImpactSource {
    LspVerified,
    TreeSitterHeuristic {
        lsp_reason: String,
        files_scanned: usize,
        files_skipped_oversized: usize,
        files_skipped_unparsed: usize,
        hit_file_cap: bool,
        hit_match_cap: bool,
    },
}

impl ImpactSource {
    fn tier_label(&self) -> &'static str {
        match self {
            Self::LspVerified => "verified",
            Self::TreeSitterHeuristic { .. } => "heuristic",
        }
    }

    fn source_id(&self) -> &'static str {
        match self {
            Self::LspVerified => "lsp",
            Self::TreeSitterHeuristic { .. } => "tree_sitter",
        }
    }

    fn provenance_lines(&self) -> String {
        match self {
            Self::LspVerified => "\nSource: lsp (verified)".to_string(),
            Self::TreeSitterHeuristic {
                lsp_reason,
                files_scanned,
                files_skipped_oversized,
                files_skipped_unparsed,
                hit_file_cap,
                hit_match_cap,
            } => {
                let mut out = String::from(
                    "\nSource: tree-sitter (syntactic heuristic — verify dynamic/overloaded sites)",
                );
                let _ = write!(out, "\nFallback reason: {lsp_reason}");
                let _ = write!(
                    out,
                    "\nScan disclosure: {files_scanned} files scanned, {files_skipped_oversized} oversized skipped, {files_skipped_unparsed} unparsed skipped"
                );
                if *hit_file_cap {
                    out.push_str(", file scan cap reached");
                }
                if *hit_match_cap {
                    out.push_str(", match cap reached");
                }
                out
            }
        }
    }
}

#[derive(Debug, Clone)]
struct FormattedImpact {
    preview_text: String,
    full_text: String,
    summary: String,
    total: usize,
    shown: usize,
    truncated: bool,
    next_offset: Option<usize>,
    items_json: Value,
}

fn format_impact_entry_line(entry: &ImpactEntry) -> String {
    let indent = "  ".repeat(entry.depth.max(1) as usize);
    let loc = format!("{}:{}:{}", entry.rel_path, entry.line, entry.column);
    match (!entry.symbol.is_empty(), !entry.snippet.is_empty()) {
        (true, true) => format!(
            "{indent}[d{}] {loc}  {} — {}",
            entry.depth, entry.symbol, entry.snippet
        ),
        (true, false) => format!("{indent}[d{}] {loc}  {}", entry.depth, entry.symbol),
        (false, true) => format!("{indent}[d{}] {loc}  {}", entry.depth, entry.snippet),
        (false, false) => format!("{indent}[d{}] {loc}", entry.depth),
    }
}

#[allow(clippy::too_many_arguments)]
fn format_impact_output(
    symbol: &str,
    target_rel_path: &str,
    target_line_1based: u32,
    max_depth: u32,
    source: &ImpactSource,
    entries: &[ImpactEntry],
    cochange: Option<&crate::cochange::CoChangeReport>,
    preview_limit: usize,
    preview_bytes: usize,
) -> FormattedImpact {
    let cochange_partners = cochange.map_or(&[][..], |r| r.partners.as_slice());
    let static_total = entries.len();
    let total = static_total + cochange_partners.len();
    let static_tier = source.tier_label();
    let static_source_id = source.source_id();

    let mut unique_files: BTreeSet<&str> = BTreeSet::new();
    let mut test_file_counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut items = Vec::with_capacity(total);

    for entry in entries {
        unique_files.insert(entry.rel_path.as_str());
        if entry.is_test {
            *test_file_counts.entry(entry.rel_path.as_str()).or_insert(0) += 1;
        }
        items.push(json!({
            "depth": entry.depth,
            "path": entry.rel_path,
            "line": entry.line,
            "column": entry.column,
            "symbol": entry.symbol,
            "snippet": entry.snippet,
            "is_test": entry.is_test,
            "via": entry.via,
            "tier": static_tier,
            "source": static_source_id,
        }));
    }

    for partner in cochange_partners {
        items.push(json!({
            "path": partner.path,
            "together": partner.together,
            "target_commits": partner.target_commits,
            "confidence": partner.confidence,
            "is_test": is_test_path(&partner.path),
            "via": "git_cochange",
            "tier": "heuristic",
            "source": "git_cochange",
        }));
    }

    let file_count = unique_files.len();
    let test_file_count = test_file_counts.len();

    let mut head_block = format!(
        "Impact analysis for `{symbol}` ({target_rel_path}:{target_line_1based}) — {static_total} affected locations across {file_count} files ({test_file_count} test files), depth <= {max_depth}:"
    );
    head_block.push_str(&source.provenance_lines());

    let mut full_test_section = String::from("\nAffected test files:");
    if test_file_counts.is_empty() {
        full_test_section.push_str(
            "\n  (none detected — non-exhaustive; static reach can miss tests via fixtures, inline tests, macros, or dynamic dispatch)",
        );
    } else {
        for (test_path, count) in &test_file_counts {
            let noun = if *count == 1 { "location" } else { "locations" };
            let _ = write!(full_test_section, "\n  {test_path} ({count} {noun})");
        }
        full_test_section.push_str(
            "\n  Note: non-exhaustive — static reach can miss tests via fixtures, inline tests, macros, or dynamic dispatch; prioritize these first rather than skipping the full suite.",
        );
    }

    let static_rows: Vec<String> = entries.iter().map(format_impact_entry_line).collect();

    let cochange_header = format!(
        "\nCo-change partners (git heuristic — files frequently modified alongside {target_rel_path}, absent from static callers):"
    );
    let cochange_rows: Vec<String> = cochange_partners
        .iter()
        .map(|p| {
            let pct = (p.confidence * 100.0).round();
            format!(
                "  {} ({}/{} commits, {:.0}% confidence)",
                p.path, p.together, p.target_commits, pct
            )
        })
        .collect();

    // Full untruncated text (persisted to res_N.txt).
    let mut full_text = head_block.clone();
    full_text.push_str("\nCallers & references:");
    if static_rows.is_empty() {
        full_text.push_str("\n  (none found)");
    } else {
        for row in &static_rows {
            let _ = write!(full_text, "\n{row}");
        }
    }
    full_text.push_str(&full_test_section);
    if !cochange_rows.is_empty() {
        full_text.push_str(&cochange_header);
        for row in &cochange_rows {
            let _ = write!(full_text, "\n{row}");
        }
    } else if let Some(note) = cochange.and_then(|r| r.note.as_deref()) {
        let _ = write!(
            full_text,
            "\nCo-change partners (git heuristic): skipped — {note}"
        );
    }

    // Preview text under `preview_bytes` with tail-first heuristic shedding:
    // 1. Fit static callers (Tier 1 verified / Tier 2 tree-sitter) and affected test files FIRST.
    // 2. Spend only remaining byte budget on Tier 3 git co-change partners, shedding co-change
    //    rows tail-first before trimming any verified callers.
    let preview_test_section =
        if head_block.len() + "\nCallers & references:".len() + full_test_section.len()
            > preview_bytes
            && test_file_counts.len() > 5
        {
            let mut capped = String::from("\nAffected test files:");
            let test_budget = preview_bytes / 2;
            let mut shown_tests = 0usize;
            for (test_path, count) in &test_file_counts {
                let noun = if *count == 1 { "location" } else { "locations" };
                let line = format!("\n  {test_path} ({count} {noun})");
                if shown_tests > 0 && capped.len() + line.len() + 40 > test_budget {
                    break;
                }
                capped.push_str(&line);
                shown_tests += 1;
            }
            if shown_tests < test_file_counts.len() {
                let _ = write!(
                    capped,
                    "\n  ... {} more test file(s) not shown.",
                    test_file_counts.len() - shown_tests
                );
            }
            capped
        } else {
            full_test_section.clone()
        };

    let static_item_cap = static_total.min(preview_limit.max(1));
    let base_bytes =
        head_block.len() + "\nCallers & references:".len() + preview_test_section.len();

    let mut shown_static = 0usize;
    let mut static_bytes = 0usize;
    for (idx, row) in static_rows.iter().take(static_item_cap).enumerate() {
        let rem_after = static_total.saturating_sub(idx + 1);
        let more_len = if rem_after > 0 {
            format!("\n  ... {rem_after} more affected location(s) not shown.").len()
        } else {
            0
        };
        let candidate_len = base_bytes + static_bytes + 1 + row.len() + more_len;
        if shown_static > 0 && candidate_len > preview_bytes {
            break;
        }
        static_bytes += 1 + row.len();
        shown_static += 1;
    }

    let mut preview_text = head_block;
    preview_text.push_str("\nCallers & references:");
    if static_rows.is_empty() {
        preview_text.push_str("\n  (none found)");
    } else {
        for row in static_rows.iter().take(shown_static) {
            let _ = write!(preview_text, "\n{row}");
        }
        if static_total > shown_static {
            let _ = write!(
                preview_text,
                "\n  ... {} more affected location(s) not shown.",
                static_total - shown_static
            );
        }
    }
    preview_text.push_str(&preview_test_section);

    let mut shown_cochange = 0usize;
    if !cochange_rows.is_empty() {
        let mut running = preview_text.len() + cochange_header.len();
        for (idx, row) in cochange_rows.iter().enumerate() {
            let rem_after = cochange_rows.len().saturating_sub(idx + 1);
            let omit_note_len = if rem_after > 0 {
                format!("\n  ... ({rem_after} co-change partners omitted due to preview budget)")
                    .len()
            } else {
                0
            };
            if running + 1 + row.len() + omit_note_len <= preview_bytes {
                running += 1 + row.len();
                shown_cochange += 1;
            } else {
                break;
            }
        }

        if shown_cochange > 0 {
            preview_text.push_str(&cochange_header);
            for row in cochange_rows.iter().take(shown_cochange) {
                let _ = write!(preview_text, "\n{row}");
            }
            if shown_cochange < cochange_rows.len() {
                let omitted = cochange_rows.len() - shown_cochange;
                let _ = write!(
                    preview_text,
                    "\n  ... ({omitted} co-change partners omitted due to preview budget)"
                );
            }
        } else {
            let omitted = cochange_rows.len();
            let _ = write!(
                preview_text,
                "\n... ({omitted} co-change partners omitted due to preview budget)"
            );
        }
    } else if let Some(note) = cochange.and_then(|r| r.note.as_deref()) {
        let note_line = format!("\nCo-change partners (git heuristic): skipped — {note}");
        if preview_text.len() + note_line.len() <= preview_bytes {
            preview_text.push_str(&note_line);
        }
    }

    let shown = shown_static + shown_cochange;
    let truncated = shown_static < static_total || shown_cochange < cochange_partners.len();
    // If static rows were trimmed while trailing co-change partners were shown, the first
    // unshown item in `items` sits at index `shown_static` (not `shown_static + shown_cochange`).
    let next_offset = if shown_static < static_total {
        Some(shown_static)
    } else {
        None
    };

    let summary = if cochange_partners.is_empty() {
        format!(
            "lsp impact `{symbol}` ({static_total} affected locations across {file_count} files, {test_file_count} test files)"
        )
    } else {
        format!(
            "lsp impact `{symbol}` ({static_total} affected locations across {file_count} files, {test_file_count} test files, {} co-change partners)",
            cochange_partners.len()
        )
    };

    FormattedImpact {
        preview_text,
        full_text,
        summary,
        total,
        shown,
        truncated,
        next_offset,
        items_json: Value::Array(items),
    }
}

#[derive(Debug, Clone)]
struct ParsedWorkspaceSymbol {
    name: String,
    kind: SymbolKind,
    container_name: Option<String>,
    uri: Url,
    line_0based: Option<u32>,
    col_0based: Option<u32>,
}

fn parse_workspace_symbols(val: Value) -> Vec<ParsedWorkspaceSymbol> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if let Ok(info) = serde_json::from_value::<SymbolInformation>(item.clone()) {
            out.push(ParsedWorkspaceSymbol {
                name: info.name,
                kind: info.kind,
                container_name: info.container_name,
                uri: info.location.uri,
                line_0based: Some(info.location.range.start.line),
                col_0based: Some(info.location.range.start.character),
            });
            continue;
        }
        // LSP 3.17 WorkspaceSymbol allows `{ location: { uri } }` without `range`.
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(uri_str) = item
            .get("location")
            .and_then(|l| l.get("uri"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Ok(uri) = Url::parse(uri_str) else {
            continue;
        };
        let kind: SymbolKind = item
            .get("kind")
            .cloned()
            .and_then(|k| serde_json::from_value(k).ok())
            .unwrap_or(SymbolKind::VARIABLE);
        let container_name = item
            .get("containerName")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let range_start = item
            .get("location")
            .and_then(|l| l.get("range"))
            .and_then(|r| r.get("start"));
        let line_0based = range_start
            .and_then(|s| s.get("line"))
            .and_then(Value::as_u64)
            .map(|n| n as u32);
        let col_0based = range_start
            .and_then(|s| s.get("character"))
            .and_then(Value::as_u64)
            .map(|n| n as u32);
        out.push(ParsedWorkspaceSymbol {
            name: name.to_string(),
            kind,
            container_name,
            uri,
            line_0based,
            col_0based,
        });
    }
    out
}

fn is_only_queried_declaration(locations: &[Location], uri: &Url, pos: Position) -> bool {
    if locations.len() != 1 {
        return false;
    }
    let loc = &locations[0];
    if uri_norm_key(&loc.uri) != uri_norm_key(uri) {
        return false;
    }
    position_in_range(pos, loc.range)
}

// =============================================================================
// WorkspaceEdit Extraction, Snippet Preview, and Application
// =============================================================================

#[derive(Debug, Clone, Serialize)]
enum PlannedWorkspaceOp {
    TextEdits {
        uri: Url,
        edits: Vec<TextEdit>,
    },
    CreateFile {
        uri: Url,
        overwrite: bool,
        ignore_if_exists: bool,
    },
    RenameFile {
        old_uri: Url,
        new_uri: Url,
        overwrite: bool,
        ignore_if_exists: bool,
    },
    DeleteFile {
        uri: Url,
        recursive: bool,
        ignore_if_not_exists: bool,
    },
}

fn unwrap_text_edit(edit: &OneOf<TextEdit, lsp_types::AnnotatedTextEdit>) -> TextEdit {
    match edit {
        OneOf::Left(te) => te.clone(),
        OneOf::Right(ate) => ate.text_edit.clone(),
    }
}

/// Extract ordered operations from a `WorkspaceEdit`, preferring `documentChanges` over `changes`
/// when both are provided (matching LSP specification).
fn extract_workspace_ops(edit: &WorkspaceEdit) -> Vec<PlannedWorkspaceOp> {
    let mut ops = Vec::new();
    let mut pending_edits: BTreeMap<String, (Url, Vec<TextEdit>)> = BTreeMap::new();

    let flush_uri = |uri: &Url,
                     pending: &mut BTreeMap<String, (Url, Vec<TextEdit>)>,
                     out: &mut Vec<PlannedWorkspaceOp>| {
        let key = uri_norm_key(uri);
        if let Some((_, edits)) = pending.remove(&key) {
            if !edits.is_empty() {
                out.push(PlannedWorkspaceOp::TextEdits {
                    uri: uri.clone(),
                    edits,
                });
            }
        }
    };

    if let Some(doc_changes) = &edit.document_changes {
        match doc_changes {
            DocumentChanges::Edits(doc_edits) => {
                for doc_edit in doc_edits {
                    let uri = doc_edit.text_document.uri.clone();
                    let key = uri_norm_key(&uri);
                    let entry = pending_edits
                        .entry(key)
                        .or_insert_with(|| (uri, Vec::new()));
                    entry.1.extend(doc_edit.edits.iter().map(unwrap_text_edit));
                }
            }
            DocumentChanges::Operations(operations) => {
                for op in operations {
                    match op {
                        DocumentChangeOperation::Edit(doc_edit) => {
                            let uri = doc_edit.text_document.uri.clone();
                            let key = uri_norm_key(&uri);
                            let entry = pending_edits
                                .entry(key)
                                .or_insert_with(|| (uri, Vec::new()));
                            entry.1.extend(doc_edit.edits.iter().map(unwrap_text_edit));
                        }
                        DocumentChangeOperation::Op(res_op) => match res_op {
                            ResourceOp::Create(c) => {
                                flush_uri(&c.uri, &mut pending_edits, &mut ops);
                                ops.push(PlannedWorkspaceOp::CreateFile {
                                    uri: c.uri.clone(),
                                    overwrite: c
                                        .options
                                        .as_ref()
                                        .and_then(|o| o.overwrite)
                                        .unwrap_or(false),
                                    ignore_if_exists: c
                                        .options
                                        .as_ref()
                                        .and_then(|o| o.ignore_if_exists)
                                        .unwrap_or(false),
                                });
                            }
                            ResourceOp::Rename(r) => {
                                flush_uri(&r.old_uri, &mut pending_edits, &mut ops);
                                flush_uri(&r.new_uri, &mut pending_edits, &mut ops);
                                ops.push(PlannedWorkspaceOp::RenameFile {
                                    old_uri: r.old_uri.clone(),
                                    new_uri: r.new_uri.clone(),
                                    overwrite: r
                                        .options
                                        .as_ref()
                                        .and_then(|o| o.overwrite)
                                        .unwrap_or(false),
                                    ignore_if_exists: r
                                        .options
                                        .as_ref()
                                        .and_then(|o| o.ignore_if_exists)
                                        .unwrap_or(false),
                                });
                            }
                            ResourceOp::Delete(d) => {
                                flush_uri(&d.uri, &mut pending_edits, &mut ops);
                                ops.push(PlannedWorkspaceOp::DeleteFile {
                                    uri: d.uri.clone(),
                                    recursive: d
                                        .options
                                        .as_ref()
                                        .and_then(|o| o.recursive)
                                        .unwrap_or(false),
                                    ignore_if_not_exists: d
                                        .options
                                        .as_ref()
                                        .and_then(|o| o.ignore_if_not_exists)
                                        .unwrap_or(false),
                                });
                            }
                        },
                    }
                }
            }
        }
    } else if let Some(changes) = &edit.changes {
        for (uri, text_edits) in changes {
            if !text_edits.is_empty() {
                let key = uri_norm_key(uri);
                let entry = pending_edits
                    .entry(key)
                    .or_insert_with(|| (uri.clone(), Vec::new()));
                entry.1.extend(text_edits.iter().cloned());
            }
        }
    }

    for (_, (uri, edits)) in pending_edits {
        if !edits.is_empty() {
            ops.push(PlannedWorkspaceOp::TextEdits { uri, edits });
        }
    }

    ops
}

fn clip_preview_text(text: &str) -> String {
    let mut chars = text.chars();
    let taken: String = chars.by_ref().take(79).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        text.to_string()
    }
}

/// Take up to `max_chars` characters immediately before `byte_idx` in `line`,
/// returning `(slice, truncated)`.
fn prefix_context(line: &str, byte_idx: usize, max_chars: usize) -> (&str, bool) {
    let before = &line[..byte_idx];
    let char_starts: Vec<usize> = before.char_indices().map(|(i, _)| i).collect();
    if char_starts.len() <= max_chars {
        (before, false)
    } else {
        let start = char_starts[char_starts.len() - max_chars];
        (&before[start..], true)
    }
}

/// Take up to `max_chars` characters immediately after `byte_idx` in `line`,
/// returning `(slice, truncated)`.
fn suffix_context(line: &str, byte_idx: usize, max_chars: usize) -> (&str, bool) {
    let after = &line[byte_idx..];
    for (count, (i, _)) in after.char_indices().enumerate() {
        if count == max_chars {
            return (&after[..i], true);
        }
    }
    (after, false)
}

/// Render a source-snippet preview of a `WorkspaceEdit` without modifying any files on disk.
///
/// Each edit line is formatted as:
/// `<relpath>:<line>:<col>  "<prefix><old><suffix>" → "<prefix><new><suffix>"`
async fn format_rename_preview(edit: &WorkspaceEdit, cwd: &Path) -> RebarResult<String> {
    let ops = extract_workspace_ops(edit);
    if ops.is_empty() {
        return Ok("Rename returned no edits.".to_string());
    }

    let mut summary_rows = Vec::new();
    let mut file_edit_groups: Vec<(String, PathBuf, Vec<TextEdit>)> = Vec::new();

    for op in &ops {
        match op {
            PlannedWorkspaceOp::TextEdits { uri, edits } => {
                let rel = format_url_rel(uri, cwd);
                let suffix = if edits.len() == 1 { "" } else { "s" };
                summary_rows.push(format!("{rel}: {} edit{suffix}", edits.len()));
                if let Some(path) = url_to_path(uri) {
                    file_edit_groups.push((rel, path, edits.clone()));
                }
            }
            PlannedWorkspaceOp::CreateFile { uri, .. } => {
                summary_rows.push(format!("CREATE: {}", format_url_rel(uri, cwd)));
            }
            PlannedWorkspaceOp::RenameFile {
                old_uri, new_uri, ..
            } => {
                summary_rows.push(format!(
                    "RENAME: {} → {}",
                    format_url_rel(old_uri, cwd),
                    format_url_rel(new_uri, cwd)
                ));
            }
            PlannedWorkspaceOp::DeleteFile { uri, .. } => {
                summary_rows.push(format!("DELETE: {}", format_url_rel(uri, cwd)));
            }
        }
    }

    // Deterministic ordering by relative path for readable, stable previews.
    file_edit_groups.sort_by(|a, b| a.0.cmp(&b.0));

    let mut rows = summary_rows;
    let mut remaining = RENAME_PREVIEW_EDIT_LIMIT;
    let mut omitted = 0usize;

    for (rel_path, file_path, mut edits) in file_edit_groups {
        edits.sort_by_key(|e| (e.range.start.line, e.range.start.character));
        let count = remaining.min(edits.len());
        omitted += edits.len() - count;
        if count == 0 {
            continue;
        }
        remaining -= count;

        let lines: Vec<String> = match tokio::fs::read_to_string(&file_path).await {
            Ok(text) => text
                .split('\n')
                .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
                .collect(),
            Err(_) => Vec::new(),
        };

        for te in edits.iter().take(count) {
            let start = te.range.start;
            let end = te.range.end;
            let location = format!(
                "{rel_path}:{}:{}",
                start.line.saturating_add(1),
                start.character.saturating_add(1)
            );

            let first = lines.get(start.line as usize);
            let last = lines.get(end.line as usize);
            let snippet = match (first, last) {
                (Some(first_line), Some(last_line)) => {
                    match (
                        utf16_to_utf8_byte_strict(first_line, start.character),
                        utf16_to_utf8_byte_strict(last_line, end.character),
                    ) {
                        (Some(start_byte), Some(end_byte))
                            if start.line < end.line || start_byte <= end_byte =>
                        {
                            let (pre_slice, pre_trunc) = prefix_context(first_line, start_byte, 32);
                            let (suf_slice, suf_trunc) = suffix_context(last_line, end_byte, 32);
                            let prefix = if pre_trunc {
                                format!("…{pre_slice}")
                            } else {
                                pre_slice.to_string()
                            };
                            let suffix = if suf_trunc {
                                format!("{suf_slice}…")
                            } else {
                                suf_slice.to_string()
                            };
                            let old = if start.line == end.line {
                                first_line[start_byte..end_byte].to_string()
                            } else {
                                format!(
                                    "{}\n…\n{}",
                                    &first_line[start_byte..],
                                    &last_line[..end_byte]
                                )
                            };
                            let before = format!("{prefix}{}{suffix}", clip_preview_text(&old));
                            let after =
                                format!("{prefix}{}{suffix}", clip_preview_text(&te.new_text));
                            let before_json = serde_json::to_string(&before)?;
                            let after_json = serde_json::to_string(&after)?;
                            format!("{location}  {before_json} → {after_json}")
                        }
                        _ => {
                            let new_json = serde_json::to_string(&clip_preview_text(&te.new_text))?;
                            format!("{location}  (source snippet unavailable) → {new_json}")
                        }
                    }
                }
                _ => {
                    let new_json = serde_json::to_string(&clip_preview_text(&te.new_text))?;
                    format!("{location}  (source snippet unavailable) → {new_json}")
                }
            };
            rows.push(snippet);
        }
    }

    if omitted > 0 {
        rows.push(format!("{omitted} more edit locations not shown."));
    }

    let mut out = String::from("Rename preview (no writes):");
    for row in rows {
        let _ = write!(out, "\n  {row}");
    }
    Ok(out)
}

/// Compute byte start offsets of every 0-based line in `content`.
fn compute_line_starts(content: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, byte) in content.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

/// Resolve an LSP `Position` (0-based line, UTF-16 character) to a UTF-8 byte offset in `content`.
fn position_to_byte_offset(content: &str, line_starts: &[usize], pos: Position) -> usize {
    let line_idx = pos.line as usize;
    if line_idx >= line_starts.len() {
        return content.len();
    }
    let line_start = line_starts[line_idx];
    let raw_end = line_starts
        .get(line_idx + 1)
        .copied()
        .unwrap_or(content.len());
    let mut line_end = raw_end;
    if line_end > line_start && content.as_bytes()[line_end - 1] == b'\n' {
        line_end -= 1;
    }
    if line_end > line_start && content.as_bytes()[line_end - 1] == b'\r' {
        line_end -= 1;
    }
    let line_slice = &content[line_start..line_end];
    line_start + utf16_to_utf8_byte(line_slice, pos.character)
}

/// Apply LSP `TextEdit`s to `content` in reverse `(line, character)` order, validating
/// against overlapping ranges and preserving exact line endings and UTF-16 semantics.
fn apply_text_edits_to_string(content: &str, edits: &[TextEdit]) -> RebarResult<String> {
    if edits.is_empty() {
        return Ok(content.to_string());
    }

    let line_starts = compute_line_starts(content);

    struct ResolvedEdit<'a> {
        index: usize,
        range: Range,
        start_byte: usize,
        end_byte: usize,
        new_text: &'a str,
    }

    let mut resolved = Vec::with_capacity(edits.len());
    for (index, edit) in edits.iter().enumerate() {
        let start_byte = position_to_byte_offset(content, &line_starts, edit.range.start);
        let end_byte = position_to_byte_offset(content, &line_starts, edit.range.end);
        if start_byte > end_byte {
            return Err(RebarError::External(format!(
                "Invalid LSP edit range: {}:{}..{}:{}",
                edit.range.start.line.saturating_add(1),
                edit.range.start.character.saturating_add(1),
                edit.range.end.line.saturating_add(1),
                edit.range.end.character.saturating_add(1),
            )));
        }
        resolved.push(ResolvedEdit {
            index,
            range: edit.range,
            start_byte,
            end_byte,
            new_text: &edit.new_text,
        });
    }

    // Sort bottom-to-top, right-to-left; tiebreak equal start positions by original index
    // descending so multiple zero-length insertions at the same position land in array order.
    resolved.sort_by(|a, b| {
        b.range
            .start
            .line
            .cmp(&a.range.start.line)
            .then_with(|| b.range.start.character.cmp(&a.range.start.character))
            .then_with(|| b.index.cmp(&a.index))
    });

    // Collapse identical duplicate non-empty edits.
    let mut unique: Vec<ResolvedEdit<'_>> = Vec::with_capacity(resolved.len());
    for edit in resolved {
        if let Some(prev) = unique.last() {
            let non_empty = edit.start_byte < edit.end_byte;
            if non_empty
                && prev.start_byte == edit.start_byte
                && prev.end_byte == edit.end_byte
                && prev.new_text == edit.new_text
            {
                continue;
            }
        }
        unique.push(edit);
    }

    // Validate no overlapping edits: in reverse order, `later.start_byte` must be >= `earlier.end_byte`.
    for pair in unique.windows(2) {
        let later = &pair[0];
        let earlier = &pair[1];
        if earlier.end_byte > later.start_byte {
            return Err(RebarError::External(format!(
                "Overlapping LSP edits: {}:{}-{}:{} conflicts with {}:{}-{}:{}.",
                earlier.range.start.line.saturating_add(1),
                earlier.range.start.character.saturating_add(1),
                earlier.range.end.line.saturating_add(1),
                earlier.range.end.character.saturating_add(1),
                later.range.start.line.saturating_add(1),
                later.range.start.character.saturating_add(1),
                later.range.end.line.saturating_add(1),
                later.range.end.character.saturating_add(1),
            )));
        }
    }

    let mut out = content.to_string();
    for edit in unique {
        out.replace_range(edit.start_byte..edit.end_byte, edit.new_text);
    }
    Ok(out)
}

struct AppliedWorkspaceEdit {
    summary_text: String,
    mutations: Vec<LspDiskMutation>,
    touched_files: Vec<PathBuf>,
    live_modified: BTreeMap<PathBuf, String>,
    paths_to_close: Vec<PathBuf>,
}

fn mutation_current_path(mutation: &LspDiskMutation) -> &Path {
    mutation
        .new_path
        .as_deref()
        .unwrap_or(&mutation.original_path)
}

async fn collect_files_in_dir(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let path = entry.path();
            if let Ok(ft) = entry.file_type().await {
                if ft.is_dir() {
                    stack.push(path);
                } else if ft.is_file() {
                    out.push(canonicalize_or_normalize(&path));
                }
            }
        }
    }
    out.sort();
    out
}

/// Apply all file operations in `edit` to disk while capturing pre-edit bytes/mode and
/// post-edit SHA-256 digests for transactional undo journaling.
async fn apply_workspace_edit_files(
    edit: &WorkspaceEdit,
    cwd: &Path,
    reviewed: Option<&BTreeMap<PathBuf, String>>,
) -> RebarResult<AppliedWorkspaceEdit> {
    let ops = extract_workspace_ops(edit);
    if ops.is_empty() {
        return Ok(AppliedWorkspaceEdit {
            summary_text: "Rename returned no edits.".to_string(),
            mutations: Vec::new(),
            touched_files: Vec::new(),
            live_modified: BTreeMap::new(),
            paths_to_close: Vec::new(),
        });
    }

    let has_resource_ops = ops
        .iter()
        .any(|op| !matches!(op, PlannedWorkspaceOp::TextEdits { .. }));

    let mut summary_rows = Vec::new();
    let mut live_modified: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut paths_to_close: Vec<PathBuf> = Vec::new();
    let mut mutations: Vec<LspDiskMutation> = Vec::new();

    if !has_resource_ops {
        // Pre-validate and compute every edited file in memory before writing anything to disk.
        struct StagedEdit {
            norm_path: PathBuf,
            rel: String,
            before_bytes: Vec<u8>,
            before_mode: Option<u32>,
            updated: String,
            count: usize,
        }

        let mut staged: Vec<StagedEdit> = Vec::new();
        for op in ops {
            if let PlannedWorkspaceOp::TextEdits { uri, edits } = op {
                let path = url_to_path(&uri).ok_or_else(|| {
                    RebarError::External(format!("Unsupported non-file URI in edit: {uri}"))
                })?;
                let norm_path = canonicalize_or_normalize(&path);
                let before_bytes = tokio::fs::read(&norm_path).await?;
                if reviewed
                    .is_some_and(|files| files.get(&norm_path) != Some(&sha256_hex(&before_bytes)))
                {
                    return Err(crate::review::stale());
                }
                let before_mode = tokio::fs::metadata(&norm_path)
                    .await
                    .ok()
                    .as_ref()
                    .and_then(read_file_mode);
                let original = String::from_utf8(before_bytes.clone())
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
                let updated = apply_text_edits_to_string(&original, &edits)?;
                let rel = format_rel_path(&norm_path, cwd);
                staged.push(StagedEdit {
                    norm_path,
                    rel,
                    before_bytes,
                    before_mode,
                    updated,
                    count: edits.len(),
                });
            }
        }
        staged.sort_by(|a, b| a.rel.cmp(&b.rel));
        for item in &staged {
            if tokio::fs::read(&item.norm_path).await? != item.before_bytes {
                return Err(crate::review::stale());
            }
        }

        let mut written_backups: Vec<(PathBuf, Vec<u8>)> = Vec::with_capacity(staged.len());
        for item in staged {
            if let Err(err) = tokio::fs::write(&item.norm_path, item.updated.as_bytes()).await {
                for (prev_path, prev_bytes) in written_backups.into_iter().rev() {
                    let _ = tokio::fs::write(&prev_path, &prev_bytes).await;
                }
                return Err(RebarError::Io(err));
            }
            let after_hash = Some(sha256_hex(item.updated.as_bytes()));
            written_backups.push((item.norm_path.clone(), item.before_bytes.clone()));
            mutations.push(LspDiskMutation {
                original_path: item.norm_path.clone(),
                new_path: None,
                before_bytes: Some(item.before_bytes),
                before_mode: item.before_mode,
                after_hash,
                deleted: false,
            });
            let suffix = if item.count == 1 { "" } else { "s" };
            summary_rows.push(format!("{}: {} edit{suffix}", item.rel, item.count));
            live_modified.insert(item.norm_path, item.updated);
        }
    } else {
        // Resource operations must execute in exact declared order per LSP §3.16.2.
        for op in ops {
            match op {
                PlannedWorkspaceOp::TextEdits { uri, edits } => {
                    let path = url_to_path(&uri).ok_or_else(|| {
                        RebarError::External(format!("Unsupported non-file URI in edit: {uri}"))
                    })?;
                    let norm_path = canonicalize_or_normalize(&path);
                    let before_bytes = tokio::fs::read(&norm_path).await?;
                    let before_mode = tokio::fs::metadata(&norm_path)
                        .await
                        .ok()
                        .as_ref()
                        .and_then(read_file_mode);
                    let original = String::from_utf8(before_bytes.clone())
                        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
                    let updated = apply_text_edits_to_string(&original, &edits)?;
                    tokio::fs::write(&norm_path, updated.as_bytes()).await?;

                    let after_hash = Some(sha256_hex(updated.as_bytes()));
                    if let Some(existing) = mutations
                        .iter_mut()
                        .find(|m| !m.deleted && mutation_current_path(m) == norm_path.as_path())
                    {
                        existing.after_hash = after_hash;
                    } else {
                        mutations.push(LspDiskMutation {
                            original_path: norm_path.clone(),
                            new_path: None,
                            before_bytes: Some(before_bytes),
                            before_mode,
                            after_hash,
                            deleted: false,
                        });
                    }

                    let rel = format_rel_path(&norm_path, cwd);
                    let suffix = if edits.len() == 1 { "" } else { "s" };
                    summary_rows.push(format!("{rel}: {} edit{suffix}", edits.len()));
                    live_modified.insert(norm_path, updated);
                }
                PlannedWorkspaceOp::CreateFile {
                    uri,
                    overwrite,
                    ignore_if_exists,
                } => {
                    let path = url_to_path(&uri).ok_or_else(|| {
                        RebarError::External(format!("Unsupported non-file URI: {uri}"))
                    })?;
                    let existed_file = path.is_file();
                    if path.exists() {
                        if ignore_if_exists && !overwrite {
                            continue;
                        }
                        if !overwrite {
                            return Err(RebarError::External(format!(
                                "Cannot create existing file: {}",
                                path.display()
                            )));
                        }
                    }
                    let prev_bytes = if existed_file {
                        Some(tokio::fs::read(&path).await?)
                    } else {
                        None
                    };
                    let prev_mode = if existed_file {
                        tokio::fs::metadata(&path)
                            .await
                            .ok()
                            .as_ref()
                            .and_then(read_file_mode)
                    } else {
                        None
                    };
                    if let Some(parent) = path.parent() {
                        tokio::fs::create_dir_all(parent).await?;
                    }
                    tokio::fs::write(&path, "").await?;
                    let norm_path = canonicalize_or_normalize(&path);
                    let empty_hash = Some(sha256_hex(b""));

                    if let Some(existing) = mutations.iter_mut().find(|m| {
                        (m.deleted && m.original_path == norm_path)
                            || (!m.deleted && mutation_current_path(m) == norm_path.as_path())
                    }) {
                        existing.deleted = false;
                        existing.after_hash = empty_hash;
                    } else {
                        mutations.push(LspDiskMutation {
                            original_path: norm_path.clone(),
                            new_path: None,
                            before_bytes: prev_bytes,
                            before_mode: prev_mode,
                            after_hash: empty_hash,
                            deleted: false,
                        });
                    }

                    summary_rows.push(format!("CREATE: {}", format_rel_path(&norm_path, cwd)));
                }
                PlannedWorkspaceOp::RenameFile {
                    old_uri,
                    new_uri,
                    overwrite,
                    ignore_if_exists,
                } => {
                    let old_path = url_to_path(&old_uri).ok_or_else(|| {
                        RebarError::External(format!("Unsupported non-file URI: {old_uri}"))
                    })?;
                    let new_path = url_to_path(&new_uri).ok_or_else(|| {
                        RebarError::External(format!("Unsupported non-file URI: {new_uri}"))
                    })?;
                    if new_path.exists() {
                        if ignore_if_exists && !overwrite {
                            continue;
                        }
                        if !overwrite {
                            return Err(RebarError::External(format!(
                                "Cannot overwrite existing rename target: {}",
                                new_path.display()
                            )));
                        }
                    }
                    if let Some(parent) = new_path.parent() {
                        tokio::fs::create_dir_all(parent).await?;
                    }
                    let old_norm = canonicalize_or_normalize(&old_path);
                    let old_is_file = old_norm.is_file();
                    let old_bytes = if old_is_file {
                        Some(tokio::fs::read(&old_norm).await?)
                    } else {
                        None
                    };
                    let old_mode = if old_is_file {
                        tokio::fs::metadata(&old_norm)
                            .await
                            .ok()
                            .as_ref()
                            .and_then(read_file_mode)
                    } else {
                        None
                    };
                    tokio::fs::rename(&old_path, &new_path).await?;
                    let new_norm = canonicalize_or_normalize(&new_path);
                    paths_to_close.push(old_norm.clone());

                    if old_is_file {
                        let post_hash = tokio::fs::read(&new_norm)
                            .await
                            .ok()
                            .map(|b| sha256_hex(&b));
                        if let Some(existing) = mutations
                            .iter_mut()
                            .find(|m| !m.deleted && mutation_current_path(m) == old_norm.as_path())
                        {
                            if existing.original_path == new_norm {
                                existing.new_path = None;
                            } else {
                                existing.new_path = Some(new_norm.clone());
                            }
                            existing.after_hash = post_hash;
                        } else if let Some(bytes) = old_bytes {
                            mutations.push(LspDiskMutation {
                                original_path: old_norm.clone(),
                                new_path: Some(new_norm.clone()),
                                before_bytes: Some(bytes),
                                before_mode: old_mode,
                                after_hash: post_hash,
                                deleted: false,
                            });
                        }
                    }

                    let moved_keys: Vec<PathBuf> = live_modified
                        .keys()
                        .filter(|p| p.starts_with(&old_norm))
                        .cloned()
                        .collect();
                    let mut remapped_any = false;
                    for old_key in moved_keys {
                        if let Some(content) = live_modified.remove(&old_key) {
                            let dest = if old_key == old_norm {
                                new_norm.clone()
                            } else if let Ok(rel) = old_key.strip_prefix(&old_norm) {
                                new_norm.join(rel)
                            } else {
                                continue;
                            };
                            live_modified.insert(dest, content);
                            remapped_any = true;
                        }
                    }
                    if !remapped_any && new_norm.is_file() {
                        if let Ok(content) = tokio::fs::read_to_string(&new_norm).await {
                            live_modified.insert(new_norm.clone(), content);
                        }
                    }

                    summary_rows.push(format!(
                        "RENAME: {} → {}",
                        format_rel_path(&old_path, cwd),
                        format_rel_path(&new_path, cwd)
                    ));
                }
                PlannedWorkspaceOp::DeleteFile {
                    uri,
                    recursive,
                    ignore_if_not_exists,
                } => {
                    let path = url_to_path(&uri).ok_or_else(|| {
                        RebarError::External(format!("Unsupported non-file URI: {uri}"))
                    })?;
                    if !path.exists() {
                        if ignore_if_not_exists {
                            continue;
                        }
                        return Err(RebarError::NotFound(format!(
                            "Cannot delete missing path: {}",
                            path.display()
                        )));
                    }
                    let del_norm = canonicalize_or_normalize(&path);
                    let meta = tokio::fs::metadata(&path).await?;
                    if meta.is_dir() {
                        let files_in_dir = if recursive {
                            collect_files_in_dir(&del_norm).await
                        } else {
                            Vec::new()
                        };
                        let mut dir_snapshots = Vec::with_capacity(files_in_dir.len());
                        for f in files_in_dir {
                            if let Ok(bytes) = tokio::fs::read(&f).await {
                                let mode = tokio::fs::metadata(&f)
                                    .await
                                    .ok()
                                    .as_ref()
                                    .and_then(read_file_mode);
                                dir_snapshots.push((f, bytes, mode));
                            }
                        }
                        if recursive {
                            tokio::fs::remove_dir_all(&path).await?;
                        } else {
                            tokio::fs::remove_dir(&path).await?;
                        }
                        for (file_path, bytes, mode) in dir_snapshots {
                            if let Some(pos) = mutations.iter().position(|m| {
                                !m.deleted && mutation_current_path(m) == file_path.as_path()
                            }) {
                                if mutations[pos].before_bytes.is_none() {
                                    mutations.remove(pos);
                                } else {
                                    mutations[pos].new_path = None;
                                    mutations[pos].after_hash = None;
                                    mutations[pos].deleted = true;
                                }
                            } else {
                                mutations.push(LspDiskMutation {
                                    original_path: file_path,
                                    new_path: None,
                                    before_bytes: Some(bytes),
                                    before_mode: mode,
                                    after_hash: None,
                                    deleted: true,
                                });
                            }
                        }
                    } else {
                        let before_bytes = tokio::fs::read(&del_norm).await?;
                        let before_mode = read_file_mode(&meta);
                        tokio::fs::remove_file(&path).await?;
                        if let Some(pos) = mutations.iter().position(|m| {
                            !m.deleted && mutation_current_path(m) == del_norm.as_path()
                        }) {
                            if mutations[pos].before_bytes.is_none() {
                                mutations.remove(pos);
                            } else {
                                mutations[pos].new_path = None;
                                mutations[pos].after_hash = None;
                                mutations[pos].deleted = true;
                            }
                        } else {
                            mutations.push(LspDiskMutation {
                                original_path: del_norm.clone(),
                                new_path: None,
                                before_bytes: Some(before_bytes),
                                before_mode,
                                after_hash: None,
                                deleted: true,
                            });
                        }
                    }
                    paths_to_close.push(del_norm.clone());
                    live_modified.retain(|p, _| !p.starts_with(&del_norm));
                    summary_rows.push(format!("DELETE: {}", format_rel_path(&path, cwd)));
                }
            }
        }
    }

    let mut touched_set = BTreeSet::new();
    for m in &mutations {
        if !m.deleted {
            let current = mutation_current_path(m);
            if current.is_file() {
                touched_set.insert(current.to_path_buf());
            }
        }
    }
    let touched_files: Vec<PathBuf> = touched_set.into_iter().collect();

    let mut out = String::from("Applied rename:");
    for row in summary_rows {
        let _ = write!(out, "\n  {row}");
    }

    Ok(AppliedWorkspaceEdit {
        summary_text: out,
        mutations,
        touched_files,
        live_modified,
        paths_to_close,
    })
}

async fn apply_workspace_edit_to_disk(
    client: &LspClient,
    edit: &WorkspaceEdit,
    cwd: &Path,
    reviewed: Option<&BTreeMap<PathBuf, String>>,
) -> RebarResult<(String, Vec<LspDiskMutation>, Vec<PathBuf>)> {
    let applied = apply_workspace_edit_files(edit, cwd, reviewed).await?;

    // Close open documents removed or moved away from their old paths.
    for closed_path in applied.paths_to_close {
        client.close_open_docs_under(&closed_path).await;
    }

    // Sync live modified files back to the LSP so subsequent queries observe the renamed symbols.
    for (path, content) in applied.live_modified {
        if !path.is_file() {
            continue;
        }
        let lang_id = detect_language(&path).map_or("plaintext", |(_, id)| id);
        let _ = client
            .sync_file_content(&path, lang_id, &content, false)
            .await;
    }

    Ok((
        applied.summary_text,
        applied.mutations,
        applied.touched_files,
    ))
}

fn canonicalize_with_ancestor(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let normalized = lexical_normalize(path);
    let mut tail = Vec::new();
    let mut cur = normalized.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut out = canon_parent;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        if parent == cur {
            break;
        }
        cur = parent;
    }
    normalized
}

// =============================================================================
// Public Tool Entrypoints: `run_lsp`, `run_lsp_detailed`, `run_lsp_rename`,
// `run_lsp_rename_detailed`, `collect_post_edit_diagnostics`, `sync_reverted_paths`
// =============================================================================

/// Execute a read-only LSP navigation, diagnostics, or impact query.
pub async fn run_lsp(
    manager: &LspManager,
    cwd: &Path,
    args: LspArgs,
    cancel: CancellationToken,
) -> RebarResult<ToolResult> {
    run_lsp_detailed(manager, cwd, args, cancel)
        .await
        .map(|detailed| detailed.tool_result)
}

/// Execute a read-only LSP query using the default preview byte budget and optionally return
/// full structured data for the result store.
pub async fn run_lsp_detailed(
    manager: &LspManager,
    cwd: &Path,
    args: LspArgs,
    cancel: CancellationToken,
) -> RebarResult<LspDetailedResult> {
    run_lsp_detailed_with_budget(
        manager,
        cwd,
        args,
        crate::results::DEFAULT_PREVIEW_BYTES,
        cancel,
    )
    .await
}

/// Execute a read-only LSP query honoring a caller-supplied inline `preview_bytes` budget
/// (e.g. 8,192 B for Antigravity, 12,288 B default) and optionally returning full structured
/// data for persistence in the workspace result store.
pub async fn run_lsp_detailed_with_budget(
    manager: &LspManager,
    cwd: &Path,
    args: LspArgs,
    preview_bytes: usize,
    cancel: CancellationToken,
) -> RebarResult<LspDetailedResult> {
    if !is_readonly_action(&args.action) {
        return Err(RebarError::InvalidInput(format!(
            "The lsp tool is read-only; action '{}' is not allowed. Use lsp_rename for symbol renames.",
            args.action
        )));
    }
    if cancel.is_cancelled() {
        return Err(RebarError::Cancelled("lsp cancelled.".to_string()));
    }
    if args.limit == Some(0) {
        return Err(RebarError::InvalidInput("limit must be >= 1.".to_string()));
    }

    let action = match args.action.as_str() {
        "typeDefinition" => "type_definition",
        other => other,
    };

    if action == "status" {
        if let Some(file) = args.file.as_deref().filter(|p| *p != "*") {
            return Ok(LspDetailedResult::plain(
                requests::status_for_file(manager, cwd, file, &cancel).await?,
            ));
        }
        return Ok(LspDetailedResult::plain(run_status(manager, cwd).await?));
    }

    // Workspace symbols: `action == "symbols"` with `file == "*"` (or omitted with `query`).
    if action == "symbols" && matches!(args.file.as_deref(), Some("*") | None) {
        return run_workspace_symbols(manager, cwd, &args, preview_bytes, &cancel).await;
    }

    // Workspace-level diagnostics fallback when `file == "*"`.
    if action == "diagnostics" && args.file.as_deref() == Some("*") {
        return run_workspace_cached_diagnostics(manager, cwd, args.limit, preview_bytes).await;
    }

    let raw_file = args.file.as_deref().ok_or_else(|| {
        RebarError::InvalidInput(format!(
            "file parameter is required for LSP action '{action}'."
        ))
    })?;
    let target_file = resolve_target_file(cwd, raw_file).await?;

    // Impact resolves target file & symbol BEFORE acquiring an LSP client so it can seamlessly
    // fall back to Tier 2 tree-sitter syntactic analysis when no LSP server is installed.
    if action == "impact" {
        return run_impact(manager, &target_file, cwd, &args, preview_bytes, &cancel).await;
    }

    let (client, language_id) = manager
        .get_or_start_for_file(&target_file, cwd, &cancel)
        .await?;

    let target_uri_preview = path_to_url(&target_file)?;
    let target_key = uri_norm_key(&target_uri_preview);

    // Sync any other open documents from disk so cross-file queries never see stale overlays.
    let before_reconcile_progress = client.progress_snapshot().await;
    let reconciled_any = client.reconcile_open_docs(Some(&target_key)).await;
    if client.language_family == LanguageFamily::Swift
        && action != "diagnostics"
        && action != "symbols"
    {
        client
            .sync_file_from_disk(&target_file, language_id, false)
            .await?;
        client.ensure_swift_index(&cancel).await?;
    }

    match action {
        "diagnostics" => {
            let mut active_client = client;
            async fn sync_and_fetch(
                c: &LspClient,
                file: &Path,
                language_id: &str,
                before_progress: ProgressSnapshot,
                reconciled_any: bool,
                cwd: &Path,
                cancel: &CancellationToken,
            ) -> RebarResult<DiagnosticsReport> {
                let pull_supported = c.supports_pull_diagnostics().await;
                let before_rev = c.diagnostics_revision().await;
                let (uri, version, changed_or_opened) = c
                    .sync_file_from_disk(file, language_id, !pull_supported)
                    .await?;
                c.fetch_diagnostics(
                    &uri,
                    version,
                    before_rev,
                    before_progress,
                    changed_or_opened || reconciled_any,
                    None,
                    cwd,
                    cancel,
                )
                .await
            }

            let mut report = match sync_and_fetch(
                &active_client,
                &target_file,
                language_id,
                before_reconcile_progress,
                reconciled_any,
                cwd,
                &cancel,
            )
            .await
            {
                Ok(r) => r,
                Err(first_err) if !active_client.is_alive() && !cancel.is_cancelled() => {
                    // Server crashed mid-check (e.g. tsrs segfault): demote it and retry once on the fallback server.
                    manager.record_crashed_client(&active_client).await;
                    match manager
                        .get_or_start_for_file(&target_file, cwd, &cancel)
                        .await
                    {
                        Ok((fallback, _))
                            if fallback.command_path != active_client.command_path =>
                        {
                            active_client = fallback;
                            let fb_prog = active_client.progress_snapshot().await;
                            sync_and_fetch(
                                &active_client,
                                &target_file,
                                language_id,
                                fb_prog,
                                false,
                                cwd,
                                &cancel,
                            )
                            .await?
                        }
                        _ => return Err(first_err),
                    }
                }
                Err(err) => return Err(err),
            };
            sort_diagnostics(&mut report.diagnostics);

            let rel_path = format_rel_path(&target_file, cwd);
            let server_id = active_client.server_id.as_str();

            let blocking_note = if report.workspace_blocking_errors.is_empty() {
                None
            } else {
                let blockers = report
                    .workspace_blocking_errors
                    .iter()
                    .map(|(p, n)| {
                        let noun = if *n == 1 { "error" } else { "errors" };
                        format!("{p}: {n} {noun}")
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                Some(blockers)
            };

            let partial = report.incomplete_reason.is_some() || blocking_note.is_some();
            let issues = report
                .diagnostics
                .iter()
                .filter(|d| is_error_or_warning(d.severity))
                .count();
            let diagnostic_result = |text: String| {
                ToolResult::with_structured(
                    vec![crate::types::ContentItem::text(text)],
                    json!({"file":rel_path,"server":server_id,"issues":issues,
                    "checked":usize::from(!partial),"unchecked":usize::from(partial),
                    "state":if partial{"partial"}else if issues>0{"issues"}else{"clean"}}),
                )
            };
            if report.diagnostics.is_empty() {
                if let Some(reason) = report.incomplete_reason {
                    return Ok(LspDetailedResult::plain(diagnostic_result(format!(
                        "{rel_path}: no diagnostics returned. Partial check, results may be incomplete ({reason}) (via {server_id})"
                    ))));
                }
                if let Some(blockers) = blocking_note {
                    return Ok(LspDetailedResult::plain(diagnostic_result(format!(
                        "{rel_path}: not checked by rustc (via {server_id}) — another target/file in this Rust workspace has compile errors ({blockers}). Fix those errors first and re-check."
                    ))));
                }
                return Ok(LspDetailedResult::plain(diagnostic_result(format!(
                    "{rel_path}: no issues (via {server_id})"
                ))));
            }

            let diags = &report.diagnostics;
            let total = diags.len();
            let preview_limit = args.limit.unwrap_or(DEFAULT_PREVIEW_ITEMS);

            let mut all_lines = Vec::with_capacity(total);
            let mut items = Vec::with_capacity(total);
            for d in diags {
                all_lines.push(format_diagnostic_line(d, &rel_path));
                let mut item = diagnostic_to_json(d, &rel_path);
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("server".to_string(), json!(server_id));
                }
                items.push(item);
            }
            let header = format!("Diagnostics for {rel_path} (via {server_id}):");
            let mut status_suffix = String::new();
            if let Some(reason) = &report.incomplete_reason {
                let _ = write!(
                    status_suffix,
                    "\nNote: partial check, results may be incomplete ({reason})."
                );
            } else if let Some(blockers) = &blocking_note {
                let _ = write!(
                    status_suffix,
                    "\nNote: {rel_path} was not checked by rustc because another target/file in this Rust workspace has compile errors ({blockers})."
                );
            }
            let full_text = format!("{header}\n{}{status_suffix}", all_lines.join("\n"));
            let budgeted = render_budgeted_list(
                Some(&header),
                &all_lines,
                preview_limit,
                preview_bytes,
                "diagnostic(s)",
            );
            let preview_text = if budgeted.truncated {
                format!("{}{status_suffix}", budgeted.preview_text)
            } else {
                full_text.clone()
            };
            let summary = format!("lsp diagnostics {rel_path} ({total} issue(s), via {server_id})");
            Ok(LspDetailedResult {
                tool_result: diagnostic_result(preview_text),
                stored: Some((
                    summary,
                    total,
                    budgeted.shown,
                    budgeted.truncated,
                    full_text,
                    Value::Array(items),
                )),
                next_offset: None,
            })
        }

        "symbols" => {
            let (uri, _, _) = client
                .sync_file_from_disk(&target_file, language_id, false)
                .await?;
            let val = client
                .request_raw(
                    "textDocument/documentSymbol",
                    json!({ "textDocument": { "uri": uri.as_str() } }),
                    DEFAULT_REQUEST_TIMEOUT,
                    &cancel,
                )
                .await?;

            let parsed: Option<DocumentSymbolResponse> = if val.is_null() {
                None
            } else {
                serde_json::from_value(val).map_err(|err| {
                    RebarError::External(format!("Failed parsing documentSymbol response: {err}"))
                })?
            };

            let rel_path = format_rel_path(&target_file, cwd);
            let needle = args
                .query
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .map(str::to_ascii_lowercase);

            let mut lines = Vec::new();
            let mut structured = Vec::new();
            match parsed {
                None => {}
                Some(DocumentSymbolResponse::Nested(syms)) => {
                    let mut containers = Vec::new();
                    if let Some(ref n) = needle {
                        collect_matching_document_symbols(
                            &syms,
                            &rel_path,
                            n,
                            &mut containers,
                            &mut lines,
                            &mut structured,
                        );
                    } else {
                        for sym in &syms {
                            collect_document_symbol_tree(
                                sym,
                                &rel_path,
                                0,
                                &mut containers,
                                &mut lines,
                                &mut structured,
                            );
                        }
                    }
                }
                Some(DocumentSymbolResponse::Flat(syms)) => {
                    for sym in &syms {
                        if let Some(ref n) = needle {
                            let name_match = sym.name.to_ascii_lowercase().contains(n);
                            let container_match = sym
                                .container_name
                                .as_deref()
                                .is_some_and(|c| c.to_ascii_lowercase().contains(n));
                            if !name_match && !container_match {
                                continue;
                            }
                        }
                        let kind = symbol_kind_name(sym.kind);
                        let line = sym.location.range.start.line.saturating_add(1);
                        let column = sym.location.range.start.character.saturating_add(1);
                        let sym_path = format_url_rel(&sym.location.uri, cwd);
                        let container = sym
                            .container_name
                            .as_deref()
                            .filter(|c| !c.is_empty())
                            .map(|c| format!(" ({c})"))
                            .unwrap_or_default();
                        lines.push(format!("[{kind}] {}{container} @ line {line}", sym.name));
                        structured.push(StructuredSymbol {
                            name: sym.name.clone(),
                            kind,
                            path: sym_path,
                            line: Some(line),
                            column: Some(column),
                            container: sym.container_name.clone().filter(|c| !c.is_empty()),
                        });
                    }
                }
            }

            if lines.is_empty() {
                return Ok(LspDetailedResult::plain(ToolResult::text(
                    match args.query.as_deref() {
                        Some(q) if !q.trim().is_empty() => {
                            format!("No symbols matching \"{}\" in {rel_path}.", q.trim())
                        }
                        _ => format!("No symbols found in {rel_path}."),
                    },
                )));
            }

            let total = lines.len();
            let preview_limit = args.limit.unwrap_or(DEFAULT_PREVIEW_ITEMS);

            let header = format!("Symbols in {rel_path}:");
            let mut full_text = header.clone();
            for line in &lines {
                let _ = write!(full_text, "\n  {line}");
            }
            let budgeted = render_budgeted_list(
                Some(&header),
                &lines,
                preview_limit,
                preview_bytes,
                "symbol(s)",
            );
            let preview_text = if budgeted.truncated {
                budgeted.preview_text
            } else {
                full_text.clone()
            };

            let items_json =
                Value::Array(structured.iter().map(structured_symbol_to_json).collect());
            let summary = format!("lsp symbols {rel_path} ({total} symbol(s))");
            Ok(LspDetailedResult {
                tool_result: ToolResult::text(preview_text),
                stored: Some((
                    summary,
                    total,
                    budgeted.shown,
                    budgeted.truncated,
                    full_text,
                    items_json,
                )),
                next_offset: None,
            })
        }

        "definition" | "type_definition" | "implementation" => {
            let (uri, _, _) = client
                .sync_file_from_disk(&target_file, language_id, false)
                .await?;
            let position = resolve_position_in_file(
                &target_file,
                args.line,
                args.column,
                args.symbol.as_deref(),
                args.occurrence,
            )
            .await?;
            client
                .wait_for_progress_idle(PROGRESS_WAIT_TIMEOUT, &cancel)
                .await;

            let (method, label) = match action {
                "definition" => ("textDocument/definition", "definition"),
                "type_definition" => ("textDocument/typeDefinition", "type definition"),
                _ => ("textDocument/implementation", "implementation"),
            };

            let val = client
                .request_raw(
                    method,
                    json!({ "textDocument": { "uri": uri.as_str() }, "position": position }),
                    DEFAULT_REQUEST_TIMEOUT,
                    &cancel,
                )
                .await?;

            let resp: Option<GotoDefinitionResponse> = if val.is_null() {
                None
            } else {
                serde_json::from_value(val).map_err(|err| {
                    RebarError::External(format!("Failed parsing {method} response: {err}"))
                })?
            };
            let locations = normalize_goto_response(resp);
            Ok(LspDetailedResult::plain(ToolResult::text(
                format_locations(&locations, cwd, label, args.limit).await,
            )))
        }

        "references" => {
            let (uri, _, _) = client
                .sync_file_from_disk(&target_file, language_id, false)
                .await?;
            let target_text = tokio::fs::read_to_string(&target_file).await?;
            let position = resolve_position_in_text(
                &target_text,
                args.line,
                args.column,
                args.symbol.as_deref(),
                args.occurrence,
            )?;
            let query_symbol = resolve_query_symbol_name(
                &target_text,
                position,
                args.symbol.as_deref(),
                args.occurrence,
            );
            let workspace_scan = if let Some(ref sym) = query_symbol {
                let scan =
                    scan_workspace_symbol_mentions(cwd, client.language_family, sym, &cancel)
                        .await?;
                client.prime_ts_projects_for_scan(&scan, &cancel).await;
                Some(scan)
            } else {
                None
            };
            client
                .wait_for_progress_idle(PROGRESS_WAIT_TIMEOUT, &cancel)
                .await;

            let fetch_refs = || async {
                let val = client
                    .request_raw(
                        "textDocument/references",
                        json!({
                            "textDocument": { "uri": uri.as_str() },
                            "position": position,
                            "context": { "includeDeclaration": true }
                        }),
                        DEFAULT_REQUEST_TIMEOUT,
                        &cancel,
                    )
                    .await?;
                if val.is_null() {
                    Ok(Vec::new())
                } else {
                    serde_json::from_value::<Vec<Location>>(val).map_err(|err| {
                        RebarError::External(format!("Failed parsing references response: {err}"))
                    })
                }
            };

            let mut locations: Vec<Location> = Vec::new();
            for attempt in 0..3 {
                locations = fetch_refs().await?;

                if attempt == 2
                    || (!locations.is_empty()
                        && !is_only_queried_declaration(&locations, &uri, position))
                {
                    break;
                }

                client
                    .wait_for_progress_idle(Duration::from_secs(2), &cancel)
                    .await;
                tokio::select! {
                    _ = cancel.cancelled() => {
                        return Err(RebarError::Cancelled("lsp references cancelled.".to_string()));
                    }
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }

            let coverage_notice = if let Some(ref scan) = workspace_scan {
                let mut guard = evaluate_coverage_guard(scan, &locations_covered_files(&locations));
                if !guard.unlisted_code.is_empty() {
                    let opened = client
                        .open_unlisted_files_for_retry(&guard.unlisted_code, &cancel)
                        .await;
                    if opened == 0 {
                        client
                            .wait_for_progress_idle(Duration::from_secs(2), &cancel)
                            .await;
                        tokio::select! {
                            _ = cancel.cancelled() => {
                                return Err(RebarError::Cancelled("lsp references cancelled.".to_string()));
                            }
                            _ = tokio::time::sleep(Duration::from_millis(150)) => {}
                        }
                    }
                    locations = fetch_refs().await?;
                    guard = evaluate_coverage_guard(scan, &locations_covered_files(&locations));
                }
                format_coverage_guard_notice(&guard, "references", &client.server_id, false)
            } else {
                None
            };

            let preview_limit = args.limit.unwrap_or(DEFAULT_PREVIEW_ITEMS);
            let mut formatted = format_locations_detailed(
                &locations,
                cwd,
                "reference",
                preview_limit,
                preview_bytes,
            )
            .await;
            if let Some(ref notice) = coverage_notice {
                let _ = write!(formatted.preview_text, "\n\n{notice}");
                let _ = write!(formatted.full_text, "\n\n{notice}");
            }
            let stored = if formatted.total > 0 {
                let rel_target = format_rel_path(&target_file, cwd);
                let summary = format!(
                    "lsp references {rel_target}:{} ({} reference(s))",
                    position.line.saturating_add(1),
                    formatted.total
                );
                Some((
                    summary,
                    formatted.total,
                    formatted.shown,
                    formatted.truncated,
                    formatted.full_text,
                    formatted.items_json,
                ))
            } else {
                None
            };
            Ok(LspDetailedResult {
                tool_result: ToolResult::text(formatted.preview_text),
                stored,
                next_offset: None,
            })
        }

        "hover" => {
            let (uri, _, _) = client
                .sync_file_from_disk(&target_file, language_id, false)
                .await?;
            let position = resolve_position_in_file(
                &target_file,
                args.line,
                args.column,
                args.symbol.as_deref(),
                args.occurrence,
            )
            .await?;

            let val = client
                .request_raw(
                    "textDocument/hover",
                    json!({ "textDocument": { "uri": uri.as_str() }, "position": position }),
                    DEFAULT_REQUEST_TIMEOUT,
                    &cancel,
                )
                .await?;

            if val.is_null() {
                return Ok(LspDetailedResult::plain(ToolResult::text(
                    "No hover information.",
                )));
            }
            let hover: Hover = serde_json::from_value(val).map_err(|err| {
                RebarError::External(format!("Failed parsing hover response: {err}"))
            })?;
            let text = extract_hover_text(&hover);
            if text.is_empty() {
                Ok(LspDetailedResult::plain(ToolResult::text(
                    "No hover information.",
                )))
            } else {
                Ok(LspDetailedResult::plain(ToolResult::text(text)))
            }
        }

        "incoming_calls" | "outgoing_calls" => {
            let (uri, _, _) = client
                .sync_file_from_disk(&target_file, language_id, false)
                .await?;
            let target_text = tokio::fs::read_to_string(&target_file).await?;
            let position = resolve_position_in_text(
                &target_text,
                args.line,
                args.column,
                args.symbol.as_deref(),
                args.occurrence,
            )?;
            if action == "incoming_calls" && client.language_family == LanguageFamily::TypeScript {
                if let Some(sym) = resolve_query_symbol_name(
                    &target_text,
                    position,
                    args.symbol.as_deref(),
                    args.occurrence,
                ) {
                    if let Ok(scan) =
                        scan_workspace_symbol_mentions(cwd, client.language_family, &sym, &cancel)
                            .await
                    {
                        client.prime_ts_projects_for_scan(&scan, &cancel).await;
                    }
                }
            }
            client
                .wait_for_progress_idle(PROGRESS_WAIT_TIMEOUT, &cancel)
                .await;

            let prep_val = client
                .request_raw(
                    "textDocument/prepareCallHierarchy",
                    json!({ "textDocument": { "uri": uri.as_str() }, "position": position }),
                    DEFAULT_REQUEST_TIMEOUT,
                    &cancel,
                )
                .await?;

            let items: Vec<CallHierarchyItem> = if prep_val.is_null() {
                Vec::new()
            } else {
                serde_json::from_value(prep_val).map_err(|err| {
                    RebarError::External(format!(
                        "Failed parsing prepareCallHierarchy response: {err}"
                    ))
                })?
            };

            let Some(item) = items.into_iter().next() else {
                return Ok(LspDetailedResult::plain(ToolResult::text(
                    "No call hierarchy item found at this position.",
                )));
            };

            let item_val = serde_json::to_value(&item)?;
            let preview_limit = args.limit.unwrap_or(DEFAULT_PREVIEW_ITEMS);
            if action == "incoming_calls" {
                let val = client
                    .request_raw(
                        "callHierarchy/incomingCalls",
                        json!({ "item": item_val }),
                        DEFAULT_REQUEST_TIMEOUT,
                        &cancel,
                    )
                    .await?;
                let calls: Vec<CallHierarchyIncomingCall> = if val.is_null() {
                    Vec::new()
                } else {
                    serde_json::from_value(val).map_err(|err| {
                        RebarError::External(format!(
                            "Failed parsing incomingCalls response: {err}"
                        ))
                    })?
                };
                if calls.is_empty() {
                    return Ok(LspDetailedResult::plain(ToolResult::text(format!(
                        "No incoming calls for {}.",
                        item.name
                    ))));
                }
                let total = calls.len();
                let header = format!("Found {total} incoming call(s) to {}:", item.name);
                let mut rows = Vec::with_capacity(total);
                let mut json_items = Vec::with_capacity(total);
                for call in &calls {
                    let rel = format_url_rel(&call.from.uri, cwd);
                    let pos = call
                        .from_ranges
                        .first()
                        .map_or(call.from.selection_range.start, |r| r.start);
                    let kind = symbol_kind_name(call.from.kind);
                    let line = pos.line.saturating_add(1);
                    let column = pos.character.saturating_add(1);
                    rows.push(format!(
                        "[{kind}] {} @ {rel}:{line}:{column}",
                        call.from.name
                    ));
                    json_items.push(json!({
                        "name": call.from.name,
                        "kind": kind,
                        "path": rel,
                        "line": line,
                        "column": column,
                        "target": item.name,
                    }));
                }
                let mut full_text = header.clone();
                for row in &rows {
                    let _ = write!(full_text, "\n  {row}");
                }
                let budgeted =
                    render_budgeted_list(Some(&header), &rows, preview_limit, preview_bytes, "");
                let preview_text = if budgeted.truncated {
                    budgeted.preview_text
                } else {
                    full_text.clone()
                };
                let summary = format!("lsp incoming_calls {} ({total} caller(s))", item.name);
                Ok(LspDetailedResult {
                    tool_result: ToolResult::text(preview_text),
                    stored: Some((
                        summary,
                        total,
                        budgeted.shown,
                        budgeted.truncated,
                        full_text,
                        Value::Array(json_items),
                    )),
                    next_offset: None,
                })
            } else {
                let val = client
                    .request_raw(
                        "callHierarchy/outgoingCalls",
                        json!({ "item": item_val }),
                        DEFAULT_REQUEST_TIMEOUT,
                        &cancel,
                    )
                    .await?;
                let calls: Vec<CallHierarchyOutgoingCall> = if val.is_null() {
                    Vec::new()
                } else {
                    serde_json::from_value(val).map_err(|err| {
                        RebarError::External(format!(
                            "Failed parsing outgoingCalls response: {err}"
                        ))
                    })?
                };
                if calls.is_empty() {
                    return Ok(LspDetailedResult::plain(ToolResult::text(format!(
                        "No outgoing calls from {}.",
                        item.name
                    ))));
                }
                let total = calls.len();
                let header = format!("Found {total} outgoing call(s) from {}:", item.name);
                let mut rows = Vec::with_capacity(total);
                let mut json_items = Vec::with_capacity(total);
                for call in &calls {
                    let rel = format_url_rel(&call.to.uri, cwd);
                    let pos = call.to.selection_range.start;
                    let kind = symbol_kind_name(call.to.kind);
                    let line = pos.line.saturating_add(1);
                    let column = pos.character.saturating_add(1);
                    rows.push(format!("[{kind}] {} @ {rel}:{line}:{column}", call.to.name));
                    json_items.push(json!({
                        "name": call.to.name,
                        "kind": kind,
                        "path": rel,
                        "line": line,
                        "column": column,
                        "caller": item.name,
                    }));
                }
                let mut full_text = header.clone();
                for row in &rows {
                    let _ = write!(full_text, "\n  {row}");
                }
                let budgeted =
                    render_budgeted_list(Some(&header), &rows, preview_limit, preview_bytes, "");
                let preview_text = if budgeted.truncated {
                    budgeted.preview_text
                } else {
                    full_text.clone()
                };
                let summary = format!("lsp outgoing_calls {} ({total} callee(s))", item.name);
                Ok(LspDetailedResult {
                    tool_result: ToolResult::text(preview_text),
                    stored: Some((
                        summary,
                        total,
                        budgeted.shown,
                        budgeted.truncated,
                        full_text,
                        Value::Array(json_items),
                    )),
                    next_offset: None,
                })
            }
        }

        other => Err(RebarError::InvalidInput(format!(
            "Unsupported LSP action: '{other}'."
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_lsp_impact_tier1(
    client: &LspClient,
    target_file: &Path,
    language_id: &str,
    target_text: &str,
    position: Position,
    cwd: &Path,
    max_depth: u32,
    collect_limit: usize,
    cancel: &CancellationToken,
) -> RebarResult<Result<(Vec<ImpactEntry>, Option<String>), String>> {
    let target_uri_preview = path_to_url(target_file)?;
    let target_key_preview = uri_norm_key(&target_uri_preview);
    client.reconcile_open_docs(Some(&target_key_preview)).await;

    let (uri, _, _) = match client
        .sync_file_content(target_file, language_id, target_text, false)
        .await
    {
        Ok(synced) => synced,
        Err(RebarError::Cancelled(msg)) => return Err(RebarError::Cancelled(msg)),
        Err(err) => return Ok(Err(err.to_string())),
    };
    client
        .wait_for_progress_idle(PROGRESS_WAIT_TIMEOUT, cancel)
        .await;

    let target_key = uri_norm_key(&uri);
    client.ensure_swift_index(cancel).await?;
    let mut line_cache = SourceLineCache::default();

    // 1. Try call hierarchy (`prepareCallHierarchy` + bounded BFS over `incomingCalls`).
    let mut root_item: Option<CallHierarchyItem> = None;
    let mut call_hierarchy_succeeded = false;
    let mut call_hierarchy_error: Option<String> = None;

    match client
        .request_rpc(
            "textDocument/prepareCallHierarchy",
            json!({ "textDocument": { "uri": uri.as_str() }, "position": position }),
            DEFAULT_REQUEST_TIMEOUT,
            cancel,
        )
        .await
    {
        Ok(Ok(prep_val)) => {
            call_hierarchy_succeeded = true;
            let items: Vec<CallHierarchyItem> = if prep_val.is_null() {
                Vec::new()
            } else {
                serde_json::from_value(prep_val).unwrap_or_default()
            };
            root_item = items.into_iter().next();
        }
        Ok(Err(rpc_err)) if rpc_err.is_method_not_found() => {}
        Ok(Err(rpc_err)) => {
            call_hierarchy_error = Some(format!(
                "{} (textDocument/prepareCallHierarchy): {rpc_err}",
                client.server_id
            ));
        }
        Err(RebarError::Cancelled(msg)) => return Err(RebarError::Cancelled(msg)),
        Err(err) => {
            call_hierarchy_error = Some(err.to_string());
        }
    }

    let mut seen_sites: HashSet<(String, u32, u32)> = HashSet::new();
    let mut d1_call_ranges: Vec<(String, Range)> = Vec::new();
    let mut bfs_entries: Vec<ImpactEntry> = Vec::new();

    if let Some(ref root) = root_item {
        let root_key = (
            uri_norm_key(&root.uri),
            root.selection_range.start.line,
            root.name.clone(),
        );
        let mut graph = ImpactBfsGraph::new(root_key, max_depth, collect_limit);
        let mut queue: VecDeque<(CallHierarchyItem, u32, Option<usize>)> = VecDeque::new();
        queue.push_back((root.clone(), 0, None));

        while let Some((current_item, current_depth, parent_idx)) = queue.pop_front() {
            if cancel.is_cancelled() {
                return Err(RebarError::Cancelled("lsp impact cancelled.".to_string()));
            }
            if !graph.can_expand(current_depth) {
                continue;
            }

            let item_val = serde_json::to_value(&current_item)?;
            let calls: Vec<CallHierarchyIncomingCall> = match client
                .request_rpc(
                    "callHierarchy/incomingCalls",
                    json!({ "item": item_val }),
                    DEFAULT_REQUEST_TIMEOUT,
                    cancel,
                )
                .await
            {
                Ok(Ok(val)) if !val.is_null() => serde_json::from_value(val).unwrap_or_default(),
                Err(RebarError::Cancelled(msg)) => return Err(RebarError::Cancelled(msg)),
                _ => Vec::new(),
            };

            let mut sorted_calls: Vec<(String, CallHierarchyIncomingCall)> = calls
                .into_iter()
                .map(|call| (format_url_rel(&call.from.uri, cwd), call))
                .collect();
            sorted_calls.sort_by(|(rel_a, a), (rel_b, b)| {
                rel_a
                    .cmp(rel_b)
                    .then_with(|| {
                        a.from
                            .selection_range
                            .start
                            .line
                            .cmp(&b.from.selection_range.start.line)
                    })
                    .then_with(|| {
                        a.from
                            .selection_range
                            .start
                            .character
                            .cmp(&b.from.selection_range.start.character)
                    })
                    .then_with(|| a.from.name.cmp(&b.from.name))
            });

            let next_depth = current_depth + 1;
            for (rel_path, call) in sorted_calls {
                if graph.is_full() {
                    break;
                }
                let caller_uri_key = uri_norm_key(&call.from.uri);
                let caller_key = (
                    caller_uri_key.clone(),
                    call.from.selection_range.start.line,
                    call.from.name.clone(),
                );
                let pos = call
                    .from_ranges
                    .first()
                    .map_or(call.from.selection_range.start, |r| r.start);
                let snippet = match url_to_path(&call.from.uri) {
                    Some(path) => line_cache
                        .get_trimmed_line(&path, pos.line)
                        .await
                        .unwrap_or_default(),
                    None => String::new(),
                };
                let is_test = is_test_path(&rel_path);
                let entry = ImpactEntry {
                    depth: next_depth,
                    rel_path,
                    line: pos.line.saturating_add(1),
                    column: pos.character.saturating_add(1),
                    symbol: call.from.name.clone(),
                    snippet,
                    is_test,
                    via: "call_hierarchy".to_string(),
                };

                if let Some(node_idx) = graph.try_add_caller(caller_key, parent_idx, entry) {
                    seen_sites.insert((caller_uri_key.clone(), pos.line, pos.character));
                    if current_depth == 0 {
                        if call.from_ranges.is_empty() {
                            d1_call_ranges.push((caller_uri_key, call.from.selection_range));
                        } else {
                            for r in &call.from_ranges {
                                seen_sites.insert((
                                    caller_uri_key.clone(),
                                    r.start.line,
                                    r.start.character,
                                ));
                                d1_call_ranges.push((caller_uri_key.clone(), *r));
                            }
                        }
                    }
                    if graph.can_expand(next_depth) {
                        queue.push_back((call.from, next_depth, Some(node_idx)));
                    }
                }
            }
        }

        bfs_entries = graph.flatten();
    }

    // 2. Also run `textDocument/references` (with `includeDeclaration: true`, filtering out the
    //    queried declaration site below) so merged value+type declarations (e.g. TypeScript
    //    `export const Foo = Schema.Struct(...); export type Foo = ...`) and `import` bindings are
    //    never dropped by servers that treat imports/merged types as declarations.
    let mut ref_locations: Vec<Location> = Vec::new();
    let mut refs_succeeded = false;
    let mut refs_error: Option<String> = None;
    let max_ref_attempts = if root_item.is_some() { 1 } else { 2 };

    for attempt in 0..max_ref_attempts {
        if cancel.is_cancelled() {
            return Err(RebarError::Cancelled("lsp impact cancelled.".to_string()));
        }
        match client
            .request_rpc(
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri.as_str() },
                    "position": position,
                    "context": { "includeDeclaration": true }
                }),
                DEFAULT_REQUEST_TIMEOUT,
                cancel,
            )
            .await
        {
            Ok(Ok(val)) => {
                refs_succeeded = true;
                refs_error = None;
                ref_locations = if val.is_null() {
                    Vec::new()
                } else {
                    match serde_json::from_value(val) {
                        Ok(locs) => locs,
                        Err(err) => {
                            refs_succeeded = false;
                            refs_error = Some(format!("Failed parsing references response: {err}"));
                            break;
                        }
                    }
                };
                if attempt + 1 >= max_ref_attempts || !ref_locations.is_empty() {
                    break;
                }
                client
                    .wait_for_progress_idle(Duration::from_secs(2), cancel)
                    .await;
                tokio::select! {
                    _ = cancel.cancelled() => {
                        return Err(RebarError::Cancelled("lsp impact cancelled.".to_string()));
                    }
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
            }
            Ok(Err(rpc_err)) if rpc_err.is_method_not_found() => {
                break;
            }
            Ok(Err(rpc_err)) => {
                refs_error = Some(format!(
                    "{} (textDocument/references): {rpc_err}",
                    client.server_id
                ));
                break;
            }
            Err(RebarError::Cancelled(msg)) => return Err(RebarError::Cancelled(msg)),
            Err(err) => {
                refs_error = Some(err.to_string());
                break;
            }
        }
    }

    if !call_hierarchy_succeeded && !refs_succeeded {
        let reason = call_hierarchy_error.or(refs_error).unwrap_or_else(|| {
            format!(
                "{} did not support callHierarchy or references.",
                client.server_id
            )
        });
        return Ok(Err(reason));
    }

    let mut sorted_refs: Vec<(String, Location)> = ref_locations
        .into_iter()
        .map(|loc| (format_url_rel(&loc.uri, cwd), loc))
        .collect();
    sorted_refs.sort_by(|(rel_a, a), (rel_b, b)| {
        rel_a
            .cmp(rel_b)
            .then_with(|| a.range.start.line.cmp(&b.range.start.line))
            .then_with(|| a.range.start.character.cmp(&b.range.start.character))
    });

    let mut entries = bfs_entries;
    for (rel_path, loc) in sorted_refs {
        if entries.len() >= collect_limit {
            break;
        }
        let loc_key = uri_norm_key(&loc.uri);
        // Exclude the declaration itself even if the server ignored `includeDeclaration: false`.
        if loc_key == target_key && position_in_range(position, loc.range) {
            continue;
        }
        if let Some(ref root) = root_item {
            if loc_key == uri_norm_key(&root.uri) && ranges_overlap(loc.range, root.selection_range)
            {
                continue;
            }
        }
        if d1_call_ranges
            .iter()
            .any(|(u, r)| *u == loc_key && position_in_range(loc.range.start, *r))
        {
            continue;
        }
        if !seen_sites.insert((loc_key, loc.range.start.line, loc.range.start.character)) {
            continue;
        }

        let snippet = match url_to_path(&loc.uri) {
            Some(path) => line_cache
                .get_trimmed_line(&path, loc.range.start.line)
                .await
                .unwrap_or_default(),
            None => String::new(),
        };
        let is_test = is_test_path(&rel_path);
        entries.push(ImpactEntry {
            depth: 1,
            rel_path,
            line: loc.range.start.line.saturating_add(1),
            column: loc.range.start.character.saturating_add(1),
            symbol: "(reference)".to_string(),
            snippet,
            is_test,
            via: "references".to_string(),
        });
    }

    let root_name = root_item
        .as_ref()
        .map(|item| item.name.clone())
        .filter(|n| !n.is_empty());
    Ok(Ok((entries, root_name)))
}

async fn run_impact(
    manager: &LspManager,
    target_file: &Path,
    cwd: &Path,
    args: &LspArgs,
    preview_bytes: usize,
    cancel: &CancellationToken,
) -> RebarResult<LspDetailedResult> {
    // Resolve target text & position BEFORE acquiring an LSP client so Tier 2 tree-sitter
    // fallback works cleanly even when no language server is installed for this file.
    let target_text = tokio::fs::read_to_string(target_file).await?;
    let position = resolve_position_in_text(
        &target_text,
        args.line,
        args.column,
        args.symbol.as_deref(),
        args.occurrence,
    )?;

    let max_depth = args
        .depth
        .unwrap_or(IMPACT_DEFAULT_DEPTH)
        .clamp(IMPACT_MIN_DEPTH, IMPACT_MAX_DEPTH);
    let preview_limit = args
        .limit
        .unwrap_or(IMPACT_DEFAULT_LIMIT)
        .clamp(1, IMPACT_MAX_LIMIT);
    // Coverage, saved pages, tests and co-change exclusions must be based on
    // the collected graph, never on the number of rows requested for display.
    let collect_limit = IMPACT_MAX_LIMIT;

    let target_rel_path = format_rel_path(target_file, cwd);
    let target_line_1based = position.line.saturating_add(1);

    let fallback_symbol_name = args
        .symbol
        .as_deref()
        .and_then(|spec| {
            parse_symbol_and_occurrence(spec, args.occurrence)
                .ok()
                .map(|(sym, _)| sym)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| extract_symbol_at_position(&target_text, position));

    // Tier 1: Verified LSP callHierarchy + references (with monorepo TS priming + coverage guard).
    let mut tier1_result: Option<(Vec<ImpactEntry>, Option<String>)> = None;
    let mut tier1_coverage_notice: Option<String> = None;
    let mut lsp_fallback_reason: Option<String> = None;

    match manager
        .get_or_start_for_file(target_file, cwd, cancel)
        .await
    {
        Ok((client, language_id)) => {
            let workspace_scan = if let Some(ref sym) = fallback_symbol_name {
                if is_bare_identifier(sym) {
                    let scan =
                        scan_workspace_symbol_mentions(cwd, client.language_family, sym, cancel)
                            .await?;
                    client.prime_ts_projects_for_scan(&scan, cancel).await;
                    Some(scan)
                } else {
                    None
                }
            } else {
                None
            };

            match run_lsp_impact_tier1(
                &client,
                target_file,
                language_id,
                &target_text,
                position,
                cwd,
                max_depth,
                collect_limit,
                cancel,
            )
            .await?
            {
                Ok(mut verified) => {
                    if verified.0.len() >= collect_limit {
                        tier1_coverage_notice = Some(format!(
                            "Coverage partial: reached the {collect_limit}-location traversal cap. More references may exist."
                        ));
                    } else if let Some(ref scan) = workspace_scan {
                        let impact_covered = |entries: &[ImpactEntry]| -> HashSet<PathBuf> {
                            let mut set = HashSet::with_capacity(entries.len() + 1);
                            set.insert(canonicalize_or_normalize(target_file));
                            for e in entries {
                                set.insert(canonicalize_or_normalize(&cwd.join(&e.rel_path)));
                            }
                            set
                        };
                        let mut guard = evaluate_coverage_guard(scan, &impact_covered(&verified.0));
                        if !guard.unlisted_code.is_empty() {
                            let opened = client
                                .open_unlisted_files_for_retry(&guard.unlisted_code, cancel)
                                .await;
                            if opened == 0 {
                                client
                                    .wait_for_progress_idle(Duration::from_secs(2), cancel)
                                    .await;
                                tokio::select! {
                                    _ = cancel.cancelled() => {
                                        return Err(RebarError::Cancelled("lsp impact cancelled.".to_string()));
                                    }
                                    _ = tokio::time::sleep(Duration::from_millis(150)) => {}
                                }
                            }
                            if let Ok(retried) = run_lsp_impact_tier1(
                                &client,
                                target_file,
                                language_id,
                                &target_text,
                                position,
                                cwd,
                                max_depth,
                                collect_limit,
                                cancel,
                            )
                            .await?
                            {
                                verified = retried;
                                guard = evaluate_coverage_guard(scan, &impact_covered(&verified.0));
                            }
                        }
                        tier1_coverage_notice = if verified.0.len() >= collect_limit {
                            Some(format!("Coverage partial: reached the {collect_limit}-location traversal cap. More references may exist."))
                        } else {
                            format_coverage_guard_notice(&guard, "impact", &client.server_id, false)
                        };
                    }
                    tier1_result = Some(verified);
                }
                Err(reason) => lsp_fallback_reason = Some(reason),
            }
        }
        Err(RebarError::Cancelled(msg)) => return Err(RebarError::Cancelled(msg)),
        Err(RebarError::Unavailable(reason)) => lsp_fallback_reason = Some(reason),
        Err(err) => lsp_fallback_reason = Some(err.to_string()),
    }

    let (entries, source, symbol_label) = if let Some((verified_entries, root_name)) = tier1_result
    {
        let label = root_name.or(fallback_symbol_name).unwrap_or_else(|| {
            format!(
                "{}:{}",
                target_line_1based,
                position.character.saturating_add(1)
            )
        });
        (verified_entries, ImpactSource::LspVerified, label)
    } else {
        // Tier 2: Tree-sitter syntactic heuristic fallback.
        let lsp_reason = lsp_fallback_reason
            .unwrap_or_else(|| "Language server unavailable for impact analysis.".to_string());
        let symbol_name = fallback_symbol_name.ok_or_else(|| {
            RebarError::Unavailable(format!(
                "{lsp_reason} Tree-sitter fallback requires an identifier symbol at the target position."
            ))
        })?;

        let ts_report = match crate::impact_fallback::run_treesitter_impact(
            cwd,
            target_file,
            target_line_1based,
            &symbol_name,
            collect_limit,
            cancel,
        )
        .await
        {
            Ok(report) => report,
            Err(RebarError::Cancelled(msg)) => return Err(RebarError::Cancelled(msg)),
            Err(ts_err) => {
                return Err(RebarError::Unavailable(format!(
                    "{lsp_reason} Tree-sitter fallback unavailable: {ts_err}"
                )));
            }
        };

        let ts_entries: Vec<ImpactEntry> = ts_report
            .matches
            .into_iter()
            .map(|m| {
                let caller = m.caller_name.unwrap_or_else(|| {
                    if m.is_call {
                        "(call)".to_string()
                    } else {
                        "(reference)".to_string()
                    }
                });
                let via = if m.is_call {
                    "tree_sitter_call".to_string()
                } else {
                    "tree_sitter_ref".to_string()
                };
                ImpactEntry {
                    depth: 1,
                    rel_path: m.rel_path,
                    line: m.line,
                    column: m.column,
                    symbol: caller,
                    snippet: m.snippet,
                    is_test: m.is_test,
                    via,
                }
            })
            .collect();

        let source = ImpactSource::TreeSitterHeuristic {
            lsp_reason,
            files_scanned: ts_report.files_scanned,
            files_skipped_oversized: ts_report.files_skipped_oversized,
            files_skipped_unparsed: ts_report.files_skipped_unparsed,
            hit_file_cap: ts_report.hit_file_cap,
            hit_match_cap: ts_report.hit_match_cap,
        };
        (ts_entries, source, symbol_name)
    };

    // Tier 3: Hardened git co-change partners (enabled by default unless `cochange: false`).
    let cochange_report = if args.cochange.unwrap_or(true) {
        let mut exclude_paths: HashSet<String> = HashSet::with_capacity(entries.len() + 1);
        exclude_paths.insert(target_rel_path.clone());
        for entry in &entries {
            exclude_paths.insert(entry.rel_path.clone());
        }
        Some(
            crate::cochange::compute_cochange_partners(
                cwd,
                &target_rel_path,
                &exclude_paths,
                crate::cochange::DEFAULT_COCHANGE_LIMIT,
                cancel,
            )
            .await,
        )
    } else {
        None
    };

    let mut formatted = format_impact_output(
        &symbol_label,
        &target_rel_path,
        target_line_1based,
        max_depth,
        &source,
        &entries,
        cochange_report.as_ref(),
        preview_limit,
        preview_bytes,
    );
    if let Some(ref notice) = tier1_coverage_notice {
        let _ = write!(formatted.preview_text, "\n\n{notice}");
        let _ = write!(formatted.full_text, "\n\n{notice}");
    }

    let stored = if formatted.total > 0 {
        Some((
            formatted.summary,
            formatted.total,
            formatted.shown,
            formatted.truncated,
            formatted.full_text,
            formatted.items_json,
        ))
    } else {
        None
    };

    Ok(LspDetailedResult {
        tool_result: ToolResult::with_structured(
            vec![crate::types::ContentItem::text(formatted.preview_text)],
            json!({
                "partial":tier1_coverage_notice.is_some() || !matches!(source,ImpactSource::LspVerified),
                "coverage_notice":tier1_coverage_notice,"source":source.source_id(),
                "locations":entries.len(),"traversal_limit":collect_limit,"preview_limit":preview_limit
            }),
        ),
        stored,
        next_offset: formatted.next_offset,
    })
}

async fn run_status(manager: &LspManager, cwd: &Path) -> RebarResult<ToolResult> {
    let active = manager.active_clients_snapshot().await;
    let mut lines = Vec::new();

    if active.is_empty() {
        lines.push("Active language servers: none".to_string());
    } else {
        lines.push(format!("Active language servers ({}):", active.len()));
        for client in &active {
            let state = if client.is_alive() { "ready" } else { "exited" };
            let open_count = client.open_docs.lock().await.len();
            let caps = client.capability_summary().await;
            lines.push(format!(
                "  {} ({}) [{}] root={} open_docs={} command={}",
                client.server_id,
                client.language_family.display_name(),
                state,
                client.root_dir.display(),
                open_count,
                client.command_display
            ));
            if !caps.is_empty() {
                lines.push(format!("    capabilities: {}", caps.join(", ")));
            }
        }
    }

    let mut detected = Vec::new();
    for &family in LanguageFamily::ALL {
        if has_any_marker(cwd, family.root_markers()) {
            let cands = match discover_candidates(family, cwd, cwd).await {
                Ok(c) => c,
                Err(err) => {
                    detected.push(format!("{} -> error ({err})", family.display_name()));
                    continue;
                }
            };
            if cands.is_empty() {
                detected.push(format!(
                    "{} -> missing ({})",
                    family.display_name(),
                    family.install_hint()
                ));
                continue;
            }
            let mut healthy_id: Option<String> = None;
            let mut broken_notes = Vec::new();
            for cand in &cands {
                let probe_args: Vec<String> = if cand.server_id == "clangd" {
                    Vec::new()
                } else {
                    cand.args.clone()
                };
                match probe_lsp_binary(
                    &cand.server_id,
                    &cand.command,
                    &probe_args,
                    &cand.init_options,
                )
                .await
                {
                    ProbeOutcome::Healthy { .. } => {
                        healthy_id = Some(cand.server_id.clone());
                        break;
                    }
                    ProbeOutcome::Broken { reason } => {
                        broken_notes.push(format!("{}: {reason}", cand.server_id));
                    }
                }
            }
            if let Some(id) = healthy_id {
                detected.push(format!("{} -> {id}", family.display_name()));
            } else {
                detected.push(format!(
                    "{} -> broken ({}; {})",
                    family.display_name(),
                    broken_notes.join("; "),
                    family.install_hint()
                ));
            }
        }
    }
    if !detected.is_empty() {
        lines.push(format!(
            "Detected project servers for {}: {}",
            cwd.display(),
            detected.join(", ")
        ));
    }

    Ok(ToolResult::text(lines.join("\n")))
}

async fn run_workspace_symbols(
    manager: &LspManager,
    cwd: &Path,
    args: &LspArgs,
    preview_bytes: usize,
    cancel: &CancellationToken,
) -> RebarResult<LspDetailedResult> {
    let query = args
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .ok_or_else(|| {
            RebarError::InvalidInput(
                "query parameter must be non-empty for workspace symbol search (file: \"*\")."
                    .to_string(),
            )
        })?;

    let norm_cwd = canonicalize_or_normalize(cwd);
    let mut clients: Vec<Arc<LspClient>> = manager
        .active_clients_snapshot()
        .await
        .into_iter()
        .filter(|c| {
            c.is_alive() && (c.root_dir.starts_with(&norm_cwd) || norm_cwd.starts_with(&c.root_dir))
        })
        .collect();

    // If no clients are running yet for this workspace, start servers matching project markers in `cwd`.
    if clients.is_empty() {
        for &family in LanguageFamily::ALL {
            if cancel.is_cancelled() {
                return Err(RebarError::Cancelled(
                    "workspace symbols cancelled.".to_string(),
                ));
            }
            if has_any_marker(&norm_cwd, family.root_markers()) {
                match manager
                    .get_or_start_for_family(family, &norm_cwd, &norm_cwd, cancel)
                    .await
                {
                    Ok(client) => clients.push(client),
                    Err(RebarError::Cancelled(msg)) => return Err(RebarError::Cancelled(msg)),
                    Err(_) => {}
                }
            }
        }
    }

    if clients.is_empty() {
        return Err(RebarError::Unavailable(format!(
            "No language server active or detected for workspace '{}'.",
            cwd.display()
        )));
    }

    let mut all_symbols = Vec::new();
    let mut errors = Vec::new();
    let mut queried_any = false;
    let needle_lower = query.to_ascii_lowercase();

    for client in clients {
        if cancel.is_cancelled() {
            return Err(RebarError::Cancelled(
                "workspace symbols cancelled.".to_string(),
            ));
        }
        client.reconcile_open_docs(None).await;
        client
            .wait_for_progress_idle(PROGRESS_WAIT_TIMEOUT, cancel)
            .await;

        match client
            .request_rpc(
                "workspace/symbol",
                json!({ "query": query }),
                DEFAULT_REQUEST_TIMEOUT,
                cancel,
            )
            .await?
        {
            Ok(val) => {
                queried_any = true;
                for sym in parse_workspace_symbols(val) {
                    let rel = format_url_rel(&sym.uri, cwd);
                    let matches_query = sym.name.to_ascii_lowercase().contains(&needle_lower)
                        || sym
                            .container_name
                            .as_deref()
                            .is_some_and(|c| c.to_ascii_lowercase().contains(&needle_lower))
                        || rel.to_ascii_lowercase().contains(&needle_lower);
                    if matches_query {
                        all_symbols.push(sym);
                    }
                }
            }
            Err(rpc_err) if rpc_err.is_method_not_found() => {}
            Err(rpc_err) => {
                errors.push(format!("{}: {rpc_err}", client.server_id));
            }
        }
    }

    if !queried_any && !errors.is_empty() {
        return Err(RebarError::External(format!(
            "Workspace symbol search failed: {}",
            errors.join("; ")
        )));
    }

    // Deduplicate.
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for sym in all_symbols {
        let key = format!(
            "{}:{}:{}:{:?}:{:?}",
            sym.name,
            sym.container_name.as_deref().unwrap_or(""),
            uri_norm_key(&sym.uri),
            sym.line_0based,
            sym.col_0based
        );
        if seen.insert(key) {
            unique.push(sym);
        }
    }

    if unique.is_empty() {
        return Ok(LspDetailedResult::plain(ToolResult::text(format!(
            "No symbols matching \"{query}\"."
        ))));
    }

    let preview_limit = args.limit.unwrap_or(DEFAULT_PREVIEW_ITEMS);
    let total = unique.len();

    let mut rows = Vec::with_capacity(total);
    let mut items = Vec::with_capacity(total);
    for sym in &unique {
        let kind = symbol_kind_name(sym.kind);
        let rel = format_url_rel(&sym.uri, cwd);
        let line_1based = sym.line_0based.map(|l| l.saturating_add(1));
        let col_1based = sym.col_0based.map(|c| c.saturating_add(1));
        let container = sym
            .container_name
            .as_deref()
            .filter(|c| !c.is_empty())
            .map(|c| format!(" ({c})"))
            .unwrap_or_default();
        let loc = match (line_1based, col_1based) {
            (Some(l), Some(c)) => format!("{rel}:{l}:{c}"),
            (Some(l), None) => format!("{rel}:{l}"),
            _ => rel.clone(),
        };
        rows.push(format!("[{kind}] {}{container} @ {loc}", sym.name));
        items.push(structured_symbol_to_json(&StructuredSymbol {
            name: sym.name.clone(),
            kind,
            path: rel,
            line: line_1based,
            column: col_1based,
            container: sym.container_name.clone().filter(|c| !c.is_empty()),
        }));
    }

    let header = format!("Found {total} symbol(s) matching \"{query}\":");
    let mut full_text = header.clone();
    for row in &rows {
        let _ = write!(full_text, "\n  {row}");
    }
    let budgeted = render_budgeted_list(
        Some(&header),
        &rows,
        preview_limit,
        preview_bytes,
        "symbol(s)",
    );
    let preview_text = if budgeted.truncated {
        budgeted.preview_text
    } else {
        full_text.clone()
    };

    let summary = format!("lsp workspace symbols \"{query}\" ({total} symbol(s))");
    Ok(LspDetailedResult {
        tool_result: ToolResult::text(preview_text),
        stored: Some((
            summary,
            total,
            budgeted.shown,
            budgeted.truncated,
            full_text,
            Value::Array(items),
        )),
        next_offset: None,
    })
}

async fn run_workspace_cached_diagnostics(
    manager: &LspManager,
    cwd: &Path,
    limit: Option<usize>,
    preview_bytes: usize,
) -> RebarResult<LspDetailedResult> {
    let norm_cwd = canonicalize_or_normalize(cwd);
    let matching_clients: Vec<Arc<LspClient>> = manager
        .active_clients_snapshot()
        .await
        .into_iter()
        .filter(|client| {
            client.root_dir.starts_with(&norm_cwd) || norm_cwd.starts_with(&client.root_dir)
        })
        .collect();

    let mut live_servers = Vec::new();
    let mut dead_server_notes = Vec::new();
    let mut per_file: BTreeMap<String, Vec<Diagnostic>> = BTreeMap::new();

    for client in matching_clients {
        if !client.is_alive() {
            let tail = compact_probe_output(&client.stderr_tail.lock().await);
            let reason = if tail.is_empty() {
                format!(
                    "{} ({}) exited and could not be checked",
                    client.server_id,
                    client.root_dir.display()
                )
            } else {
                format!(
                    "{} ({}) exited and could not be checked: {tail}",
                    client.server_id,
                    client.root_dir.display()
                )
            };
            dead_server_notes.push(reason);
            continue;
        }
        live_servers.push(client.server_id.clone());
        let store = client.diagnostics.lock().await;
        let mut keys: HashSet<&String> = store.published.keys().collect();
        keys.extend(store.pulled.keys());
        for path_key in keys {
            let pulled = store.pulled.get(path_key).cloned().unwrap_or_default();
            let published = store
                .published
                .get(path_key)
                .map(|r| r.diagnostics.clone())
                .unwrap_or_default();
            let merged = merge_diagnostics(pulled, published);
            if !merged.is_empty() {
                let rel = format_rel_path(Path::new(path_key), cwd);
                let entry = per_file.entry(rel).or_default();
                *entry = merge_diagnostics(std::mem::take(entry), merged);
            }
        }
    }

    if live_servers.is_empty() {
        let mut notes = Vec::new();
        for note in dead_server_notes {
            notes.push(format!("  - {note}"));
        }
        for &family in LanguageFamily::ALL {
            if !has_any_marker(&norm_cwd, family.root_markers()) {
                continue;
            }
            let cands = match discover_candidates(family, &norm_cwd, &norm_cwd).await {
                Ok(c) => c,
                Err(err) => {
                    notes.push(format!("  - {}: {err}", family.display_name()));
                    continue;
                }
            };
            if cands.is_empty() {
                notes.push(format!(
                    "  - {}: no language server installed ({})",
                    family.display_name(),
                    family.install_hint()
                ));
                continue;
            }
            let mut healthy: Option<String> = None;
            let mut broken = Vec::new();
            for cand in &cands {
                let probe_args: Vec<String> = if cand.server_id == "clangd" {
                    Vec::new()
                } else {
                    cand.args.clone()
                };
                match probe_lsp_binary(
                    &cand.server_id,
                    &cand.command,
                    &probe_args,
                    &cand.init_options,
                )
                .await
                {
                    ProbeOutcome::Healthy { .. } => {
                        healthy = Some(cand.server_id.clone());
                        break;
                    }
                    ProbeOutcome::Broken { reason } => {
                        broken.push(format!(
                            "{} ({}): {reason}",
                            cand.server_id,
                            cand.command.display()
                        ));
                    }
                }
            }
            if let Some(id) = healthy {
                notes.push(format!(
                    "  - {}: server `{id}` is available but not started yet (pass a specific file path to check it)",
                    family.display_name()
                ));
            } else {
                notes.push(format!(
                    "  - {}: language server broken ({}). {}",
                    family.display_name(),
                    broken.join("; "),
                    family.install_hint()
                ));
            }
        }
        let mut msg = "Workspace diagnostics could not be checked: no active language servers are running for this workspace yet. Pass a specific file path to `lsp` (`action: \"diagnostics\"`) to start and check it.".to_string();
        if !notes.is_empty() {
            msg.push('\n');
            msg.push_str(&notes.join("\n"));
        }
        return Ok(LspDetailedResult::plain(ToolResult::text(msg)));
    }

    let mut lines = Vec::new();
    let mut items = Vec::new();
    for (rel, mut diags) in per_file {
        sort_diagnostics(&mut diags);
        for d in &diags {
            lines.push(format_diagnostic_line(d, &rel));
            items.push(diagnostic_to_json(d, &rel));
        }
    }

    if lines.is_empty() {
        let mut msg = format!(
            "No diagnostics reported across {} active language server(s) ({}; covers open/previously checked files — pass a specific file path to check an unopened file).",
            live_servers.len(),
            live_servers.join(", ")
        );
        if !dead_server_notes.is_empty() {
            msg.push_str("\nUnchecked language server(s):");
            for note in &dead_server_notes {
                let _ = write!(msg, "\n  - {note}");
            }
        }
        return Ok(LspDetailedResult::plain(ToolResult::text(msg)));
    }

    let total = lines.len();
    let preview_limit = limit.unwrap_or(DEFAULT_PREVIEW_ITEMS);
    let header = format!("Workspace diagnostics (via {}):", live_servers.join(", "));
    let mut full_text = format!("{header}\n{}", lines.join("\n"));
    let budgeted = render_budgeted_list(
        Some(&header),
        &lines,
        preview_limit,
        preview_bytes,
        "diagnostic(s)",
    );
    let mut preview_text = if budgeted.truncated {
        budgeted.preview_text
    } else {
        full_text.clone()
    };
    if !dead_server_notes.is_empty() {
        let mut suffix = "\nUnchecked language server(s):".to_string();
        for note in &dead_server_notes {
            let _ = write!(suffix, "\n  - {note}");
        }
        full_text.push_str(&suffix);
        preview_text.push_str(&suffix);
    }

    let summary = format!("lsp workspace diagnostics ({total} issue(s))");
    Ok(LspDetailedResult {
        tool_result: ToolResult::text(preview_text),
        stored: Some((
            summary,
            total,
            budgeted.shown,
            budgeted.truncated,
            full_text,
            Value::Array(items),
        )),
        next_offset: None,
    })
}

/// Collect concise post-edit LSP diagnostics for a set of touched files without ever
/// failing an already-committed edit, while always reporting which files could not be
/// checked and why instead of failing silently.
pub async fn collect_post_edit_diagnostics(
    manager: &LspManager,
    cwd: &Path,
    touched_files: &[PathBuf],
    cancel: CancellationToken,
) -> Option<String> {
    collect_diagnostic_set(manager, cwd, touched_files, cancel)
        .await
        .map(|r| r.render())
}

struct DiagnosticSetReport {
    checked: usize,
    items: Vec<(String, Diagnostic)>,
    unchecked: Vec<(String, String)>,
    servers: Vec<String>,
}

impl DiagnosticSetReport {
    fn render(&self) -> String {
        format_post_edit_diagnostics(self.checked, &self.items, &self.unchecked, &self.servers)
    }

    fn unavailable(unchecked: Vec<(String, String)>) -> Self {
        Self {
            checked: 0,
            items: Vec::new(),
            unchecked,
            servers: Vec::new(),
        }
    }
}

async fn collect_diagnostic_set(
    manager: &LspManager,
    cwd: &Path,
    touched_files: &[PathBuf],
    cancel: CancellationToken,
) -> Option<DiagnosticSetReport> {
    if touched_files.is_empty() {
        return None;
    }

    let mut seen_paths = HashSet::new();
    let mut candidates: Vec<(PathBuf, String, LanguageFamily, &'static str)> = Vec::new();
    let mut unchecked: Vec<(String, String)> = Vec::new();

    for raw in touched_files {
        let abs = if raw.is_absolute() {
            raw.clone()
        } else {
            cwd.join(raw)
        };
        let norm = canonicalize_or_normalize(&abs);
        if !seen_paths.insert(norm.clone()) {
            continue;
        }
        let is_file = tokio::fs::metadata(&norm)
            .await
            .is_ok_and(|meta| meta.is_file());
        let rel_path = format_rel_path(&norm, cwd);
        if !is_file {
            unchecked.push((rel_path, "file not found or not a regular file".into()));
            continue;
        }
        if let Some((family, language_id)) = detect_language(&norm) {
            candidates.push((norm, rel_path, family, language_id));
        } else {
            unchecked.push((
                rel_path,
                "no built-in language server mapping for this file type".to_string(),
            ));
        }
    }

    if candidates.is_empty() {
        if unchecked.is_empty() {
            return None;
        }
        return Some(DiagnosticSetReport::unavailable(unchecked));
    }

    if cancel.is_cancelled() {
        for (_, rel_path, _, _) in candidates {
            unchecked.push((rel_path, "diagnostics cancelled".to_string()));
        }
        return Some(DiagnosticSetReport::unavailable(unchecked));
    }

    struct SyncedDiagTarget {
        client: Arc<LspClient>,
        path: PathBuf,
        rel_path: String,
        family: LanguageFamily,
        language_id: &'static str,
        root_dir: PathBuf,
        uri: Url,
        version: i32,
        before_rev: u64,
        before_progress: ProgressSnapshot,
        changed_or_opened: bool,
    }

    let mut failed_roots: HashMap<(LanguageFamily, PathBuf), String> = HashMap::new();
    let mut synced_targets: Vec<SyncedDiagTarget> = Vec::new();
    let mut active_clients: Vec<Arc<LspClient>> = Vec::new();
    let mut seen_client_keys: HashSet<(String, PathBuf)> = HashSet::new();

    for (path, rel_path, family, language_id) in candidates {
        if cancel.is_cancelled() {
            unchecked.push((rel_path, "diagnostics cancelled".to_string()));
            continue;
        }
        let root_dir = canonicalize_or_normalize(&find_project_root_for_family(family, &path, cwd));
        let root_key = (family, root_dir.clone());
        if let Some(reason) = failed_roots.get(&root_key) {
            unchecked.push((rel_path, reason.clone()));
            continue;
        }
        let client = match manager
            .get_or_start_for_family(family, &root_dir, cwd, &cancel)
            .await
        {
            Ok(client) => client,
            Err(err) => {
                let reason = err.to_string();
                failed_roots.insert(root_key, reason.clone());
                unchecked.push((rel_path, reason));
                continue;
            }
        };

        let pull_supported = client.supports_pull_diagnostics().await;
        let before_rev = client.diagnostics_revision().await;
        let before_progress = client.progress_snapshot().await;
        match client
            .sync_file_from_disk(&path, language_id, !pull_supported)
            .await
        {
            Ok((uri, version, changed_or_opened)) => {
                let client_key = (
                    client.language_family.id().to_string(),
                    client.root_dir.clone(),
                );
                if seen_client_keys.insert(client_key) {
                    active_clients.push(Arc::clone(&client));
                }
                synced_targets.push(SyncedDiagTarget {
                    client,
                    path,
                    rel_path,
                    family,
                    language_id,
                    root_dir,
                    uri,
                    version,
                    before_rev,
                    before_progress,
                    changed_or_opened,
                });
            }
            Err(err) => {
                unchecked.push((rel_path, format!("failed to sync file to LSP: {err}")));
            }
        }
    }

    if synced_targets.is_empty() {
        if unchecked.is_empty() {
            return None;
        }
        return Some(DiagnosticSetReport::unavailable(unchecked));
    }

    let mut reconciled_clients: HashSet<(String, PathBuf)> = HashSet::new();
    for client in &active_clients {
        if cancel.is_cancelled() {
            break;
        }
        if client.reconcile_open_docs(None).await {
            reconciled_clients.insert((
                client.language_family.id().to_string(),
                client.root_dir.clone(),
            ));
        }
    }

    let mut checked_files = 0usize;
    let mut checked_servers: BTreeSet<String> = BTreeSet::new();
    let mut collected: Vec<(String, Diagnostic)> = Vec::new();

    // All documents have been synchronized. Cargo checks a whole root, so
    // wait once per server, even when cold indexing exceeds the time budget.
    // The cache lives for this request only. Per-file pulls still run below.
    let mut rust_waits = HashMap::new();
    for target in &synced_targets {
        if target.family == LanguageFamily::Rust && target.changed_or_opened {
            reconciled_clients.insert((
                target.family.id().to_string(),
                target.client.root_dir.clone(),
            ));
        }
    }
    for target in synced_targets {
        if cancel.is_cancelled() {
            unchecked.push((target.rel_path, "diagnostics cancelled".to_string()));
            continue;
        }
        let client_key = (
            target.client.language_family.id().to_string(),
            target.client.root_dir.clone(),
        );
        let expect_flycheck = target.changed_or_opened || reconciled_clients.contains(&client_key);

        let fetch_res = match target
            .client
            .fetch_diagnostics(
                &target.uri,
                target.version,
                target.before_rev,
                target.before_progress,
                expect_flycheck,
                Some(rust_waits.entry(client_key).or_default()),
                cwd,
                &cancel,
            )
            .await
        {
            Ok(rep) => Ok((target.client.server_id.clone(), rep)),
            Err(err) if !target.client.is_alive() && !cancel.is_cancelled() => {
                // Server crashed mid-check (e.g. tsrs segfault): demote it and retry once on fallback server.
                manager.record_crashed_client(&target.client).await;
                match manager
                    .get_or_start_for_family(target.family, &target.root_dir, cwd, &cancel)
                    .await
                {
                    Ok(fb) if fb.command_path != target.client.command_path => {
                        let pull = fb.supports_pull_diagnostics().await;
                        let rev = fb.diagnostics_revision().await;
                        let prog = fb.progress_snapshot().await;
                        match fb
                            .sync_file_from_disk(&target.path, target.language_id, !pull)
                            .await
                        {
                            Ok((uri, ver, changed)) => fb
                                .fetch_diagnostics(
                                    &uri, ver, rev, prog, changed, None, cwd, &cancel,
                                )
                                .await
                                .map(|rep| (fb.server_id.clone(), rep)),
                            Err(sync_err) => Err(sync_err),
                        }
                    }
                    Ok(_) => Err(err),
                    Err(_) => Err(err),
                }
            }
            Err(err) => Err(err),
        };

        match fetch_res {
            Ok((server_id, rep)) => {
                let has_incomplete = rep.incomplete_reason.is_some();
                let has_blockers = !rep.workspace_blocking_errors.is_empty();
                for d in &rep.diagnostics {
                    collected.push((target.rel_path.clone(), d.clone()));
                }
                if let Some(reason) = rep.incomplete_reason {
                    unchecked.push((
                        target.rel_path.clone(),
                        format!("partial check, results may be incomplete ({reason})"),
                    ));
                } else if has_blockers {
                    let blockers = rep
                        .workspace_blocking_errors
                        .iter()
                        .map(|(p, n)| {
                            let noun = if *n == 1 { "error" } else { "errors" };
                            format!("{p}: {n} {noun}")
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    unchecked.push((
                        target.rel_path.clone(),
                        format!("not checked by rustc (blocked by compile errors in {blockers})"),
                    ));
                }
                if !has_incomplete && !has_blockers {
                    checked_files += 1;
                    checked_servers.insert(server_id);
                } else if !rep.diagnostics.is_empty() {
                    checked_servers.insert(server_id);
                }
            }
            Err(err) => {
                unchecked.push((target.rel_path, err.to_string()));
            }
        }
    }

    if checked_files == 0 && unchecked.is_empty() {
        return None;
    }

    Some(DiagnosticSetReport {
        checked: checked_files,
        items: collected,
        unchecked,
        servers: checked_servers.into_iter().collect(),
    })
}

/// Re-synchronize currently active language servers after an `undo` restores or deletes files.
///
/// Only updates already-running clients (never cold-starts new servers), sending
/// `didChange`/`didOpen` for `restored` files under each client's root and `didClose`
/// for `deleted` files.
pub async fn sync_reverted_paths(
    manager: &LspManager,
    cwd: &Path,
    restored: &[PathBuf],
    deleted: &[PathBuf],
) {
    if restored.is_empty() && deleted.is_empty() {
        return;
    }

    let active: Vec<Arc<LspClient>> = manager
        .active_clients_snapshot()
        .await
        .into_iter()
        .filter(|client| client.is_alive())
        .collect();
    if active.is_empty() {
        return;
    }

    let normalize_unique = |paths: &[PathBuf]| -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(paths.len());
        for raw in paths {
            let abs = if raw.is_absolute() {
                raw.clone()
            } else {
                cwd.join(raw)
            };
            let norm = canonicalize_with_ancestor(&abs);
            if seen.insert(norm.clone()) {
                out.push(norm);
            }
        }
        out
    };

    let norm_restored = normalize_unique(restored);
    let norm_deleted = normalize_unique(deleted);

    for client in active {
        let client_root = canonicalize_or_normalize(&client.root_dir);

        for del_path in &norm_deleted {
            if del_path.starts_with(&client_root) {
                client.close_open_docs_under(del_path).await;
            }
        }

        for res_path in &norm_restored {
            if !res_path.starts_with(&client_root) {
                continue;
            }
            let Some((family, language_id)) = detect_language(res_path) else {
                continue;
            };
            if family != client.language_family {
                continue;
            }
            if tokio::fs::metadata(res_path)
                .await
                .is_ok_and(|meta| meta.is_file())
            {
                let _ = client
                    .sync_file_from_disk(res_path, language_id, false)
                    .await;
            }
        }
    }
}

/// Execute semantic symbol rename via LSP (preview by default; writes only when `args.apply` is true).
///
/// Preview output renders `textDocument/rename` edits as:
/// `<path>:<line>:<col>  "<before>" → "<after>"`.
pub async fn run_lsp_rename(
    manager: &LspManager,
    cwd: &Path,
    args: LspRenameArgs,
    cancel: CancellationToken,
) -> RebarResult<ToolResult> {
    run_lsp_rename_detailed(manager, cwd, args, cancel)
        .await
        .map(|outcome| outcome.tool_result)
}

/// Execute semantic symbol rename via LSP, additionally capturing disk mutations for undo
/// journaling and optionally appending post-edit LSP diagnostics.
pub async fn run_lsp_rename_detailed(
    manager: &LspManager,
    cwd: &Path,
    args: LspRenameArgs,
    cancel: CancellationToken,
) -> RebarResult<LspRenameOutcome> {
    run_lsp_rename_reviewed(manager, cwd, args, cancel, None).await
}

pub(crate) async fn run_lsp_rename_reviewed(
    manager: &LspManager,
    cwd: &Path,
    args: LspRenameArgs,
    cancel: CancellationToken,
    mut review: Option<crate::review::Review>,
) -> RebarResult<LspRenameOutcome> {
    if args.line < 1 {
        return Err(RebarError::InvalidInput(
            "line must be >= 1 (1-based).".to_string(),
        ));
    }
    if args.file.is_empty() || args.symbol.is_empty() || args.new_name.is_empty() {
        return Err(RebarError::InvalidInput(
            "file, symbol, and new_name must be non-empty.".to_string(),
        ));
    }
    if cancel.is_cancelled() {
        return Err(RebarError::Cancelled("lsp_rename cancelled.".to_string()));
    }

    let target_file = resolve_target_file(cwd, &args.file).await?;
    let (client, language_id) = manager
        .get_or_start_for_file(&target_file, cwd, &cancel)
        .await?;
    if args.include_reexports && client.language_family != LanguageFamily::TypeScript {
        return Err(RebarError::InvalidInput(
            "include_reexports requires a TypeScript or JavaScript project.".into(),
        ));
    }

    let target_uri_preview = path_to_url(&target_file)?;
    let target_key = uri_norm_key(&target_uri_preview);

    // Sync all open documents and the target file from disk before computing rename edits.
    client.reconcile_open_docs(Some(&target_key)).await;
    let (uri, _, _) = client
        .sync_file_from_disk(&target_file, language_id, false)
        .await?;

    client.ensure_swift_index(&cancel).await?;
    let target_text = tokio::fs::read_to_string(&target_file).await?;
    let position = resolve_position_in_text(
        &target_text,
        Some(args.line),
        None,
        Some(&args.symbol),
        None,
    )?;

    let query_symbol = resolve_query_symbol_name(&target_text, position, Some(&args.symbol), None);
    let workspace_scan = if let Some(ref sym) = query_symbol {
        let scan =
            scan_workspace_symbol_mentions(cwd, client.language_family, sym, &cancel).await?;
        client.prime_ts_projects_for_scan(&scan, &cancel).await;
        Some(scan)
    } else {
        None
    };

    client
        .wait_for_progress_idle(PROGRESS_WAIT_TIMEOUT, &cancel)
        .await;

    let fetch_rename = || reexports::request(&client, &uri, position, &args.new_name, &cancel);

    let mut workspace_edit = fetch_rename().await?;
    let mut coverage_guard = workspace_scan.as_ref().map(|scan| {
        let covered = workspace_edit
            .as_ref()
            .map_or_else(HashSet::new, workspace_edit_covered_files);
        evaluate_coverage_guard(scan, &covered)
    });

    if let (Some(ref scan), Some(ref guard)) = (&workspace_scan, &coverage_guard) {
        if !guard.unlisted_code.is_empty() {
            let opened = client
                .open_unlisted_files_for_retry(&guard.unlisted_code, &cancel)
                .await;
            if opened == 0 {
                client
                    .wait_for_progress_idle(Duration::from_secs(2), &cancel)
                    .await;
                tokio::select! {
                    _ = cancel.cancelled() => {
                        return Err(RebarError::Cancelled("lsp_rename cancelled.".to_string()));
                    }
                    _ = tokio::time::sleep(Duration::from_millis(150)) => {}
                }
            }
            workspace_edit = fetch_rename().await?;
            let covered = workspace_edit
                .as_ref()
                .map_or_else(HashSet::new, workspace_edit_covered_files);
            coverage_guard = Some(evaluate_coverage_guard(scan, &covered));
        }
    }

    let Some(workspace_edit) = workspace_edit else {
        if args.apply && review.is_some() {
            return Err(crate::review::stale());
        }
        if args.apply && !args.force {
            if let Some(ref guard) = coverage_guard {
                if !guard.unlisted_code.is_empty() {
                    return Err(RebarError::InvalidInput(format_rename_coverage_refusal(
                        guard,
                        &args.new_name,
                        0,
                        &client.server_id,
                    )));
                }
            }
        }
        let mut msg = "Rename returned no edits.".to_string();
        if let Some(ref guard) = coverage_guard {
            if let Some(notice) =
                format_coverage_guard_notice(guard, "lsp_rename", &client.server_id, !args.apply)
            {
                let _ = write!(msg, "\n\n{notice}");
            }
        }
        return Ok(LspRenameOutcome {
            tool_result: ToolResult::text(msg),
            mutations: Vec::new(),
            touched_files: Vec::new(),
        });
    };

    let (workspace_edit, links) = if args.include_reexports {
        let (expanded, links) = tokio::time::timeout(
            DEFAULT_REQUEST_TIMEOUT,
            reexports::expand(&client, cwd, &workspace_edit, &args, &cancel),
        )
        .await
        .map_err(|_| {
            RebarError::External("Timed out following re-exports. No files changed.".into())
        })??;
        if let Some(scan) = &workspace_scan {
            coverage_guard = Some(evaluate_coverage_guard(
                scan,
                &workspace_edit_covered_files(&expanded),
            ));
        }
        (expanded, links)
    } else {
        (workspace_edit, 0)
    };

    let mut input_hashes = BTreeMap::new();
    if let Some(r) = review.as_mut() {
        let ops = extract_workspace_ops(&workspace_edit);
        r.bind(&ops)?;
        // Bind unlisted code too. Force can acknowledge a reviewed warning,
        // never a new one discovered after the preview.
        if let Some(guard) = &coverage_guard {
            for m in &guard.unlisted_code {
                r.bind(&(&m.rel_path, &m.code_lines, m.source_hash))?;
            }
        }
        let mut new_paths = HashSet::new();
        for op in &ops {
            match op {
                PlannedWorkspaceOp::TextEdits { uri, edits } => {
                    let path = canonicalize_with_ancestor(&uri.to_file_path().map_err(|_| {
                        RebarError::InvalidInput("Expected a file URI in rename.".into())
                    })?);
                    if new_paths.contains(&path) {
                        r.bind(&edits)?;
                        continue;
                    }
                    let before = tokio::fs::read_to_string(&path).await?;
                    let after = apply_text_edits_to_string(&before, edits)?;
                    r.text(&path, &format_rel_path(&path, cwd), &before, &after)?;
                    input_hashes.insert(path, sha256_hex(before.as_bytes()));
                }
                PlannedWorkspaceOp::CreateFile { uri, .. }
                | PlannedWorkspaceOp::DeleteFile { uri, .. } => {
                    let path = canonicalize_with_ancestor(&uri.to_file_path().map_err(|_| {
                        RebarError::InvalidInput("Expected a file URI in rename.".into())
                    })?);
                    if matches!(op, PlannedWorkspaceOp::CreateFile { .. }) {
                        new_paths.insert(path.clone());
                    }
                    r.resource(&path, &serde_json::to_string(op)?)?;
                }
                PlannedWorkspaceOp::RenameFile {
                    old_uri, new_uri, ..
                } => {
                    for uri in [old_uri, new_uri] {
                        let path =
                            canonicalize_with_ancestor(&uri.to_file_path().map_err(|_| {
                                RebarError::InvalidInput("Expected a file URI in rename.".into())
                            })?);
                        if uri == new_uri {
                            new_paths.insert(path.clone());
                        }
                        r.resource(&path, &serde_json::to_string(op)?)?;
                    }
                }
            }
        }
    }
    if !args.apply {
        let mut preview = format_rename_preview(&workspace_edit, cwd).await?;
        if links > 0 {
            let _ = write!(preview, "\nIncludes {links} unaliased re-export(s) and their consumers in this transaction.");
        }
        if let Some(ref guard) = coverage_guard {
            if let Some(notice) =
                format_coverage_guard_notice(guard, "lsp_rename preview", &client.server_id, true)
            {
                let _ = write!(preview, "\n\n{notice}");
            }
        }
        let mut tool_result = ToolResult::text(preview);
        if let Some(r) = review {
            r.finish(&mut tool_result)?;
        }
        Ok(LspRenameOutcome {
            tool_result,
            mutations: Vec::new(),
            touched_files: Vec::new(),
        })
    } else {
        if !args.force {
            if let Some(ref guard) = coverage_guard {
                if !guard.unlisted_code.is_empty() {
                    let covered_count = workspace_edit_covered_files(&workspace_edit).len();
                    return Err(RebarError::InvalidInput(format_rename_coverage_refusal(
                        guard,
                        &args.new_name,
                        covered_count,
                        &client.server_id,
                    )));
                }
            }
        }
        let reviewed = review.is_some();
        if let Some(r) = review {
            r.finish(&mut ToolResult::text(""))?;
        }
        if cancel.is_cancelled() {
            return Err(RebarError::Cancelled("lsp_rename cancelled.".into()));
        }
        let (mut applied, mutations, touched_files) = apply_workspace_edit_to_disk(
            &client,
            &workspace_edit,
            cwd,
            reviewed.then_some(&input_hashes),
        )
        .await?;
        if args.diagnostics && !touched_files.is_empty() {
            if let Some(diag_block) =
                collect_post_edit_diagnostics(manager, cwd, &touched_files, cancel.clone()).await
            {
                applied.push_str("\n\n");
                applied.push_str(&diag_block);
            }
        }
        if let Some(ref guard) = coverage_guard {
            if let Some(notice) =
                format_coverage_guard_notice(guard, "lsp_rename apply", &client.server_id, false)
            {
                let _ = write!(applied, "\n\n{notice}");
            }
        }
        Ok(LspRenameOutcome {
            tool_result: ToolResult::text(applied),
            mutations,
            touched_files,
        })
    }
}

// =============================================================================
// Unit Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn lsp_frame_roundtrip_handles_utf8_headers_and_eof() {
        let msg1 = br#"{"jsonrpc":"2.0","id":1,"result":{"text":"caf\u00e9"}}"#;
        let msg2 =
            "{\"jsonrpc\":\"2.0\",\"method\":\"test\",\"params\":{\"s\":\"日本語🚀\"}}".as_bytes();

        let mut stream = Vec::new();
        stream.extend_from_slice(&encode_lsp_frame(msg1));
        // Lowercase header + extra Content-Type header + LF-only separator.
        let extra = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\ncontent-length: {}\n\n",
            msg2.len()
        );
        stream.extend_from_slice(extra.as_bytes());
        stream.extend_from_slice(msg2);

        let mut reader = BufReader::new(Cursor::new(stream));
        assert_eq!(
            read_lsp_frame(&mut reader).await.unwrap().as_deref(),
            Some(&msg1[..])
        );
        assert_eq!(
            read_lsp_frame(&mut reader).await.unwrap().as_deref(),
            Some(msg2)
        );
        assert_eq!(read_lsp_frame(&mut reader).await.unwrap(), None);

        // Truncated body errors cleanly.
        let mut truncated =
            BufReader::new(Cursor::new(b"Content-Length: 20\r\n\r\nshort".to_vec()));
        assert!(read_lsp_frame(&mut truncated).await.is_err());
    }

    #[test]
    fn utf16_offset_conversions_handle_ascii_bmp_and_surrogate_pairs() {
        // "a" (1B, 1 u16) + "é" (2B, 1 u16) + "🚀" (4B, 2 u16) + "中" (3B, 1 u16) + "z" (1B, 1 u16)
        let line = "aé🚀中z";
        let idx_a = 0;
        let idx_e = "a".len();
        let idx_rocket = "aé".len();
        let idx_zhong = "aé🚀".len();
        let idx_z = "aé🚀中".len();
        let idx_end = line.len();

        assert_eq!(utf8_byte_to_utf16(line, idx_a), 0);
        assert_eq!(utf8_byte_to_utf16(line, idx_e), 1);
        assert_eq!(utf8_byte_to_utf16(line, idx_rocket), 2);
        assert_eq!(utf8_byte_to_utf16(line, idx_zhong), 4);
        assert_eq!(utf8_byte_to_utf16(line, idx_z), 5);
        assert_eq!(utf8_byte_to_utf16(line, idx_end), 6);

        assert_eq!(utf16_to_utf8_byte(line, 0), idx_a);
        assert_eq!(utf16_to_utf8_byte(line, 1), idx_e);
        assert_eq!(utf16_to_utf8_byte(line, 2), idx_rocket);
        assert_eq!(utf16_to_utf8_byte(line, 4), idx_zhong);
        assert_eq!(utf16_to_utf8_byte(line, 5), idx_z);
        assert_eq!(utf16_to_utf8_byte(line, 6), idx_end);
        assert_eq!(utf16_to_utf8_byte(line, 99), idx_end);
        assert_eq!(utf16_to_utf8_byte_strict(line, 7), None);
    }

    #[test]
    fn symbol_column_resolution_respects_word_boundaries_occurrence_and_utf16() {
        let src = "const account = counter(count) + count;\nconst label = \"🚀\" + foo(bar);\n";

        // Word-boundary match skips `account` and `counter`, picks first `count`.
        let p1 = resolve_position_in_text(src, Some(1), None, Some("count"), None).unwrap();
        assert_eq!(
            p1,
            Position {
                line: 0,
                character: 24
            }
        );

        // Second occurrence via explicit `occurrence`.
        let p2 = resolve_position_in_text(src, Some(1), None, Some("count"), Some(2)).unwrap();
        assert_eq!(
            p2,
            Position {
                line: 0,
                character: 33
            }
        );

        // Second occurrence via `symbol#N` syntax.
        let p2_hash = resolve_position_in_text(src, Some(1), None, Some("count#2"), None).unwrap();
        assert_eq!(p2_hash, p2);

        // UTF-16 column after surrogate-pair emoji 🚀 (takes 2 UTF-16 units).
        // Line 2: `const label = "` (15) + `🚀` (2) + `" + ` (4) = 21 for `foo`.
        let p_utf16 = resolve_position_in_text(src, Some(2), None, Some("foo"), None).unwrap();
        assert_eq!(
            p_utf16,
            Position {
                line: 1,
                character: 21
            }
        );

        // Explicit 1-based column fallback.
        let p_col = resolve_position_in_text(src, Some(1), Some(7), None, None).unwrap();
        assert_eq!(
            p_col,
            Position {
                line: 0,
                character: 6
            }
        );

        // Out-of-bounds occurrence fails.
        assert!(resolve_position_in_text(src, Some(1), None, Some("count"), Some(3)).is_err());
        assert!(resolve_position_in_text(src, Some(1), None, Some("missing"), None).is_err());
    }

    #[tokio::test]
    async fn rename_preview_renders_exact_snippets_without_modifying_files() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = canonicalize_or_normalize(dir.path());
        let math_path = cwd.join("math.ts");
        let main_path = cwd.join("main.ts");

        let math_src = "export function sum(a: number, b: number) { return a + b; }\n";
        let main_src = "import { sum } from \"./math\";\nconst value = sum(2, 1);\nfunction shadow(sum: number) { return sum; }\nconst example = \"sum(1, 2)\";\n";
        tokio::fs::write(&math_path, math_src).await.unwrap();
        tokio::fs::write(&main_path, main_src).await.unwrap();

        let math_uri = path_to_url(&math_path).unwrap();
        let main_uri = path_to_url(&main_path).unwrap();

        // Include both `documentChanges` and bogus `changes` to verify `documentChanges` wins.
        let edit: WorkspaceEdit = serde_json::from_value(json!({
            "changes": {
                main_uri.as_str(): [
                    { "range": { "start": { "line": 3, "character": 0 }, "end": { "line": 3, "character": 5 } }, "newText": "BOGUS" }
                ]
            },
            "documentChanges": [
                {
                    "textDocument": { "uri": math_uri.as_str(), "version": 1 },
                    "edits": [
                        { "range": { "start": { "line": 0, "character": 16 }, "end": { "line": 0, "character": 19 } }, "newText": "add" }
                    ]
                },
                {
                    "textDocument": { "uri": main_uri.as_str(), "version": 1 },
                    "edits": [
                        { "range": { "start": { "line": 0, "character": 9 }, "end": { "line": 0, "character": 12 } }, "newText": "add" },
                        { "range": { "start": { "line": 1, "character": 14 }, "end": { "line": 1, "character": 17 } }, "newText": "add" }
                    ]
                }
            ]
        }))
        .unwrap();

        let preview = format_rename_preview(&edit, &cwd).await.unwrap();
        let re1 =
            regex::Regex::new(r"main\.ts:1:\d+[^\n]*import \{ sum \}[^\n]*→[^\n]*import \{ add \}")
                .unwrap();
        let re2 =
            regex::Regex::new(r"main\.ts:2:\d+[^\n]*sum\(2, 1\)[^\n]*→[^\n]*add\(2, 1\)").unwrap();
        let re_shadow = regex::Regex::new(r"main\.ts:[34]:").unwrap();

        assert!(re1.is_match(&preview), "preview was:\n{preview}");
        assert!(re2.is_match(&preview), "preview was:\n{preview}");
        assert!(!re_shadow.is_match(&preview), "preview was:\n{preview}");

        // Preview must never modify files on disk.
        assert_eq!(
            tokio::fs::read_to_string(&main_path).await.unwrap(),
            main_src
        );
        assert_eq!(
            tokio::fs::read_to_string(&math_path).await.unwrap(),
            math_src
        );
    }

    #[test]
    fn apply_text_edits_handles_reverse_order_utf16_multiline_crlf_and_overlaps() {
        // Multiple edits on one line given in forward order, plus UTF-16 emoji offset.
        let src = "const x = \"🚀\" + sum(sum(1, 2), 3);\r\nconst y = sum(4, 5);\r\n";
        // Line 0 UTF-16: `const x = "` (11) + `🚀` (2) + `" + ` (4) = 17 (`sum`), 21 (`sum`)
        let edits = vec![
            TextEdit {
                range: Range::new(Position::new(0, 17), Position::new(0, 20)),
                new_text: "add".to_string(),
            },
            TextEdit {
                range: Range::new(Position::new(0, 21), Position::new(0, 24)),
                new_text: "add".to_string(),
            },
            TextEdit {
                range: Range::new(Position::new(1, 10), Position::new(1, 13)),
                new_text: "add".to_string(),
            },
        ];
        let applied = apply_text_edits_to_string(src, &edits).unwrap();
        assert_eq!(
            applied,
            "const x = \"🚀\" + add(add(1, 2), 3);\r\nconst y = add(4, 5);\r\n"
        );

        // Two zero-width insertions at the same position must land in array order.
        let inserts = vec![
            TextEdit {
                range: Range::new(Position::new(0, 0), Position::new(0, 0)),
                new_text: "first ".to_string(),
            },
            TextEdit {
                range: Range::new(Position::new(0, 0), Position::new(0, 0)),
                new_text: "second ".to_string(),
            },
        ];
        assert_eq!(
            apply_text_edits_to_string("world", &inserts).unwrap(),
            "first second world"
        );

        // Duplicate identical edits collapse cleanly.
        let dupes = vec![
            TextEdit {
                range: Range::new(Position::new(0, 0), Position::new(0, 3)),
                new_text: "bar".to_string(),
            },
            TextEdit {
                range: Range::new(Position::new(0, 0), Position::new(0, 3)),
                new_text: "bar".to_string(),
            },
        ];
        assert_eq!(
            apply_text_edits_to_string("foo()", &dupes).unwrap(),
            "bar()"
        );

        // Overlapping edits are rejected.
        let overlapping = vec![
            TextEdit {
                range: Range::new(Position::new(0, 0), Position::new(0, 4)),
                new_text: "a".to_string(),
            },
            TextEdit {
                range: Range::new(Position::new(0, 2), Position::new(0, 6)),
                new_text: "b".to_string(),
            },
        ];
        assert!(apply_text_edits_to_string("abcdef", &overlapping).is_err());
    }

    #[tokio::test]
    async fn run_lsp_enforces_readonly_actions() {
        let dir = tempfile::tempdir().unwrap();
        let manager = LspManager::new();
        let args = LspArgs {
            action: "rename".to_string(),
            file: Some("main.ts".to_string()),
            line: Some(1),
            column: None,
            symbol: Some("sum".to_string()),
            occurrence: None,
            query: None,
            limit: None,
            depth: None,
            cochange: None,
        };
        let err = run_lsp(&manager, dir.path(), args, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("read-only"));
        assert!(is_readonly_action("typeDefinition"));
        assert!(is_readonly_action("incoming_calls"));
        assert!(is_readonly_action("impact"));
        assert!(!is_readonly_action("rename"));
    }

    #[test]
    fn project_root_and_language_detection_work() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = canonicalize_or_normalize(dir.path());
        let pkg = cwd.join("packages").join("web");
        let src_dir = pkg.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(pkg.join("tsconfig.json"), "{}").unwrap();
        let ts_file = src_dir.join("app.tsx");
        std::fs::write(&ts_file, "export const x = 1;\n").unwrap();

        let (family, lang_id) = detect_language(&ts_file).unwrap();
        assert_eq!(family, LanguageFamily::TypeScript);
        assert_eq!(lang_id, "typescriptreact");

        let root = find_project_root(&ts_file, &cwd, family.root_markers());
        assert_eq!(root, pkg);

        assert_eq!(parse_tsc_major_version("Version 7.0.2\n"), Some(7));
        assert_eq!(parse_tsc_major_version("Version 5.8.3\n"), Some(5));
    }

    #[tokio::test]
    async fn eol_sentinel_u32_max_formatting_does_not_overflow() {
        let diag: Diagnostic = serde_json::from_value(json!({
            "range": {
                "start": { "line": u32::MAX, "character": u32::MAX },
                "end": { "line": u32::MAX, "character": u32::MAX }
            },
            "severity": 1,
            "message": "eof sentinel"
        }))
        .unwrap();
        let line = format_diagnostic_line(&diag, "file.ts");
        assert!(line.contains("eof sentinel"));

        let dir = tempfile::tempdir().unwrap();
        let cwd = canonicalize_or_normalize(dir.path());
        let file = cwd.join("a.ts");
        tokio::fs::write(&file, "const x = 1;\n").await.unwrap();
        let uri = path_to_url(&file).unwrap();
        let edit: WorkspaceEdit = serde_json::from_value(json!({
            "changes": {
                uri.as_str(): [
                    {
                        "range": {
                            "start": { "line": u32::MAX, "character": u32::MAX },
                            "end": { "line": u32::MAX, "character": u32::MAX }
                        },
                        "newText": "y"
                    }
                ]
            }
        }))
        .unwrap();
        let preview = format_rename_preview(&edit, &cwd).await.unwrap();
        assert!(preview.contains("source snippet unavailable"));
    }

    #[tokio::test]
    async fn lsp_manager_shutdown_rejects_new_starts() {
        let dir = tempfile::tempdir().unwrap();
        let manager = LspManager::new();
        manager.shutdown_all().await;

        let err = manager
            .get_or_start_for_family(
                LanguageFamily::TypeScript,
                dir.path(),
                dir.path(),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, RebarError::Cancelled(_)));
    }

    #[test]
    fn rust_skips_only_explicitly_ignored_local_index_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["data.noindex", "unignored.noindex", "generated"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        std::fs::write(root.join(".gitignore"), "/data.noindex\n/generated\n").unwrap();
        assert_eq!(
            rust_init_options(root),
            json!({"files":{"exclude":["data.noindex"]}})
        );
        std::fs::write(root.join("rust-analyzer.toml"), "").unwrap();
        assert_eq!(rust_init_options(root), json!({}));
    }

    #[test]
    fn flat_swift_podspecs_accept_mixed_sources_without_widening_scope() {
        for declaration in [
            "s.source_files = '*.swift'",
            "  s.source_files = '*.{swift,m}'",
            "pod.ios.source_files = \"*.{h,swift,mm}\" # one module\r\n",
            "pod.source_files='*.{m,swift}'",
        ] {
            assert!(podspec_includes_flat_swift(declaration), "{declaration}");
        }
        for declaration in [
            "s.source_files = '*.{h,m}'",
            "s.source_files = '*.{swiftinterface,m}'",
            "s.source_files = 'Sub/*.swift'",
            "s.source_files = '**/*.{m,swift}'",
            "s.source_files = 'One.swift'",
            "s.source_files = '*.{swift,m}' + more",
            "s.source_files = '*.{swift,#{other}}'",
            "s.osx.source_files = '*.swift'",
            "# s.source_files = '*.swift'",
        ] {
            assert!(!podspec_includes_flat_swift(declaration), "{declaration}");
        }
    }

    #[test]
    fn swift_roots_deployment_targets_and_coverage_follow_the_source_file() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        let ios = cwd.join("modules/audio/ios");
        std::fs::create_dir_all(&ios).unwrap();
        let file = ios.join("Engine.swift");
        std::fs::write(&file, "func start() {}\n").unwrap();
        std::fs::write(
            ios.join("Audio.podspec"),
            "s.platforms = {\n  :ios => '18.0',\n}\n",
        )
        .unwrap();
        assert_eq!(ios_deployment_target(&ios, &cwd).as_deref(), Some("18.0"));
        assert_eq!(
            detect_language(&file),
            Some((LanguageFamily::Swift, "swift"))
        );
        assert_eq!(
            find_project_root_for_family(LanguageFamily::Swift, &file, &cwd),
            ios
        );
        let pkg = cwd.join("modules/audio");
        std::fs::write(pkg.join("Package.swift"), "").unwrap();
        assert_eq!(
            find_project_root_for_family(LanguageFamily::Swift, &file, &cwd),
            pkg
        );
        assert_eq!(infer_workspace_root_for_path(&file), pkg);
        assert!(is_test_path("SoundTests.swift"));
        let (code, text) = classify_file_symbol_mentions(
            &file,
            "func start() {}\n// start\nlet label = \"start\"\nlet s = \"\\(start())\"\n",
            "start",
        );
        assert_eq!(code, vec![1, 4]);
        assert_eq!(text, vec![2, 3]);
    }

    #[test]
    fn is_test_path_classifies_directories_and_filenames() {
        for path in [
            "tests/unit.rs",
            "test/app.ts",
            "src/tests/foo.rs",
            "packages/web/test/util.ts",
            "src/__tests__/Button.tsx",
            "__tests__/a.js",
            "src/math.test.ts",
            "src/math.spec.tsx",
            "pkg/handler_test.go",
            "src/lib_test.rs",
            "pkg/test_auth.py",
            "test_helper.rs",
            r"src\__tests__\widget.ts",
            "./tests/integration.rs",
            "SRC/TESTS/Case.TS",
        ] {
            assert!(is_test_path(path), "expected test path for: {path}");
        }

        for path in [
            "src/main.rs",
            "src/contest/app.ts",
            "src/latest/index.ts",
            "src/attest.rs",
            "src/testing.rs",
            "src/my_tests.rs",
            "README.md",
            "",
        ] {
            assert!(!is_test_path(path), "expected non-test path for: {path}");
        }
    }

    #[test]
    fn format_impact_output_handles_multidepth_test_grouping_truncation_and_json() {
        let entries = [
            ImpactEntry {
                depth: 1,
                rel_path: "src/checkout.ts".to_string(),
                line: 18,
                column: 5,
                symbol: "submitOrder".to_string(),
                snippet: "chargeCard(order.total);".to_string(),
                is_test: is_test_path("src/checkout.ts"),
                via: "call_hierarchy".to_string(),
            },
            ImpactEntry {
                depth: 2,
                rel_path: "src/__tests__/checkout.spec.ts".to_string(),
                line: 44,
                column: 9,
                symbol: "testSubmitOrder".to_string(),
                snippet: "await submitOrder(cart);".to_string(),
                is_test: is_test_path("src/__tests__/checkout.spec.ts"),
                via: "call_hierarchy".to_string(),
            },
            ImpactEntry {
                depth: 1,
                rel_path: "tests/billing.test.ts".to_string(),
                line: 12,
                column: 3,
                symbol: "(reference)".to_string(),
                snippet: "expect(chargeCard(10)).toBe(true);".to_string(),
                is_test: is_test_path("tests/billing.test.ts"),
                via: "references".to_string(),
            },
            ImpactEntry {
                depth: 1,
                rel_path: "tests/billing.test.ts".to_string(),
                line: 27,
                column: 3,
                symbol: "(reference)".to_string(),
                snippet: "expect(() => chargeCard(-1)).toThrow();".to_string(),
                is_test: is_test_path("tests/billing.test.ts"),
                via: "references".to_string(),
            },
        ];

        let formatted = format_impact_output(
            "chargeCard",
            "src/billing.ts",
            42,
            2,
            &ImpactSource::LspVerified,
            &entries,
            None,
            2,
            crate::results::DEFAULT_PREVIEW_BYTES,
        );

        assert_eq!(formatted.total, 4);
        assert_eq!(formatted.shown, 2);
        assert!(formatted.truncated);

        assert!(formatted.preview_text.starts_with(
            "Impact analysis for `chargeCard` (src/billing.ts:42) — 4 affected locations across 3 files (2 test files), depth <= 2:"
        ));
        assert!(formatted
            .preview_text
            .contains("\nSource: lsp (verified)\n"));
        assert!(formatted.preview_text.contains(
            "\nCallers & references:\n  [d1] src/checkout.ts:18:5  submitOrder — chargeCard(order.total);\n    [d2] src/__tests__/checkout.spec.ts:44:9  testSubmitOrder — await submitOrder(cart);"
        ));
        assert!(formatted
            .preview_text
            .contains("... 2 more affected location(s) not shown."));
        assert!(formatted.preview_text.contains(
            "\nAffected test files:\n  src/__tests__/checkout.spec.ts (1 location)\n  tests/billing.test.ts (2 locations)"
        ));

        // Full text retains every entry without truncation notice.
        assert!(!formatted.full_text.contains("more affected location"));
        assert!(formatted
            .full_text
            .contains("  [d1] tests/billing.test.ts:27:3  (reference) — expect(() => chargeCard(-1)).toThrow();"));

        // Structured JSON contains all 4 items with exact fields + verified provenance.
        let items = formatted.items_json.as_array().unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0]["depth"], 1);
        assert_eq!(items[0]["path"], "src/checkout.ts");
        assert_eq!(items[0]["line"], 18);
        assert_eq!(items[0]["column"], 5);
        assert_eq!(items[0]["symbol"], "submitOrder");
        assert_eq!(items[0]["snippet"], "chargeCard(order.total);");
        assert_eq!(items[0]["is_test"], false);
        assert_eq!(items[0]["via"], "call_hierarchy");
        assert_eq!(items[0]["tier"], "verified");
        assert_eq!(items[0]["source"], "lsp");
        assert_eq!(items[1]["depth"], 2);
        assert_eq!(items[1]["is_test"], true);
        assert_eq!(items[2]["via"], "references");

        // No test files renders `(none detected)`.
        let no_tests = format_impact_output(
            "chargeCard",
            "src/billing.ts",
            42,
            2,
            &ImpactSource::LspVerified,
            &entries[..1],
            None,
            50,
            crate::results::DEFAULT_PREVIEW_BYTES,
        );
        assert!(!no_tests.truncated);
        assert!(no_tests
            .preview_text
            .contains("\nAffected test files:\n  (none detected"));
        assert!(no_tests.preview_text.contains("non-exhaustive"));
    }

    #[test]
    fn impact_bfs_graph_avoids_cycles_and_respects_depth_and_limit() {
        // Graph:
        //   target <- [target (self-loop), caller_a, caller_b]
        //   caller_a <- [target (2-cycle), caller_b (already d1), grand_a]
        //   caller_b <- [grand_a (diamond), grand_b]
        //   grand_a <- [caller_a (cycle), great_grand (d3)]
        let mut edges: HashMap<&str, Vec<(&str, &str, u32)>> = HashMap::new();
        edges.insert(
            "target",
            vec![
                ("target", "src/a.rs", 1),
                ("caller_a", "src/a.rs", 10),
                ("caller_b", "src/b.rs", 20),
            ],
        );
        edges.insert(
            "caller_a",
            vec![
                ("target", "src/a.rs", 1),
                ("caller_b", "src/b.rs", 20),
                ("grand_a", "tests/a_test.rs", 30),
            ],
        );
        edges.insert(
            "caller_b",
            vec![
                ("grand_a", "tests/a_test.rs", 30),
                ("grand_b", "src/c.rs", 40),
            ],
        );
        edges.insert(
            "grand_a",
            vec![
                ("caller_a", "src/a.rs", 10),
                ("great_grand", "src/d.rs", 50),
            ],
        );

        let mut graph =
            ImpactBfsGraph::new(("src/a.rs".to_string(), 1, "target".to_string()), 2, 50);
        let mut queue: VecDeque<(&str, u32, Option<usize>)> = VecDeque::new();
        queue.push_back(("target", 0, None));

        while let Some((sym, depth, parent_idx)) = queue.pop_front() {
            if !graph.can_expand(depth) {
                continue;
            }
            if let Some(callers) = edges.get(sym) {
                let next_depth = depth + 1;
                for &(caller_name, path, line) in callers {
                    let key = (path.to_string(), line, caller_name.to_string());
                    let entry = ImpactEntry {
                        depth: next_depth,
                        rel_path: path.to_string(),
                        line: line + 1,
                        column: 1,
                        symbol: caller_name.to_string(),
                        snippet: String::new(),
                        is_test: is_test_path(path),
                        via: "call_hierarchy".to_string(),
                    };
                    if let Some(node_idx) = graph.try_add_caller(key, parent_idx, entry) {
                        if graph.can_expand(next_depth) {
                            queue.push_back((caller_name, next_depth, Some(node_idx)));
                        }
                    }
                }
            }
        }

        let flat = graph.flatten();
        let names_and_depths: Vec<(&str, u32)> =
            flat.iter().map(|e| (e.symbol.as_str(), e.depth)).collect();
        // Tree pre-order: caller_a followed by its child grand_a, then caller_b and grand_b.
        // Self-loop target, mutual cycle target/caller_a, diamond duplicate grand_a,
        // and depth-3 great_grand are all excluded.
        assert_eq!(
            names_and_depths,
            vec![
                ("caller_a", 1),
                ("grand_a", 2),
                ("caller_b", 1),
                ("grand_b", 2),
            ]
        );

        // Enforce strict collect_limit cap.
        let mut capped =
            ImpactBfsGraph::new(("src/a.rs".to_string(), 1, "target".to_string()), 4, 2);
        let mut q2: VecDeque<(&str, u32, Option<usize>)> = VecDeque::new();
        q2.push_back(("target", 0, None));
        while let Some((sym, depth, parent_idx)) = q2.pop_front() {
            if !capped.can_expand(depth) {
                continue;
            }
            if let Some(callers) = edges.get(sym) {
                for &(caller_name, path, line) in callers {
                    let key = (path.to_string(), line, caller_name.to_string());
                    let entry = ImpactEntry {
                        depth: depth + 1,
                        rel_path: path.to_string(),
                        line: line + 1,
                        column: 1,
                        symbol: caller_name.to_string(),
                        snippet: String::new(),
                        is_test: false,
                        via: "call_hierarchy".to_string(),
                    };
                    if let Some(idx) = capped.try_add_caller(key, parent_idx, entry) {
                        if capped.can_expand(depth + 1) {
                            q2.push_back((caller_name, depth + 1, Some(idx)));
                        }
                    }
                }
            }
        }
        assert_eq!(capped.flatten().len(), 2);
    }

    #[tokio::test]
    async fn workspace_edit_mutation_capture_records_before_bytes_and_after_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = canonicalize_or_normalize(dir.path());
        let math_path = cwd.join("math.ts");
        let main_path = cwd.join("main.ts");

        let math_before = "export function sum(a: number, b: number) { return a + b; }\n";
        let main_before = "import { sum } from \"./math\";\nconst total = sum(2, 3);\n";
        tokio::fs::write(&math_path, math_before).await.unwrap();
        tokio::fs::write(&main_path, main_before).await.unwrap();

        let math_uri = path_to_url(&math_path).unwrap();
        let main_uri = path_to_url(&main_path).unwrap();

        let edit: WorkspaceEdit = serde_json::from_value(json!({
            "documentChanges": [
                {
                    "textDocument": { "uri": math_uri.as_str(), "version": 1 },
                    "edits": [
                        { "range": { "start": { "line": 0, "character": 16 }, "end": { "line": 0, "character": 19 } }, "newText": "add" }
                    ]
                },
                {
                    "textDocument": { "uri": main_uri.as_str(), "version": 1 },
                    "edits": [
                        { "range": { "start": { "line": 0, "character": 9 }, "end": { "line": 0, "character": 12 } }, "newText": "add" },
                        { "range": { "start": { "line": 1, "character": 14 }, "end": { "line": 1, "character": 17 } }, "newText": "add" }
                    ]
                }
            ]
        }))
        .unwrap();

        let applied = apply_workspace_edit_files(&edit, &cwd, None).await.unwrap();
        assert_eq!(applied.mutations.len(), 2);
        assert_eq!(applied.touched_files.len(), 2);

        let math_after = tokio::fs::read(&math_path).await.unwrap();
        let main_after = tokio::fs::read(&main_path).await.unwrap();
        assert_eq!(
            String::from_utf8(math_after.clone()).unwrap(),
            "export function add(a: number, b: number) { return a + b; }\n"
        );
        assert_eq!(
            String::from_utf8(main_after.clone()).unwrap(),
            "import { add } from \"./math\";\nconst total = add(2, 3);\n"
        );

        let math_mut = applied
            .mutations
            .iter()
            .find(|m| m.original_path == math_path)
            .unwrap();
        assert_eq!(math_mut.new_path, None);
        assert!(!math_mut.deleted);
        assert_eq!(
            math_mut.before_bytes.as_deref(),
            Some(math_before.as_bytes())
        );
        assert_eq!(
            math_mut.after_hash.as_deref(),
            Some(sha256_hex(&math_after).as_str())
        );
        #[cfg(unix)]
        assert!(math_mut.before_mode.is_some());

        let main_mut = applied
            .mutations
            .iter()
            .find(|m| m.original_path == main_path)
            .unwrap();
        assert_eq!(
            main_mut.before_bytes.as_deref(),
            Some(main_before.as_bytes())
        );
        assert_eq!(
            main_mut.after_hash.as_deref(),
            Some(sha256_hex(&main_after).as_str())
        );
        assert!(applied.touched_files.contains(&math_path));
        assert!(applied.touched_files.contains(&main_path));
    }

    #[tokio::test]
    async fn workspace_edit_resource_ops_coalesce_mutations_and_touched_files() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = canonicalize_or_normalize(dir.path());
        let old_path = cwd.join("old.ts");
        let renamed_path = cwd.join("renamed.ts");
        let fresh_path = cwd.join("fresh.ts");
        let obsolete_path = cwd.join("obsolete.ts");

        let old_before = "export const oldVal = 1;\n";
        let obsolete_before = "export const dead = 0;\n";
        tokio::fs::write(&old_path, old_before).await.unwrap();
        tokio::fs::write(&obsolete_path, obsolete_before)
            .await
            .unwrap();

        let old_uri = path_to_url(&old_path).unwrap();
        let renamed_uri = path_to_url(&renamed_path).unwrap();
        let fresh_uri = path_to_url(&fresh_path).unwrap();
        let obsolete_uri = path_to_url(&obsolete_path).unwrap();

        let edit: WorkspaceEdit = serde_json::from_value(json!({
            "documentChanges": [
                {
                    "textDocument": { "uri": old_uri.as_str(), "version": 1 },
                    "edits": [
                        { "range": { "start": { "line": 0, "character": 13 }, "end": { "line": 0, "character": 19 } }, "newText": "newVal" }
                    ]
                },
                {
                    "kind": "rename",
                    "oldUri": old_uri.as_str(),
                    "newUri": renamed_uri.as_str()
                },
                {
                    "kind": "create",
                    "uri": fresh_uri.as_str()
                },
                {
                    "textDocument": { "uri": fresh_uri.as_str(), "version": 1 },
                    "edits": [
                        { "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } }, "newText": "export const fresh = true;\n" }
                    ]
                },
                {
                    "kind": "delete",
                    "uri": obsolete_uri.as_str()
                }
            ]
        }))
        .unwrap();

        let applied = apply_workspace_edit_files(&edit, &cwd, None).await.unwrap();
        assert_eq!(applied.mutations.len(), 3);

        // 1. Edited + renamed file coalesced into one mutation.
        let renamed_bytes = tokio::fs::read(&renamed_path).await.unwrap();
        assert_eq!(
            String::from_utf8(renamed_bytes.clone()).unwrap(),
            "export const newVal = 1;\n"
        );
        let rename_mut = applied
            .mutations
            .iter()
            .find(|m| m.original_path == old_path)
            .unwrap();
        assert_eq!(rename_mut.new_path.as_deref(), Some(renamed_path.as_path()));
        assert_eq!(
            rename_mut.before_bytes.as_deref(),
            Some(old_before.as_bytes())
        );
        assert_eq!(
            rename_mut.after_hash.as_deref(),
            Some(sha256_hex(&renamed_bytes).as_str())
        );
        assert!(!rename_mut.deleted);

        // 2. Created + edited file coalesced into one mutation with before_bytes = None.
        let fresh_bytes = tokio::fs::read(&fresh_path).await.unwrap();
        let fresh_mut = applied
            .mutations
            .iter()
            .find(|m| m.original_path == fresh_path)
            .unwrap();
        assert_eq!(fresh_mut.before_bytes, None);
        assert_eq!(fresh_mut.new_path, None);
        assert_eq!(
            fresh_mut.after_hash.as_deref(),
            Some(sha256_hex(&fresh_bytes).as_str())
        );
        assert!(!fresh_mut.deleted);

        // 3. Deleted file captured with before_bytes and after_hash = None.
        let del_mut = applied
            .mutations
            .iter()
            .find(|m| m.original_path == obsolete_path)
            .unwrap();
        assert!(del_mut.deleted);
        assert_eq!(del_mut.after_hash, None);
        assert_eq!(
            del_mut.before_bytes.as_deref(),
            Some(obsolete_before.as_bytes())
        );

        // touched_files contains only existing post-apply paths.
        assert_eq!(applied.touched_files, vec![fresh_path, renamed_path]);
    }

    #[test]
    fn post_edit_diagnostics_formatting_sorts_filters_and_caps() {
        let make_diag = |line: u32, sev: DiagnosticSeverity, msg: &str| -> Diagnostic {
            Diagnostic {
                range: Range::new(Position::new(line, 0), Position::new(line, 4)),
                severity: Some(sev),
                message: msg.to_string(),
                ..Diagnostic::default()
            }
        };

        // Only info/hint diagnostics -> clean 0/0 summary.
        let clean_items = [
            (
                "src/a.ts".to_string(),
                make_diag(0, DiagnosticSeverity::HINT, "hint msg"),
            ),
            (
                "src/a.ts".to_string(),
                make_diag(1, DiagnosticSeverity::INFORMATION, "info msg"),
            ),
        ];
        let clean = format_post_edit_diagnostics(2, &clean_items, &[], &["tsgo".to_string()]);
        assert_eq!(
            clean,
            "Diagnostics (post-edit): 0 errors, 0 warnings across 2 checked file(s) [via tsgo]."
        );

        // Errors sort before warnings and cap at POST_EDIT_DIAGNOSTICS_LIMIT.
        let mut mixed = vec![(
            "src/b.ts".to_string(),
            make_diag(2, DiagnosticSeverity::WARNING, "unused variable"),
        )];
        for i in 0..32u32 {
            mixed.push((
                "src/a.ts".to_string(),
                make_diag(i, DiagnosticSeverity::ERROR, &format!("type error {i}")),
            ));
        }
        let report =
            format_post_edit_diagnostics(2, &mixed, &[], &["effect-tsgo-tsrs".to_string()]);
        assert!(report.starts_with(
            "Diagnostics (post-edit): 32 error(s), 1 warning(s) across 2 checked file(s) [via effect-tsgo-tsrs]"
        ));
        assert!(report.contains("src/a.ts:1:1 [error] type error 0"));
        assert!(report.contains("... 3 more diagnostic(s) not shown."));

        // Mixed checked + unchecked files report both clearly.
        let partial = format_post_edit_diagnostics(
            1,
            &[],
            &[(
                "src/lib.rs".to_string(),
                "Failed to start Rust language server. Run `rustup component add rust-analyzer`."
                    .to_string(),
            )],
            &["tsrs".to_string()],
        );
        assert!(partial.contains("0 errors, 0 warnings across 1 checked file(s) [via tsrs]."));
        assert!(partial.contains("Unchecked file(s) (1 could not be checked):"));
        assert!(partial.contains("src/lib.rs: Failed to start Rust language server."));

        // All unchecked files report clearly instead of empty/silent.
        let all_failed = format_post_edit_diagnostics(
            0,
            &[],
            &[(
                "src/main.rs".to_string(),
                "rust-analyzer broken".to_string(),
            )],
            &[],
        );
        assert!(all_failed.contains("could not check 1 file(s) (0 checked)"));
        assert!(all_failed.contains("src/main.rs: rust-analyzer broken"));
    }

    #[tokio::test]
    async fn args_defaults_and_empty_post_edit_helpers_behave_safely() {
        let lsp_args: LspArgs = serde_json::from_value(json!({
            "action": "impact",
            "file": "src/lib.rs",
            "line": 10,
            "symbol": "run"
        }))
        .unwrap();
        assert_eq!(lsp_args.depth, None);

        let lsp_args_depth: LspArgs = serde_json::from_value(json!({
            "action": "impact",
            "file": "src/lib.rs",
            "depth": 3
        }))
        .unwrap();
        assert_eq!(lsp_args_depth.depth, Some(3));

        let rename_args: LspRenameArgs = serde_json::from_value(json!({
            "file": "src/lib.rs",
            "line": 5,
            "symbol": "old_fn",
            "new_name": "new_fn",
            "apply": true
        }))
        .unwrap();
        assert!(!rename_args.diagnostics);

        let rename_args_diag: LspRenameArgs = serde_json::from_value(json!({
            "file": "src/lib.rs",
            "line": 5,
            "symbol": "old_fn",
            "new_name": "new_fn",
            "apply": true,
            "diagnostics": true
        }))
        .unwrap();
        assert!(rename_args_diag.diagnostics);

        let dir = tempfile::tempdir().unwrap();
        let readme = dir.path().join("README.md");
        tokio::fs::write(&readme, "# hello\n").await.unwrap();
        let manager = LspManager::new();

        // Non-LSP file reports clearly why it could not be checked without starting any server.
        let non_lsp_report = collect_post_edit_diagnostics(
            &manager,
            dir.path(),
            &[readme],
            CancellationToken::new(),
        )
        .await
        .expect("unchecked non-LSP file must be reported explicitly");
        assert!(non_lsp_report.contains("README.md"));
        assert!(non_lsp_report.contains("no built-in language server mapping"));
        assert!(manager.active_clients_snapshot().await.is_empty());

        // Workspace diagnostics with no active servers refuses to report "no issues".
        let ws_diag = run_workspace_cached_diagnostics(&manager, dir.path(), None, 8192)
            .await
            .unwrap();
        let ws_text = ws_diag.tool_result.plain_text();
        assert!(ws_text.contains("no active language servers"));
        assert!(!ws_text.contains("No workspace diagnostics reported"));

        // sync_reverted_paths never cold-starts servers.
        let ts_file = dir.path().join("a.ts");
        tokio::fs::write(&ts_file, "export const x = 1;\n")
            .await
            .unwrap();
        sync_reverted_paths(
            &manager,
            dir.path(),
            &[ts_file],
            &[dir.path().join("gone.ts")],
        )
        .await;
        assert!(manager.active_clients_snapshot().await.is_empty());

        // IMPACT_DEFAULT_DEPTH is 1 (opt-in 2..=4) and `cochange` defaults to None (-> true).
        assert_eq!(IMPACT_DEFAULT_DEPTH, 1);
        assert_eq!(lsp_args.cochange, None);
        let lsp_args_no_cochange: LspArgs = serde_json::from_value(json!({
            "action": "impact",
            "file": "src/lib.rs",
            "cochange": false
        }))
        .unwrap();
        assert_eq!(lsp_args_no_cochange.cochange, Some(false));
    }

    #[cfg(unix)]
    #[test]
    fn probe_lsp_binary_detects_broken_rustup_shim_and_healthy_lsp_with_notifications() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();

        // 1. Fake rustup shim failing with missing rust-analyzer component.
        let broken_shim = dir.path().join("rust-analyzer");
        std::fs::write(
            &broken_shim,
            "#!/bin/sh\necho \"error: Unknown binary 'rust-analyzer' in official toolchain 'stable-aarch64-apple-darwin'\" >&2\nexit 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&broken_shim).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&broken_shim, perms).unwrap();

        let broken_res = probe_lsp_binary_sync("rust-analyzer", &broken_shim, &[], &json!({}));
        match broken_res {
            ProbeOutcome::Broken { reason } => {
                assert!(
                    reason.contains("Unknown binary 'rust-analyzer'"),
                    "unexpected reason: {reason}"
                );
                assert!(reason.contains("status 1"), "unexpected reason: {reason}");
            }
            ProbeOutcome::Healthy { .. } => panic!("broken shim must not probe healthy"),
        }

        // 2. Fake old tsc (5.7.3) rejecting --lsp.
        let old_tsc = dir.path().join("tsc");
        std::fs::write(
            &old_tsc,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"Version 5.7.3\"; exit 0; fi\necho \"error TS5023: Unknown compiler option '--lsp'.\"\nexit 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&old_tsc).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&old_tsc, perms).unwrap();

        let tsc_res = probe_lsp_binary_sync("tsc", &old_tsc, &["--lsp", "--stdio"], &json!({}));
        match tsc_res {
            ProbeOutcome::Broken { reason } => {
                assert!(
                    reason.contains("5.7.3") && reason.contains("TypeScript 7+"),
                    "unexpected tsc reason: {reason}"
                );
            }
            ProbeOutcome::Healthy { .. } => panic!("tsc 5.7.3 must not probe healthy"),
        }

        // 3. Fake healthy LSP that sends a window/logMessage notification BEFORE the initialize response (like tsgo).
        let healthy_lsp = dir.path().join("mock-lsp");
        std::fs::write(
            &healthy_lsp,
            r#"#!/bin/sh
# Read one initialize request header+body then emit a notification followed by initialize response.
notif='{"jsonrpc":"2.0","method":"window/logMessage","params":{"type":3,"message":"booting"}}'
resp='{"jsonrpc":"2.0","id":1,"result":{"capabilities":{"hoverProvider":true},"serverInfo":{"name":"mock","version":"9.9.9"}}}'
printf "Content-Length: %d\r\n\r\n%s" "${#notif}" "$notif"
printf "Content-Length: %d\r\n\r\n%s" "${#resp}" "$resp"
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&healthy_lsp).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&healthy_lsp, perms).unwrap();

        let healthy_res = probe_lsp_binary_sync("tsgo", &healthy_lsp, &[], &json!({}));
        assert_eq!(
            healthy_res,
            ProbeOutcome::Healthy {
                version: Some("9.9.9".to_string())
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lsp_manager_names_broken_shim_and_rustup_fix_hint() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let broken_shim = dir.path().join("rust-analyzer");
        std::fs::write(
            &broken_shim,
            "#!/bin/sh\necho \"error: Unknown binary 'rust-analyzer' in official toolchain 'stable-aarch64-apple-darwin'\" >&2\nexit 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&broken_shim).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&broken_shim, perms).unwrap();

        let manager = LspManager::new();
        let candidate = ServerCandidate {
            server_id: "rust-analyzer".to_string(),
            command: broken_shim,
            args: vec![],
            init_options: json!({}),
            settings: json!({}),
        };
        let Err(err) = manager
            .start_from_candidates(
                (
                    LanguageFamily::Rust.id().to_string(),
                    dir.path().to_path_buf(),
                ),
                LanguageFamily::Rust,
                &[candidate],
                dir.path(),
                &CancellationToken::new(),
            )
            .await
        else {
            panic!("broken rust-analyzer candidate must fail");
        };
        let msg = err.to_string();
        assert!(msg.contains("Unknown binary 'rust-analyzer'"), "msg: {msg}");
        assert!(
            msg.contains("rustup component add rust-analyzer"),
            "msg: {msg}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ts_server_discovery_prefers_effect_tsgo_and_tsrs_and_honors_override() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let make_mock_lsp = |name: &str, version: &str| {
            let p = bin_dir.join(name);
            let script = format!(
                r#"#!/bin/sh
resp='{{"jsonrpc":"2.0","id":1,"result":{{"capabilities":{{"hoverProvider":true}},"serverInfo":{{"name":"{name}","version":"{version}"}}}}}}'
printf "Content-Length: %d\r\n\r\n%s" "${{#resp}}" "$resp"
"#
            );
            std::fs::write(&p, script).unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
            p
        };

        let effect_tsgo = make_mock_lsp("effect-tsgo", "7.1.0-beta+effect-tsgo.0.67.1");
        let tsrs = make_mock_lsp("tsrs", "7.1.0-beta.tsrs4");
        let tsgo = make_mock_lsp("tsgo", "7.0.0-dev");

        // 1. Default priority: project-local effect-tsgo (tsrs) -> project-local tsrs -> (optional PATH tsrs) -> project-local tsgo.
        let ordered =
            discover_typescript_candidates_with_override(dir.path(), dir.path(), None).unwrap();
        assert_eq!(ordered[0].candidate.server_id, "effect-tsgo-tsrs");
        assert_eq!(ordered[0].candidate.args, vec!["tsrs", "--lsp", "--stdio"]);
        assert_eq!(ordered[1].candidate.server_id, "tsrs");
        assert_eq!(ordered[1].candidate.args, vec!["--lsp", "--stdio"]);
        assert_eq!(ordered[1].origin, "project-local");
        let tsgo_pos = ordered
            .iter()
            .position(|c| c.candidate.server_id == "tsgo" && c.origin == "project-local")
            .expect("project-local tsgo present");
        assert!(tsgo_pos >= 2, "tsgo must rank after tsrs candidates");

        // 2. Doctor selection resolves effect-tsgo-tsrs by default with clear explanation.
        let default_sel = resolve_typescript_server_for_project(dir.path(), None);
        assert_eq!(
            default_sel.selected_server.as_deref(),
            Some("effect-tsgo-tsrs")
        );
        assert_eq!(
            default_sel.selected_version.as_deref(),
            Some("7.1.0-beta+effect-tsgo.0.67.1")
        );
        assert!(
            default_sel.reason.contains("tsrs-first"),
            "{}",
            default_sel.reason
        );

        // 3. Named override forces tsgo over effect-tsgo and tsrs.
        let forced_tsgo = resolve_typescript_server_for_project(dir.path(), Some("tsgo"));
        assert_eq!(forced_tsgo.selected_server.as_deref(), Some("tsgo"));
        assert!(forced_tsgo.reason.contains("REBAR_TS_SERVER=tsgo"));

        // 4. Explicit path override works for any executable path.
        let forced_path =
            resolve_typescript_server_for_project(dir.path(), Some(&tsrs.display().to_string()));
        assert_eq!(forced_path.selected_server.as_deref(), Some("tsrs"));
        assert_eq!(
            forced_path.selected_path.as_deref(),
            Some(tsrs.to_string_lossy().as_ref())
        );

        // 5. Unknown non-path override fails cleanly.
        let bad = resolve_typescript_server_for_project(dir.path(), Some("bogus-server"));
        assert!(bad.selected_server.is_none());
        assert!(bad.reason.contains("REBAR_TS_SERVER"));

        let _ = (effect_tsgo, tsgo);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lsp_manager_demotes_crashed_tsrs_and_falls_back_to_tsgo() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let make_mock_persistent_lsp = |name: &str, version: &str| {
            let p = dir.path().join(name);
            let script = format!(
                r#"#!/bin/sh
python3 -u -c '
import sys, json
def read_msg():
    cl = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line: return None
        if line in (b"\r\n", b"\n"): break
        if line.lower().startswith(b"content-length:"):
            cl = int(line.split(b":",1)[1].strip())
    return json.loads(sys.stdin.buffer.read(cl)) if cl else None
def send(obj):
    b = json.dumps(obj).encode()
    sys.stdout.buffer.write(f"Content-Length: {{len(b)}}\r\n\r\n".encode() + b)
    sys.stdout.buffer.flush()
while True:
    m = read_msg()
    if m is None: break
    if m.get("method") == "initialize":
        send({{"jsonrpc":"2.0","id":m["id"],"result":{{"capabilities":{{"hoverProvider":True}},"serverInfo":{{"name":"{name}","version":"{version}"}}}}}})
    elif m.get("method") == "shutdown":
        send({{"jsonrpc":"2.0","id":m["id"],"result":None}})
    elif m.get("method") == "exit":
        break
'
"#
            );
            std::fs::write(&p, script).unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
            p
        };

        let tsrs_path = make_mock_persistent_lsp("tsrs", "7.1.0-beta");
        let tsgo_path = make_mock_persistent_lsp("tsgo", "7.0.0-dev");

        let cands = vec![
            ServerCandidate {
                server_id: "tsrs".to_string(),
                command: tsrs_path,
                args: vec![],
                init_options: json!({}),
                settings: json!({}),
            },
            ServerCandidate {
                server_id: "tsgo".to_string(),
                command: tsgo_path,
                args: vec![],
                init_options: json!({}),
                settings: json!({}),
            },
        ];

        let manager = LspManager::new();
        let norm_root = canonicalize_or_normalize(dir.path());
        let key = (
            LanguageFamily::TypeScript.id().to_string(),
            norm_root.clone(),
        );

        // First start selects tsrs.
        let first = manager
            .start_from_candidates(
                key.clone(),
                LanguageFamily::TypeScript,
                &cands,
                &norm_root,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(first.server_id, "tsrs");

        // Simulate tsrs crash (e.g. segfault): mark dead + record crashed.
        first.shutdown().await;
        manager.record_crashed_client(&first).await;

        // Next start automatically demotes crashed tsrs and falls back to tsgo.
        let second = manager
            .start_from_candidates(
                key,
                LanguageFamily::TypeScript,
                &cands,
                &norm_root,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(second.server_id, "tsgo");
        manager.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn post_edit_diagnostics_reports_broken_server_with_fix_hint_instead_of_none() {
        // Edit a .zig file in a tempdir where zls is absent (or broken); must surface unchecked reason + install hint.
        let dir = tempfile::tempdir().unwrap();
        let zig_file = dir.path().join("main.zig");
        tokio::fs::write(&zig_file, "pub fn main() void {}\n")
            .await
            .unwrap();
        let manager = LspManager::new();

        // Only run this assertion if zls is not installed, otherwise test a custom unsupported extension + broken path check.
        if which::which("zls").is_err() {
            let report = collect_post_edit_diagnostics(
                &manager,
                dir.path(),
                &[zig_file],
                CancellationToken::new(),
            )
            .await
            .expect("missing server must report unchecked file, never None");
            assert!(report.contains("main.zig"), "report was: {report}");
            assert!(
                report.contains("No language server found for Zig"),
                "report was: {report}"
            );
            assert!(report.contains("zls"), "report was: {report}");
        }
    }

    #[test]
    fn format_impact_sheds_cochange_tail_first_before_verified_callers() {
        let entries = vec![
            ImpactEntry {
                depth: 1,
                rel_path: "src/api.rs".to_string(),
                line: 10,
                column: 5,
                symbol: "handle_req".to_string(),
                snippet: "charge(order);".to_string(),
                is_test: false,
                via: "call_hierarchy".to_string(),
            },
            ImpactEntry {
                depth: 1,
                rel_path: "src/worker.rs".to_string(),
                line: 22,
                column: 9,
                symbol: "process_job".to_string(),
                snippet: "charge(job.order);".to_string(),
                is_test: false,
                via: "call_hierarchy".to_string(),
            },
            ImpactEntry {
                depth: 1,
                rel_path: "tests/billing_test.rs".to_string(),
                line: 8,
                column: 5,
                symbol: "test_charge".to_string(),
                snippet: "assert!(charge(o).is_ok());".to_string(),
                is_test: true,
                via: "call_hierarchy".to_string(),
            },
        ];

        let cochange = crate::cochange::CoChangeReport {
            partners: vec![
                crate::cochange::CoChangePartner {
                    path: "config/billing.toml".to_string(),
                    together: 5,
                    target_commits: 5,
                    confidence: 1.0,
                },
                crate::cochange::CoChangePartner {
                    path: "migrations/001_ledger.sql".to_string(),
                    together: 4,
                    target_commits: 5,
                    confidence: 0.8,
                },
                crate::cochange::CoChangePartner {
                    path: "deploy/Dockerfile".to_string(),
                    together: 3,
                    target_commits: 5,
                    confidence: 0.6,
                },
            ],
            target_commits: 5,
            commits_scanned: 10,
            bulk_commits_skipped: 0,
            note: None,
        };

        // 1. Ample budget renders all 3 verified entries + all 3 co-change partners.
        let full = format_impact_output(
            "charge",
            "src/billing.rs",
            4,
            IMPACT_DEFAULT_DEPTH,
            &ImpactSource::LspVerified,
            &entries,
            Some(&cochange),
            50,
            crate::results::DEFAULT_PREVIEW_BYTES,
        );
        assert!(!full.truncated);
        assert_eq!(full.total, 6);
        assert_eq!(full.shown, 6);
        assert!(full.preview_text.contains("Source: lsp (verified)"));
        assert!(full
            .preview_text
            .contains("Co-change partners (git heuristic"));
        assert!(full.preview_text.contains("config/billing.toml"));
        assert!(full.preview_text.contains("deploy/Dockerfile"));

        // 2. Budget sized just above Tier 1 + test section + 1 co-change partner:
        //    keeps ALL 3 verified callers and sheds tail co-change partners first!
        let tier1_only = format_impact_output(
            "charge",
            "src/billing.rs",
            4,
            IMPACT_DEFAULT_DEPTH,
            &ImpactSource::LspVerified,
            &entries,
            None,
            50,
            crate::results::DEFAULT_PREVIEW_BYTES,
        );
        let partial_budget = tier1_only.preview_text.len() + 260;
        let partial = format_impact_output(
            "charge",
            "src/billing.rs",
            4,
            IMPACT_DEFAULT_DEPTH,
            &ImpactSource::LspVerified,
            &entries,
            Some(&cochange),
            50,
            partial_budget,
        );
        assert!(partial.truncated);
        assert_eq!(partial.total, 6);
        // Every verified caller survives intact.
        assert!(partial.preview_text.contains("handle_req"));
        assert!(partial.preview_text.contains("process_job"));
        assert!(partial.preview_text.contains("test_charge"));
        assert!(!partial.preview_text.contains("more affected location"));
        // Tail co-change partners are shed with explicit disclosure.
        assert!(partial.preview_text.contains("config/billing.toml"));
        assert!(!partial.preview_text.contains("deploy/Dockerfile"));
        assert!(partial
            .preview_text
            .contains("co-change partners omitted due to preview budget)"));
        // Stored JSON still keeps all 6 items (3 verified + 3 heuristic).
        let items = partial.items_json.as_array().unwrap();
        assert_eq!(items.len(), 6);
        assert_eq!(items[0]["tier"], "verified");
        assert_eq!(items[3]["tier"], "heuristic");
        assert_eq!(items[3]["source"], "git_cochange");

        // 3. Budget equal to Tier 1 only: sheds ALL 3 co-change partners before shedding any verified caller!
        let shed_all_cochange = format_impact_output(
            "charge",
            "src/billing.rs",
            4,
            IMPACT_DEFAULT_DEPTH,
            &ImpactSource::LspVerified,
            &entries,
            Some(&cochange),
            50,
            tier1_only.preview_text.len() + 10,
        );
        assert!(shed_all_cochange.truncated);
        assert_eq!(shed_all_cochange.shown, 3);
        assert!(shed_all_cochange.preview_text.contains("handle_req"));
        assert!(shed_all_cochange.preview_text.contains("process_job"));
        assert!(shed_all_cochange.preview_text.contains("test_charge"));
        assert!(shed_all_cochange
            .preview_text
            .contains("... (3 co-change partners omitted due to preview budget)"));

        // 4. Budget smaller than Tier 1 itself: trims tail Tier 1 entries cleanly and marks truncated.
        let tiny = format_impact_output(
            "charge",
            "src/billing.rs",
            4,
            IMPACT_DEFAULT_DEPTH,
            &ImpactSource::LspVerified,
            &entries,
            Some(&cochange),
            50,
            tier1_only.preview_text.len().saturating_sub(80),
        );
        assert!(tiny.truncated);
        assert!(tiny.shown < 3);
        assert!(tiny
            .preview_text
            .contains("more affected location(s) not shown."));
        assert!(tiny
            .preview_text
            .contains("... (3 co-change partners omitted due to preview budget)"));
    }

    #[tokio::test]
    async fn impact_falls_back_to_treesitter_and_merges_git_cochange_with_exclusion() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = canonicalize_or_normalize(dir.path());
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::create_dir_all(cwd.join("tests")).unwrap();

        let git = |args: &[&str], date: Option<&str>| {
            let mut cmd = std::process::Command::new("git");
            cmd.args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "tag.gpgsign=false",
            ])
            .args(args)
            .current_dir(&cwd)
            .env("GIT_AUTHOR_NAME", "Rebar Test")
            .env("GIT_AUTHOR_EMAIL", "test@rebar.dev")
            .env("GIT_COMMITTER_NAME", "Rebar Test")
            .env("GIT_COMMITTER_EMAIL", "test@rebar.dev");
            if let Some(d) = date {
                cmd.env("GIT_AUTHOR_DATE", d).env("GIT_COMMITTER_DATE", d);
            }
            let out = cmd.output().expect("git command should run");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        git(&["init", "-b", "main"], None);

        // Java has no built-in LSP server in `detect_language`, guaranteeing deterministic
        // Tier 2 tree-sitter fallback regardless of developer machine PATH.
        let dates = [
            "2020-01-10T00:00:00Z",
            "2020-01-12T00:00:00Z",
            "2020-01-14T00:00:00Z",
            "2020-01-15T00:00:00Z",
        ];
        for (i, date) in dates.iter().enumerate() {
            std::fs::write(
                cwd.join("src/Calculator.java"),
                format!(
                    "public class Calculator {{\n  public static int computePrice(int x) {{ return x + {i}; }}\n}}\n"
                ),
            )
            .unwrap();
            std::fs::write(
                cwd.join("src/Checkout.java"),
                format!(
                    "public class Checkout {{\n  int runOrder() {{ return Calculator.computePrice({i}); }}\n}}\n"
                ),
            )
            .unwrap();
            std::fs::write(
                cwd.join("tests/CalculatorTest.java"),
                format!(
                    "public class CalculatorTest {{\n  void testPrice() {{ Calculator.computePrice({i}); }}\n}}\n"
                ),
            )
            .unwrap();
            // Non-static partner (config/schema) co-edited in every commit.
            std::fs::write(cwd.join("pricing.yaml"), format!("version: {i}\n")).unwrap();
            git(&["add", "."], None);
            git(&["commit", "-m", &format!("update {i}")], Some(date));
        }

        let manager = LspManager::new();
        let detailed = run_lsp_detailed_with_budget(
            &manager,
            &cwd,
            LspArgs {
                action: "impact".to_string(),
                file: Some("src/Calculator.java".to_string()),
                line: Some(2),
                column: None,
                symbol: Some("computePrice".to_string()),
                occurrence: None,
                query: None,
                limit: None,
                depth: None,
                cochange: None,
            },
            crate::results::DEFAULT_PREVIEW_BYTES,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let text = detailed.tool_result.plain_text();
        assert!(text.contains("depth <= 1:"), "text was:\n{text}");
        assert!(
            text.contains(
                "Source: tree-sitter (syntactic heuristic — verify dynamic/overloaded sites)"
            ),
            "text was:\n{text}"
        );
        assert!(text.contains("Fallback reason:"), "text was:\n{text}");
        assert!(
            text.contains("Scan disclosure: 3 files scanned"),
            "text was:\n{text}"
        );
        assert!(text.contains("src/Checkout.java:2:"), "text was:\n{text}");
        assert!(text.contains("runOrder"), "text was:\n{text}");
        assert!(
            text.contains("Affected test files:\n  tests/CalculatorTest.java"),
            "text was:\n{text}"
        );

        // Tier 3 co-change surfaces `pricing.yaml` while EXCLUDING static callers (`src/Checkout.java`, `tests/CalculatorTest.java`).
        assert!(
            text.contains("Co-change partners (git heuristic"),
            "text was:\n{text}"
        );
        let cochange_section = text
            .split("Co-change partners (git heuristic")
            .nth(1)
            .unwrap();
        assert!(cochange_section.contains("pricing.yaml (4/4 commits, 100% confidence)"));
        assert!(!cochange_section.contains("src/Checkout.java"));
        assert!(!cochange_section.contains("tests/CalculatorTest.java"));

        let (_, total, shown, truncated, _, items_val) = detailed.stored.unwrap();
        assert_eq!(total, 3);
        assert_eq!(shown, 3);
        assert!(!truncated);
        let items = items_val.as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["tier"], "heuristic");
        assert_eq!(items[0]["source"], "tree_sitter");
        assert_eq!(items[2]["tier"], "heuristic");
        assert_eq!(items[2]["source"], "git_cochange");
        assert_eq!(items[2]["path"], "pricing.yaml");

        // Passing `cochange: Some(false)` suppresses Tier 3 completely.
        let no_cochange = run_lsp_detailed_with_budget(
            &manager,
            &cwd,
            LspArgs {
                action: "impact".to_string(),
                file: Some("src/Calculator.java".to_string()),
                line: Some(2),
                column: None,
                symbol: Some("computePrice".to_string()),
                occurrence: None,
                query: None,
                limit: None,
                depth: None,
                cochange: Some(false),
            },
            crate::results::DEFAULT_PREVIEW_BYTES,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(!no_cochange
            .tool_result
            .plain_text()
            .contains("Co-change partners"));
        let (_, total_no_cc, _, _, _, _) = no_cochange.stored.unwrap();
        assert_eq!(total_no_cc, 2);
    }

    #[tokio::test]
    async fn format_locations_detailed_respects_preview_bytes_and_marks_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = canonicalize_or_normalize(dir.path());
        let file = cwd.join("src_big.ts");
        let mut content = String::new();
        let mut locations = Vec::new();
        let uri = path_to_url(&file).unwrap();
        for i in 0..20u32 {
            content.push_str(&format!(
                "export const callSite{i} = computeValueWithLongIdentifierName({i});\n"
            ));
            locations.push(Location {
                uri: uri.clone(),
                range: Range::new(Position::new(i, 0), Position::new(i, 10)),
            });
        }
        tokio::fs::write(&file, content).await.unwrap();

        let formatted = format_locations_detailed(&locations, &cwd, "reference", 50, 320).await;
        assert_eq!(formatted.total, 20);
        assert!(formatted.truncated);
        assert!(formatted.shown < 20 && formatted.shown >= 1);
        assert!(
            formatted.preview_text.len() <= 320,
            "preview exceeded byte cap: {} bytes\n{}",
            formatted.preview_text.len(),
            formatted.preview_text
        );
        assert!(formatted.preview_text.contains("more not shown."));
        assert_eq!(formatted.items_json.as_array().unwrap().len(), 20);
    }

    #[test]
    fn impact_next_offset_preserves_unshown_static_callers_and_surfaces_cochange_skip_note() {
        // D4 regression: 70 static callers + 2 co-change partners -> preview shows 50 static +
        // 2 co-change (shown=52), so `next_offset` MUST be Some(50), not 52 (which would skip
        // callers #51 and #52).
        let entries: Vec<ImpactEntry> = (1..=70u32)
            .map(|i| ImpactEntry {
                depth: 1,
                rel_path: format!("src/caller_{i:02}.rs"),
                line: i,
                column: 1,
                symbol: format!("call_{i:02}"),
                snippet: format!("target({i});"),
                is_test: false,
                via: "call_hierarchy".to_string(),
            })
            .collect();
        let cochange = crate::cochange::CoChangeReport {
            partners: vec![
                crate::cochange::CoChangePartner {
                    path: "schema.sql".to_string(),
                    together: 4,
                    target_commits: 4,
                    confidence: 1.0,
                },
                crate::cochange::CoChangePartner {
                    path: "docs.md".to_string(),
                    together: 3,
                    target_commits: 4,
                    confidence: 0.75,
                },
            ],
            target_commits: 4,
            commits_scanned: 10,
            bulk_commits_skipped: 0,
            note: None,
        };

        let formatted = format_impact_output(
            "target",
            "src/core.rs",
            1,
            1,
            &ImpactSource::LspVerified,
            &entries,
            Some(&cochange),
            50,
            16_384,
        );
        assert_eq!(formatted.total, 72);
        assert_eq!(formatted.shown, 52);
        assert!(formatted.truncated);
        assert_eq!(formatted.next_offset, Some(50));

        // Follow `next_offset` in ResultStore and verify item at offset 50 is caller_51.rs!
        let dir = tempfile::tempdir().unwrap();
        let store = crate::results::ResultStore::new(dir.path().to_path_buf());
        let meta = store
            .save_with_next_offset(
                "lsp",
                formatted.summary,
                formatted.total,
                formatted.shown,
                formatted.truncated,
                formatted.next_offset,
                &formatted.full_text,
                formatted.items_json,
            )
            .unwrap();
        let footer = crate::results::ResultStore::format_footer(&meta);
        assert!(footer.contains("offset=50, limit=20"), "{footer}");
        let page = store
            .query_json(&crate::results::ResultQueryArgs {
                id: Some(meta.id),
                query: None,
                regex: false,
                offset: meta.next_offset.unwrap(),
                limit: Some(2),
            })
            .unwrap();
        assert_eq!(page["items"][0]["path"], "src/caller_51.rs");
        assert_eq!(page["items"][1]["path"], "src/caller_52.rs");

        // N2: when co-change has a skip note and no partners, surface the note line honestly.
        let skipped_cc = crate::cochange::CoChangeReport {
            note: Some("Not a git repository; skipped co-change analysis.".to_string()),
            ..crate::cochange::CoChangeReport::default()
        };
        let with_note = format_impact_output(
            "target",
            "src/core.rs",
            1,
            1,
            &ImpactSource::LspVerified,
            &entries[..1],
            Some(&skipped_cc),
            50,
            12_288,
        );
        assert!(
            with_note
                .preview_text
                .contains("Co-change partners (git heuristic): skipped — Not a git repository"),
            "{}",
            with_note.preview_text
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rust_flycheck_wait_catches_async_rustc_diagnostics_and_flags_blocked_targets() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let cwd = canonicalize_or_normalize(dir.path());
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        let lib_rs = cwd.join("src/lib.rs");
        let main_rs = cwd.join("src/main.rs");
        std::fs::write(&lib_rs, "pub fn ok() {}\n").unwrap();
        std::fs::write(&main_rs, "fn main() { let s = String::new(); drop(s); }\n").unwrap();

        let lib_uri = path_to_url(&lib_rs).unwrap();
        let main_uri = path_to_url(&main_rs).unwrap();

        // Mock rust-analyzer: advertises pull diagnostics (returning [] for rustc-only errors),
        // and runs async $/progress rust-analyzer/flycheck/0 -> publishDiagnostics -> end on didSave.
        let mock_ra = cwd.join("mock-rust-analyzer");
        let script = format!(
            r#"#!/bin/sh
python3 -u -c '
import sys, json, time, threading

LIB_URI = {lib_uri:?}
MAIN_URI = {main_uri:?}
lock = threading.Lock()
docs = {{}}

def read_msg():
    cl = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line: return None
        if line in (b"\r\n", b"\n"): break
        if line.lower().startswith(b"content-length:"):
            cl = int(line.split(b":", 1)[1].strip())
    return json.loads(sys.stdin.buffer.read(cl)) if cl else None

def send(obj):
    b = json.dumps(obj).encode()
    with lock:
        sys.stdout.buffer.write(f"Content-Length: {{len(b)}}\r\n\r\n".encode() + b)
        sys.stdout.buffer.flush()

def run_flycheck(delay_begin, delay_end, hang=False):
    time.sleep(delay_begin)
    send({{"jsonrpc":"2.0","method":"$/progress","params":{{"token":"rust-analyzer/flycheck/0","value":{{"kind":"begin","title":"cargo check"}}}}}})
    if hang:
        return
    time.sleep(delay_end)
    lib_text = docs.get(LIB_URI, "")
    main_text = docs.get(MAIN_URI, "")
    if "BROKEN_LIB" in lib_text:
        send({{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":LIB_URI,"diagnostics":[{{"range":{{"start":{{"line":0,"character":0}},"end":{{"line":0,"character":5}}}},"severity":1,"source":"rustc","message":"expected item, found BROKEN_LIB"}}]}}}})
        # Cargo skips binary target when lib target fails, so rust-analyzer publishes [] for main.rs.
        send({{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":MAIN_URI,"diagnostics":[]}}}})
    elif "USE_AFTER_MOVE" in main_text:
        send({{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":LIB_URI,"diagnostics":[]}}}})
        send({{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":MAIN_URI,"diagnostics":[{{"range":{{"start":{{"line":0,"character":12}},"end":{{"line":0,"character":13}}}},"severity":1,"source":"rustc","code":"E0382","message":"borrow of moved value: s"}}]}}}})
    else:
        send({{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":LIB_URI,"diagnostics":[]}}}})
        send({{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":MAIN_URI,"diagnostics":[]}}}})
    send({{"jsonrpc":"2.0","method":"$/progress","params":{{"token":"rust-analyzer/flycheck/0","value":{{"kind":"end"}}}}}})

while True:
    m = read_msg()
    if m is None: break
    meth = m.get("method")
    if meth == "initialize":
        send({{"jsonrpc":"2.0","id":m["id"],"result":{{"capabilities":{{"textDocumentSync":{{"openClose":True,"change":1,"save":{{"includeText":True}}}},"diagnosticProvider":{{"interFileDependencies":True,"workspaceDiagnostics":False}}}}}}}})
    elif meth == "initialized":
        threading.Thread(target=run_flycheck, args=(0.05, 0.08), daemon=True).start()
    elif meth == "textDocument/didOpen":
        td = m["params"]["textDocument"]
        docs[td["uri"]] = td["text"]
    elif meth == "textDocument/didChange":
        uri = m["params"]["textDocument"]["uri"]
        docs[uri] = m["params"]["contentChanges"][-1]["text"]
    elif meth == "textDocument/didSave":
        uri = m["params"]["textDocument"]["uri"]
        if "text" in m["params"]:
            docs[uri] = m["params"]["text"]
        hang = "HANG_FLYCHECK" in docs.get(uri, "")
        threading.Thread(target=run_flycheck, args=(0.12, 0.18, hang), daemon=True).start()
    elif meth == "textDocument/diagnostic":
        # Pull diagnostics mimics rust-analyzer: empty for rustc-only errors!
        send({{"jsonrpc":"2.0","id":m["id"],"result":{{"kind":"full","items":[]}}}})
    elif meth == "shutdown":
        send({{"jsonrpc":"2.0","id":m["id"],"result":None}})
    elif meth == "exit":
        break
'
"#,
            lib_uri = lib_uri.as_str(),
            main_uri = main_uri.as_str(),
        );
        std::fs::write(&mock_ra, script).unwrap();
        let mut perms = std::fs::metadata(&mock_ra).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_ra, perms).unwrap();

        let manager = LspManager::new();
        let candidate = ServerCandidate {
            server_id: "rust-analyzer".to_string(),
            command: mock_ra,
            args: vec![],
            init_options: json!({}),
            settings: json!({}),
        };
        let key = (LanguageFamily::Rust.id().to_string(), cwd.clone());
        let client = manager
            .start_from_candidates(
                key,
                LanguageFamily::Rust,
                &[candidate],
                &cwd,
                &CancellationToken::new(),
            )
            .await
            .unwrap();

        // 1. Initial clean check waits for initial flycheck and reports 0 diagnostics.
        let before = client.progress_snapshot().await;
        let rev = client.diagnostics_revision().await;
        let (uri, ver, changed) = client
            .sync_file_from_disk(&main_rs, "rust", false)
            .await
            .unwrap();
        let rep0 = client
            .fetch_diagnostics(
                &uri,
                ver,
                rev,
                before,
                changed,
                None,
                &cwd,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(rep0.diagnostics.is_empty());
        assert!(rep0.incomplete_reason.is_none());
        assert!(rep0.workspace_blocking_errors.is_empty());

        // 2. Write a rustc-only use-after-move to disk and immediately fetch diagnostics:
        //    must wait for delayed flycheck (120ms begin + 180ms end) and catch the rustc error on FIRST call!
        std::fs::write(&main_rs, "fn main() { /* USE_AFTER_MOVE */ }\n").unwrap();
        let before1 = client.progress_snapshot().await;
        let rev1 = client.diagnostics_revision().await;
        let (uri1, ver1, changed1) = client
            .sync_file_from_disk(&main_rs, "rust", false)
            .await
            .unwrap();
        assert!(changed1);
        let rep1 = client
            .fetch_diagnostics(
                &uri1,
                ver1,
                rev1,
                before1,
                changed1,
                None,
                &cwd,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(rep1.diagnostics.len(), 1);
        assert!(rep1.diagnostics[0]
            .message
            .contains("borrow of moved value: s"));
        assert!(rep1.incomplete_reason.is_none());

        // 3. lsp_rename race: sync_file_from_disk runs BEFORE before_progress snapshot (so expect_new_run=false),
        //    yet pending_flycheck still forces wait_for_rust_flycheck to catch the cleared diagnostics!
        std::fs::write(&main_rs, "fn main() {}\n").unwrap();
        let (uri2, ver2, _) = client
            .sync_file_from_disk(&main_rs, "rust", false)
            .await
            .unwrap();
        let after_save_prog = client.progress_snapshot().await;
        let after_save_rev = client.diagnostics_revision().await;
        let rep2 = client
            .fetch_diagnostics(
                &uri2,
                ver2,
                after_save_rev,
                after_save_prog,
                false,
                None,
                &cwd,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(rep2.diagnostics.is_empty());
        assert!(rep2.incomplete_reason.is_none());

        // 4. Broken lib.rs blocks cargo from checking main.rs: main.rs publishes [] while lib.rs has 1 error.
        //    Must report workspace_blocking_errors naming src/lib.rs instead of silently clean!
        std::fs::write(&lib_rs, "BROKEN_LIB\n").unwrap();
        let before3 = client.progress_snapshot().await;
        let _ = client
            .sync_file_from_disk(&lib_rs, "rust", false)
            .await
            .unwrap();
        let rev3 = client.diagnostics_revision().await;
        let (uri3, ver3, _) = client
            .sync_file_from_disk(&main_rs, "rust", false)
            .await
            .unwrap();
        let rep3 = client
            .fetch_diagnostics(
                &uri3,
                ver3,
                rev3,
                before3,
                true,
                None,
                &cwd,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(rep3.diagnostics.is_empty());
        assert_eq!(
            rep3.workspace_blocking_errors,
            vec![("src/lib.rs".to_string(), 1)]
        );

        // 5. Timeout while flycheck is still active reports explicit incomplete reason (never "no issues").
        std::fs::write(&main_rs, "fn main() { /* HANG_FLYCHECK */ }\n").unwrap();
        let before4 = client.progress_snapshot().await;
        let _ = client
            .sync_file_from_disk(&main_rs, "rust", false)
            .await
            .unwrap();
        let reason = client
            .wait_for_rust_flycheck_with_timeouts(
                before4,
                true,
                Duration::from_millis(200),
                Duration::from_millis(350),
                Duration::from_millis(40),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            reason
                .as_deref()
                .is_some_and(|r| r.contains("still running") && r.contains("incomplete")),
            "expected incomplete timeout reason, got: {reason:?}"
        );

        manager.shutdown_all().await;
    }

    #[test]
    fn format_post_edit_diagnostics_keeps_partial_diagnostics_when_zero_fully_checked() {
        let diag = Diagnostic {
            range: Range::new(Position::new(3, 4), Position::new(3, 10)),
            severity: Some(DiagnosticSeverity::WARNING),
            source: Some("rust-analyzer".to_string()),
            message: "unused import".to_string(),
            ..Diagnostic::default()
        };
        let rendered = format_post_edit_diagnostics(
            0,
            &[("src/main.rs".to_string(), diag)],
            &[(
                "src/main.rs".to_string(),
                "not checked by rustc (blocked by compile errors in src/lib.rs: 1 error)"
                    .to_string(),
            )],
            &["rust-analyzer".to_string()],
        );
        assert!(rendered.contains("0 error(s), 1 warning(s) reported so far (0 fully checked)"));
        assert!(rendered.contains("src/main.rs:4:5 [warning] [rust-analyzer] unused import"));
        assert!(rendered
            .contains("not checked by rustc (blocked by compile errors in src/lib.rs: 1 error)"));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_effect_tsgo_native_tsrs_prefers_packaged_binary_over_node_wrapper() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let nm = dir.path().join("node_modules");
        let bin_dir = nm.join(".bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        // Dummy wrapper shim that should be bypassed when native artifact exists.
        let shim = bin_dir.join("effect-tsgo");
        std::fs::write(&shim, "#!/bin/sh\nexit 1\n").unwrap();
        let mut perms = std::fs::metadata(&shim).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&shim, perms).unwrap();

        let platform_pkg = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            "tsgo-darwin-arm64"
        } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            "tsgo-darwin-x64"
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            "tsgo-linux-x64"
        } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
            "tsgo-linux-arm64"
        } else {
            return;
        };

        // Simulate pnpm store symlink layout: node_modules/@effect/tsgo -> ../.pnpm/@effect+tsgo@0.67.1/node_modules/@effect/tsgo
        let pnpm_scope = nm.join(".pnpm/@effect+tsgo@0.67.1/node_modules/@effect");
        std::fs::create_dir_all(pnpm_scope.join("tsgo")).unwrap();
        let native_dir = pnpm_scope
            .join(platform_pkg)
            .join("artifacts/tsrs/0.21.0-ts7.1.0-beta");
        std::fs::create_dir_all(&native_dir).unwrap();
        let native_bin = native_dir.join("tsrs");
        std::fs::write(&native_bin, "#!/bin/sh\nexit 0\n").unwrap();
        let mut nperms = std::fs::metadata(&native_bin).unwrap().permissions();
        nperms.set_mode(0o755);
        std::fs::set_permissions(&native_bin, nperms).unwrap();

        std::fs::create_dir_all(nm.join("@effect")).unwrap();
        std::os::unix::fs::symlink(pnpm_scope.join("tsgo"), nm.join("@effect/tsgo")).unwrap();

        let ordered =
            discover_typescript_candidates_with_override(dir.path(), dir.path(), None).unwrap();
        assert_eq!(ordered[0].candidate.server_id, "effect-tsgo-tsrs");
        assert_eq!(
            canonicalize_or_normalize(&ordered[0].candidate.command),
            canonicalize_or_normalize(&native_bin)
        );
        assert_eq!(ordered[0].candidate.args, vec!["--lsp", "--stdio"]);

        // Explicit path override pointing to node_modules/.bin/effect-tsgo ALSO resolves native tsrs!
        let by_path = discover_typescript_candidates_with_override(
            dir.path(),
            dir.path(),
            Some(&shim.display().to_string()),
        )
        .unwrap();
        assert_eq!(by_path[0].candidate.server_id, "effect-tsgo-tsrs");
        assert_eq!(
            canonicalize_or_normalize(&by_path[0].candidate.command),
            canonicalize_or_normalize(&native_bin)
        );
        assert_eq!(by_path[0].candidate.args, vec!["--lsp", "--stdio"]);
    }

    #[test]
    fn monorepo_project_root_resolves_ts_pnpm_workspaces_and_cargo_workspaces() {
        // 1. pnpm monorepo with NO root tsconfig.json and per-package tsconfigs.
        let dir = tempfile::tempdir().unwrap();
        let cwd = canonicalize_or_normalize(dir.path());
        std::fs::write(
            cwd.join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\n  - apps/*\n",
        )
        .unwrap();
        let contracts_file = cwd.join("packages/contracts/src/pullRequest.ts");
        let server_file = cwd.join("apps/server/src/speech.ts");
        std::fs::create_dir_all(contracts_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(server_file.parent().unwrap()).unwrap();
        std::fs::write(cwd.join("packages/contracts/tsconfig.json"), "{}").unwrap();
        std::fs::write(cwd.join("apps/server/tsconfig.json"), "{}").unwrap();
        std::fs::write(&contracts_file, "export interface PullRequestCheck {}\n").unwrap();
        std::fs::write(&server_file, "export const x = 1;\n").unwrap();

        assert_eq!(
            find_project_root_for_family(LanguageFamily::TypeScript, &contracts_file, &cwd),
            cwd
        );
        assert_eq!(
            find_project_root_for_family(LanguageFamily::TypeScript, &server_file, &cwd),
            cwd
        );

        // 2. package.json workspaces monorepo.
        let dir2 = tempfile::tempdir().unwrap();
        let cwd2 = canonicalize_or_normalize(dir2.path());
        std::fs::write(
            cwd2.join("package.json"),
            r#"{"name":"mono","workspaces":["packages/*"]}"#,
        )
        .unwrap();
        let pkg_file = cwd2.join("packages/ui/src/index.ts");
        std::fs::create_dir_all(pkg_file.parent().unwrap()).unwrap();
        std::fs::write(cwd2.join("packages/ui/tsconfig.json"), "{}").unwrap();
        std::fs::write(&pkg_file, "export const y = 2;\n").unwrap();
        assert_eq!(
            find_project_root_for_family(LanguageFamily::TypeScript, &pkg_file, &cwd2),
            cwd2
        );

        // 3. Standalone subproject without monorepo root stays scoped to its package.
        let dir3 = tempfile::tempdir().unwrap();
        let cwd3 = canonicalize_or_normalize(dir3.path());
        let sub = cwd3.join("sub");
        let sub_file = sub.join("src/app.ts");
        std::fs::create_dir_all(sub_file.parent().unwrap()).unwrap();
        std::fs::write(sub.join("tsconfig.json"), "{}").unwrap();
        std::fs::write(&sub_file, "export const z = 3;\n").unwrap();
        assert_eq!(
            find_project_root_for_family(LanguageFamily::TypeScript, &sub_file, &cwd3),
            sub
        );

        // 4. Cargo workspace resolves member crate files to workspace root.
        let dir4 = tempfile::tempdir().unwrap();
        let cwd4 = canonicalize_or_normalize(dir4.path());
        std::fs::write(
            cwd4.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\"]\n",
        )
        .unwrap();
        let member_file = cwd4.join("crates/a/src/lib.rs");
        std::fs::create_dir_all(member_file.parent().unwrap()).unwrap();
        std::fs::write(
            cwd4.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(&member_file, "pub fn hi() {}\n").unwrap();
        assert_eq!(
            find_project_root_for_family(LanguageFamily::Rust, &member_file, &cwd4),
            cwd4
        );
    }

    #[test]
    fn classify_file_symbol_mentions_separates_code_jsx_templates_and_text_only() {
        let path = Path::new("sample.tsx");
        let src = "\
import { Widget } from './widget';
// Widget in comment
const label = \"Widget in string\";
const tmpl = `prefix ${Widget} suffix`;
const tmpl_txt = `just Widget text`;
export const el = <Widget>Widget</Widget>;
export const txtOnly = <div>Widget</div>;
";
        let (code_lines, text_lines) = classify_file_symbol_mentions(path, src, "Widget");
        assert_eq!(code_lines, vec![1, 4, 6]);
        assert_eq!(text_lines, vec![2, 3, 5, 7]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn coverage_guard_primes_ts_packages_retries_warns_and_refuses_partial_rename() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let cwd = canonicalize_or_normalize(dir.path());
        std::fs::write(
            cwd.join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\n",
        )
        .unwrap();

        let pkg_a = cwd.join("packages/a");
        let pkg_b = cwd.join("packages/b");
        let pkg_c = cwd.join("packages/c");
        let pkg_d = cwd.join("packages/d");
        for p in [&pkg_a, &pkg_b, &pkg_c, &pkg_d] {
            std::fs::create_dir_all(p.join("src")).unwrap();
            std::fs::write(p.join("tsconfig.json"), "{}").unwrap();
        }

        let def_file = pkg_a.join("src/def.ts");
        let consumer_file = pkg_b.join("src/consumer.ts");
        let missed_file = pkg_c.join("src/missed.ts");
        let doc_only_file = pkg_d.join("src/doc.ts");

        let def_src = "export interface SharedToken { id: string; }\n";
        let consumer_src = "import type { SharedToken } from '../../a/src/def';\nexport const t: SharedToken = { id: '1' };\n";
        let missed_src = "export const orphan: SharedToken = { id: '2' };\n";
        let doc_only_src = "// Mention of SharedToken only in a comment\nexport const ok = 1;\n";

        std::fs::write(&def_file, def_src).unwrap();
        std::fs::write(&consumer_file, consumer_src).unwrap();
        std::fs::write(&missed_file, missed_src).unwrap();
        std::fs::write(&doc_only_file, doc_only_src).unwrap();

        let def_uri = path_to_url(&def_file).unwrap();
        let consumer_uri = path_to_url(&consumer_file).unwrap();

        // Mock TS LSP: returns references/rename for pkg_a + pkg_b ONLY once pkg_b has been opened
        // via didOpen (simulating lazy tsrs/tsgo package loading!), and intentionally never returns
        // pkg_c/src/missed.ts (simulating an unindexed/excluded file that triggers the guard!).
        let mock_ts = cwd.join("mock-ts-lsp");
        let script = format!(
            r#"#!/bin/sh
python3 -u -c '
import sys, json

DEF_URI = {def_uri:?}
CONSUMER_URI = {consumer_uri:?}
opened = set()

def read_msg():
    cl = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line: return None
        if line in (b"\r\n", b"\n"): break
        if line.lower().startswith(b"content-length:"):
            cl = int(line.split(b":", 1)[1].strip())
    return json.loads(sys.stdin.buffer.read(cl)) if cl else None

def send(obj):
    b = json.dumps(obj).encode()
    sys.stdout.buffer.write(f"Content-Length: {{len(b)}}\r\n\r\n".encode() + b)
    sys.stdout.buffer.flush()

while True:
    m = read_msg()
    if m is None: break
    meth = m.get("method")
    if meth == "initialize":
        send({{"jsonrpc":"2.0","id":m["id"],"result":{{"capabilities":{{"referencesProvider":True,"renameProvider":True}}}}}})
    elif meth == "textDocument/didOpen":
        opened.add(m["params"]["textDocument"]["uri"])
    elif meth == "textDocument/references":
        locs = [{{"uri": DEF_URI, "range": {{"start": {{"line": 0, "character": 17}}, "end": {{"line": 0, "character": 28}}}}}}]
        if CONSUMER_URI in opened:
            locs.append({{"uri": CONSUMER_URI, "range": {{"start": {{"line": 0, "character": 14}}, "end": {{"line": 0, "character": 25}}}}}})
            locs.append({{"uri": CONSUMER_URI, "range": {{"start": {{"line": 1, "character": 16}}, "end": {{"line": 1, "character": 27}}}}}})
        send({{"jsonrpc":"2.0","id":m["id"],"result": locs}})
    elif meth == "textDocument/rename":
        new_name = m["params"]["newName"]
        changes = {{
            DEF_URI: [{{"range": {{"start": {{"line": 0, "character": 17}}, "end": {{"line": 0, "character": 28}}}}, "newText": new_name}}]
        }}
        if CONSUMER_URI in opened:
            changes[CONSUMER_URI] = [
                {{"range": {{"start": {{"line": 0, "character": 14}}, "end": {{"line": 0, "character": 25}}}}, "newText": new_name}},
                {{"range": {{"start": {{"line": 1, "character": 16}}, "end": {{"line": 1, "character": 27}}}}, "newText": new_name}},
            ]
        send({{"jsonrpc":"2.0","id":m["id"],"result": {{"changes": changes}}}})
    elif meth == "shutdown":
        send({{"jsonrpc":"2.0","id":m["id"],"result": None}})
    elif meth == "exit":
        break
    elif "id" in m:
        send({{"jsonrpc":"2.0","id":m["id"],"error":{{"code":-32601,"message":"Method not found"}}}})
'
"#,
            def_uri = def_uri.as_str(),
            consumer_uri = consumer_uri.as_str(),
        );
        std::fs::write(&mock_ts, script).unwrap();
        let mut perms = std::fs::metadata(&mock_ts).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_ts, perms).unwrap();

        let manager = LspManager::new();
        let candidate = ServerCandidate {
            server_id: "mock-tsrs".to_string(),
            command: mock_ts,
            args: vec![],
            init_options: json!({}),
            settings: json!({}),
        };
        let key = (LanguageFamily::TypeScript.id().to_string(), cwd.clone());
        let _client = manager
            .start_from_candidates(
                key,
                LanguageFamily::TypeScript,
                &[candidate],
                &cwd,
                &CancellationToken::new(),
            )
            .await
            .unwrap();

        // 1. `lsp references`: priming opens packages/b (so consumer.ts IS returned!),
        //    and coverage guard warns about packages/c/src/missed.ts (code) & packages/d/src/doc.ts (comment).
        let refs_res = run_lsp_detailed_with_budget(
            &manager,
            &cwd,
            LspArgs {
                action: "references".to_string(),
                file: Some("packages/a/src/def.ts".to_string()),
                line: Some(1),
                column: None,
                symbol: Some("SharedToken".to_string()),
                occurrence: None,
                query: None,
                limit: None,
                depth: None,
                cochange: None,
            },
            crate::results::DEFAULT_PREVIEW_BYTES,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let refs_text = refs_res.tool_result.plain_text();
        assert!(
            refs_text.contains("packages/b/src/consumer.ts"),
            "{refs_text}"
        );
        assert!(
            refs_text
                .contains("Coverage warning (references): 1 other TypeScript/JavaScript file(s)"),
            "{refs_text}"
        );
        assert!(
            refs_text.contains("packages/c/src/missed.ts (line 1)"),
            "{refs_text}"
        );
        assert!(
            refs_text.contains("packages/d/src/doc.ts (line 1)"),
            "{refs_text}"
        );

        // 2. `lsp impact`: ALSO includes packages/b and emits the coverage warning for packages/c.
        let impact_res = run_lsp_detailed_with_budget(
            &manager,
            &cwd,
            LspArgs {
                action: "impact".to_string(),
                file: Some("packages/a/src/def.ts".to_string()),
                line: Some(1),
                column: None,
                symbol: Some("SharedToken".to_string()),
                occurrence: None,
                query: None,
                limit: None,
                depth: Some(1),
                cochange: Some(false),
            },
            crate::results::DEFAULT_PREVIEW_BYTES,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let impact_text = impact_res.tool_result.plain_text();
        assert!(
            impact_text.contains("packages/b/src/consumer.ts"),
            "{impact_text}"
        );
        assert!(
            impact_text
                .contains("Coverage warning (impact): 1 other TypeScript/JavaScript file(s)"),
            "{impact_text}"
        );
        assert!(
            impact_text.contains("packages/c/src/missed.ts"),
            "{impact_text}"
        );

        // 3. `lsp_rename` preview: shows edits for a+b AND warns loudly about packages/c/src/missed.ts.
        let preview = run_lsp_rename_detailed(
            &manager,
            &cwd,
            LspRenameArgs {
                file: "packages/a/src/def.ts".to_string(),
                line: 1,
                symbol: "SharedToken".to_string(),
                new_name: "RenamedToken".to_string(),
                include_reexports: false,
                apply: false,
                diagnostics: false,
                force: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let preview_text = preview.tool_result.plain_text();
        assert!(
            preview_text.contains("packages/b/src/consumer.ts"),
            "{preview_text}"
        );
        assert!(
            preview_text.contains("Coverage warning (lsp_rename preview)"),
            "{preview_text}"
        );
        assert!(
            preview_text.contains("packages/c/src/missed.ts (line 1)"),
            "{preview_text}"
        );
        assert!(preview_text.contains("force: true"), "{preview_text}");

        // 4. `lsp_rename` apply: true WITHOUT force refuses and touches ZERO files on disk!
        let refusal = run_lsp_rename_detailed(
            &manager,
            &cwd,
            LspRenameArgs {
                file: "packages/a/src/def.ts".to_string(),
                line: 1,
                symbol: "SharedToken".to_string(),
                new_name: "RenamedToken".to_string(),
                include_reexports: false,
                apply: true,
                diagnostics: false,
                force: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        let refusal_msg = refusal.to_string();
        assert!(
            refusal_msg.contains("Refused to apply rename"),
            "{refusal_msg}"
        );
        assert!(
            refusal_msg.contains("packages/c/src/missed.ts"),
            "{refusal_msg}"
        );
        assert_eq!(std::fs::read_to_string(&def_file).unwrap(), def_src);
        assert_eq!(
            std::fs::read_to_string(&consumer_file).unwrap(),
            consumer_src
        );

        // 5. Removing missed.ts leaves only comment-only doc.ts -> apply: true succeeds WITHOUT force
        //    and appends the non-blocking comment/string note!
        std::fs::remove_file(&missed_file).unwrap();
        let applied_clean = run_lsp_rename_detailed(
            &manager,
            &cwd,
            LspRenameArgs {
                file: "packages/a/src/def.ts".to_string(),
                line: 1,
                symbol: "SharedToken".to_string(),
                new_name: "RenamedToken".to_string(),
                include_reexports: false,
                apply: true,
                diagnostics: false,
                force: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let applied_text = applied_clean.tool_result.plain_text();
        assert!(applied_text.contains("Applied rename:"), "{applied_text}");
        assert!(
            applied_text.contains("only in comments/strings"),
            "{applied_text}"
        );
        assert!(
            applied_text.contains("packages/d/src/doc.ts"),
            "{applied_text}"
        );
        assert!(std::fs::read_to_string(&def_file)
            .unwrap()
            .contains("RenamedToken"));
        assert!(std::fs::read_to_string(&consumer_file)
            .unwrap()
            .contains("RenamedToken"));

        // 6. Recreate missed.ts mentioning RenamedToken -> apply: true WITH force: true proceeds!
        std::fs::write(
            &missed_file,
            "export const orphan: RenamedToken = { id: '2' };\n",
        )
        .unwrap();
        let forced = run_lsp_rename_detailed(
            &manager,
            &cwd,
            LspRenameArgs {
                file: "packages/a/src/def.ts".to_string(),
                line: 1,
                symbol: "RenamedToken".to_string(),
                new_name: "FinalToken".to_string(),
                include_reexports: false,
                apply: true,
                diagnostics: false,
                force: true,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let forced_text = forced.tool_result.plain_text();
        assert!(forced_text.contains("Applied rename:"), "{forced_text}");
        assert!(
            forced_text.contains("packages/c/src/missed.ts"),
            "{forced_text}"
        );
        assert!(std::fs::read_to_string(&def_file)
            .unwrap()
            .contains("FinalToken"));
        assert!(std::fs::read_to_string(&consumer_file)
            .unwrap()
            .contains("FinalToken"));

        manager.shutdown_all().await;
    }

    #[test]
    fn infer_workspace_root_respects_git_worktree_monorepo_markers_and_fallbacks() {
        let base = tempfile::tempdir().unwrap();
        let base_canon = std::fs::canonicalize(base.path()).unwrap();

        // 1. Git repository (.git dir) wins over nested package.json.
        let git_repo = base_canon.join("git-repo");
        let git_file = git_repo.join("packages/app/src/index.ts");
        std::fs::create_dir_all(git_repo.join(".git")).unwrap();
        std::fs::create_dir_all(git_file.parent().unwrap()).unwrap();
        std::fs::write(git_repo.join("packages/app/package.json"), "{}").unwrap();
        std::fs::write(&git_file, "export const x = 1;\n").unwrap();
        assert_eq!(infer_workspace_root_for_path(&git_file), git_repo);

        // 2. Git worktree (.git file) stops cleanly at the worktree root.
        let wt_repo = base_canon.join("wt-repo");
        let wt_file = wt_repo.join("src/lib.rs");
        std::fs::create_dir_all(wt_file.parent().unwrap()).unwrap();
        std::fs::write(wt_repo.join(".git"), "gitdir: /tmp/fake\n").unwrap();
        std::fs::write(&wt_file, "pub fn hi() {}\n").unwrap();
        assert_eq!(infer_workspace_root_for_path(&wt_file), wt_repo);

        // 3. Non-git TS monorepo resolves to outermost pnpm-workspace.yaml root.
        let mono = base_canon.join("ts-mono");
        let mono_file = mono.join("packages/web/src/app.ts");
        std::fs::create_dir_all(mono_file.parent().unwrap()).unwrap();
        std::fs::write(
            mono.join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\n",
        )
        .unwrap();
        std::fs::write(mono.join("packages/web/package.json"), "{}").unwrap();
        std::fs::write(&mono_file, "export const y = 2;\n").unwrap();
        assert_eq!(infer_workspace_root_for_path(&mono_file), mono);

        // 4. Non-git Cargo workspace resolves to outermost [workspace] root.
        let cargo_ws = base_canon.join("cargo-ws");
        let cargo_file = cargo_ws.join("crates/core/src/lib.rs");
        std::fs::create_dir_all(cargo_file.parent().unwrap()).unwrap();
        std::fs::write(
            cargo_ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        std::fs::write(
            cargo_ws.join("crates/core/Cargo.toml"),
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(&cargo_file, "pub fn ok() {}\n").unwrap();
        assert_eq!(infer_workspace_root_for_path(&cargo_file), cargo_ws);

        // 5. Plain directory with no markers falls back to file's parent directory.
        let plain = base_canon.join("plain-dir");
        let plain_file = plain.join("script.py");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(&plain_file, "print(1)\n").unwrap();
        assert_eq!(infer_workspace_root_for_path(&plain_file), plain);
    }
}
