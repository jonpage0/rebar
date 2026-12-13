use std::fmt::Write as _;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::config::{
    default_global_config_path, format_config_report, get_config_value, load_effective_config,
    reset_config, resolve_project_config_path, set_config_value, toggle_config_value, ConfigScope,
};
use crate::install::{
    format_install_report, format_uninstall_report, inspect_profiles, run_install, run_uninstall,
    DiscoveryRoots, InstallOptions, ProfileStatus, TargetFilter, UninstallOptions,
};
use crate::journal::{default_journal_dir, EditJournal, UndoArgs};
use crate::lsp::{
    lsp_probe_args_for_binary, lsp_probe_init_options_for_binary, probe_lsp_binary_sync,
    resolve_typescript_server_for_project, run_command_with_timeout_sync, ProbeOutcome,
    TypeScriptServerSelection, TS_SERVER_ENV_VAR,
};
use crate::mcp::{schema_footprint, McpServer, SchemaFootprint};
use crate::stats::{
    clear_stats, default_stats_file_path, format_stats_report, parse_since_duration,
    summarize_stats, unix_timestamp_secs, CATALOG_TOOLS,
};
use crate::types::{RebarError, RebarResult};
use crate::update::{format_update_report, run_update, HarnessRefresh, UpdateMode, UpdateOptions};

/// Structural Rust reinforcement for AI coding agents: persistent eval, LSP navigation/impact/rename,
/// AST search/rewrite, snapshot-verified block edits, transactional undo, and usage stats.
#[derive(Parser, Debug)]
#[command(
    name = "rebar",
    version,
    about = "Standalone Rust MCP server and multi-harness installer for Antigravity, Claude Code, Codex, and OpenCode"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum Command {
    /// Run the MCP stdio server (default when no subcommand is given).
    Serve,
    /// Check available language servers, eval runtimes, and detected coding-agent harnesses.
    Doctor {
        /// Check the selected language server and project root for a specific source file.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// Project directory for TypeScript selection, or root for a relative --file.
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// Install rebar into detected Antigravity, Claude Code, Codex, and OpenCode profiles.
    Install {
        /// Which harness targets to install into (default: auto-detect all installed harnesses).
        #[arg(long, value_enum, default_value_t = TargetFilter::Auto)]
        target: TargetFilter,
        /// Additional or explicit Antigravity config directory (repeatable, e.g. ~/.gemini/config or .agents).
        #[arg(long = "profile", value_name = "DIR")]
        profiles: Vec<PathBuf>,
        /// Symlink the current rebar binary instead of copying it (handy during local development).
        #[arg(long)]
        symlink: bool,
        /// Remove legacy `agy-devkit`/`agy-rebar` plugins, standalone MCP entries, and old rule symlinks.
        #[arg(long)]
        clean_legacy: bool,
        /// Compatibility alias. Session guidance is installed by default.
        #[arg(long, hide = true, conflicts_with = "no_rules")]
        with_rules: bool,
        /// Skip the selective session guidance and remove existing managed Rebar blocks.
        #[arg(long)]
        no_rules: bool,
        /// Skip installing the on-demand `rebar` skill (SKILL.md) into harness skill directories.
        #[arg(long)]
        no_skill: bool,
        /// Skip installing the embedded OpenCode server+TUI plugin (~/.config/opencode/plugins/rebar).
        #[arg(long)]
        no_opencode_plugin: bool,
        /// Show detected targets and planned actions without modifying any files.
        #[arg(long)]
        dry_run: bool,
        /// Skip running `agy plugin validate --strict` after installing Antigravity plugins.
        #[arg(long)]
        no_validate: bool,
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// Uninstall rebar from detected Antigravity, Claude Code, Codex, and OpenCode profiles.
    Uninstall {
        /// Which harness targets to uninstall from (default: auto-detect all installed harnesses).
        #[arg(long, value_enum, default_value_t = TargetFilter::Auto)]
        target: TargetFilter,
        /// Additional or explicit Antigravity config directory (repeatable).
        #[arg(long = "profile", value_name = "DIR")]
        profiles: Vec<PathBuf>,
        /// Show what would be removed without deleting any files.
        #[arg(long)]
        dry_run: bool,
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// Inspect personal tool usage statistics from the local usage ledger.
    Stats {
        /// Time window to summarize (e.g. 7d, 30d, 24h, 30m, 60s, or all).
        #[arg(long, default_value = "30d")]
        since: String,
        /// Always show the per-client breakdown table (auto-shown when multiple clients appear).
        #[arg(long)]
        by_client: bool,
        /// Delete the local usage ledger file.
        #[arg(long)]
        reset: bool,
        /// Override the ledger file path (defaults to REBAR_STATS_FILE or <data_local_dir>/rebar/usage.jsonl).
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// List, preview, or reverse persisted edit transactions for a workspace (offline crash recovery).
    Undo {
        /// Workspace directory (defaults to current working directory).
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
        /// Specific transaction ID to revert (e.g. tx_1). Defaults to the latest non-reverted transaction.
        #[arg(long, value_name = "TX_ID")]
        tx_id: Option<String>,
        /// List recorded transactions without modifying files.
        #[arg(long)]
        list: bool,
        /// Validate SHA-256 conflicts and preview planned reversal without modifying disk.
        #[arg(long)]
        dry_run: bool,
        /// Overwrite newer conflicting changes on disk.
        #[arg(long)]
        force: bool,
        /// Keep later edits on other lines of an in-place text change.
        #[arg(long, conflicts_with = "force")]
        preserve_edits: bool,
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// View or update Rebar configuration (e.g. OpenCode plugin diagnostics, guardrails, and context hooks).
    Config {
        #[command(subcommand)]
        action: Option<ConfigCommand>,
    },
    /// Download and install the latest (or pinned) Rebar release and refresh configured harnesses.
    Update {
        /// Target release version or tag (e.g. 0.5.0, v0.5.0, or latest).
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
        /// Check whether an update is available without modifying anything.
        #[arg(long)]
        check: bool,
        /// Reinstall even when the target version is already installed.
        #[arg(long)]
        force: bool,
        /// Replace only the rebar binary; skip running `<new-rebar> install`.
        #[arg(long)]
        binary_only: bool,
        /// Directory where the rebar binary should be written (defaults to the running executable's path).
        #[arg(long, value_name = "DIR")]
        bin_dir: Option<PathBuf>,
        /// Override GitHub repository slug (defaults to $REBAR_REPO or jonpage0/rebar).
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum ConfigCommand {
    /// Show resolved effective configuration (global + optional project override).
    Show {
        /// Optional project directory to include `.rebar/config.json` overrides from.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// Print the global (or project) config file path.
    Path {
        /// Print the project override config path for this directory instead of global.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
    },
    /// Read a single configuration setting by key or alias.
    Get {
        /// Setting key or alias (e.g. opencode.auto_diagnostics, diagnostics, guardrails-mode).
        key: String,
        /// Optional project directory to include `.rebar/config.json` overrides from.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// Update a single configuration setting.
    Set {
        /// Setting key or alias (e.g. opencode.auto_diagnostics, guardrails-mode, pin-tools).
        key: String,
        /// New value (bool, enum, integer, or comma-separated list for pin-tools).
        value: String,
        /// Write into `<DIR>/.rebar/config.json` instead of the user-global config file.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// Flip a boolean configuration setting.
    Toggle {
        /// Boolean setting key or alias (e.g. diagnostics, guardrails, context, enabled).
        key: String,
        /// Write into `<DIR>/.rebar/config.json` instead of the user-global config file.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// Reset global config to defaults (or remove a project override file with --project).
    Reset {
        /// Remove `<DIR>/.rebar/config.json` instead of resetting the global config file.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BinaryStatus {
    Ok,
    Broken,
    Missing,
}

#[derive(Debug, Clone, Serialize)]
pub struct BinaryCheck {
    pub name: String,
    pub category: String,
    pub language: String,
    pub status: BinaryStatus,
    pub found: bool,
    pub healthy: bool,
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub hint: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub version: String,
    pub eval_runtimes: Vec<BinaryCheck>,
    pub language_servers: Vec<BinaryCheck>,
    pub project_typescript_server: TypeScriptServerSelection,
    pub profiles: Vec<ProfileStatus>,
    pub schema_footprint: SchemaFootprint,
}

struct CheckSpec {
    name: &'static str,
    category: &'static str,
    language: &'static str,
    hint: &'static str,
}

const EVAL_CHECKS: &[CheckSpec] = &[
    CheckSpec {
        name: "python3",
        category: "eval",
        language: "Python",
        hint: "Install Python 3.9+ for persistent Python eval cells.",
    },
    CheckSpec {
        name: "bun",
        category: "eval",
        language: "JavaScript/TypeScript",
        hint: "Install Bun (https://bun.sh) for fast JS eval cells (or install node 20+).",
    },
    CheckSpec {
        name: "node",
        category: "eval",
        language: "JavaScript",
        hint: "Install Node.js 20+ as a fallback runtime for JS eval cells when bun is absent.",
    },
];

const LSP_CHECKS: &[CheckSpec] = &[
    CheckSpec {
        name: "tsrs",
        category: "lsp",
        language: "TypeScript/JavaScript",
        hint: "Install tsrs (https://github.com/oxc-project/tsrs) or project-local effect-tsgo",
    },
    CheckSpec {
        name: "tsgo",
        category: "lsp",
        language: "TypeScript/JavaScript",
        hint: "npm i -g @typescript/native-preview (native TypeScript 7 LSP)",
    },
    CheckSpec {
        name: "tsc",
        category: "lsp",
        language: "TypeScript/JavaScript",
        hint: "npm i -g typescript (TypeScript 7+ compiler/LSP)",
    },
    CheckSpec {
        name: "typescript-language-server",
        category: "lsp",
        language: "TypeScript/JavaScript",
        hint: "npm i -g typescript-language-server typescript",
    },
    CheckSpec {
        name: "basedpyright-langserver",
        category: "lsp",
        language: "Python",
        hint: "uv tool install basedpyright (or pip install basedpyright)",
    },
    CheckSpec {
        name: "pyright-langserver",
        category: "lsp",
        language: "Python",
        hint: "npm i -g pyright",
    },
    CheckSpec {
        name: "rust-analyzer",
        category: "lsp",
        language: "Rust",
        hint: "rustup component add rust-analyzer",
    },
    CheckSpec {
        name: "gopls",
        category: "lsp",
        language: "Go",
        hint: "go install golang.org/x/tools/gopls@latest",
    },
    CheckSpec {
        name: "clangd",
        category: "lsp",
        language: "C/C++",
        hint: "xcode-select --install (macOS) or install clangd via your package manager",
    },
    CheckSpec {
        name: "sourcekit-lsp",
        category: "lsp",
        language: "Swift",
        hint: crate::lsp::SWIFT_INSTALL_HINT,
    },
    CheckSpec {
        name: "zls",
        category: "lsp",
        language: "Zig",
        hint: "Install zls matching your Zig toolchain (https://zigtools.org/zls)",
    },
];

fn probe_eval_binary(path: &std::path::Path) -> ProbeOutcome {
    match run_command_with_timeout_sync(path, &["--version"], std::time::Duration::from_secs(3)) {
        Ok((status, stdout, stderr)) => {
            let text = if !stdout.trim().is_empty() {
                stdout
            } else {
                stderr
            };
            let first_line = text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(str::to_string);
            if status.success() {
                if let Some(ver) = first_line {
                    ProbeOutcome::Healthy { version: Some(ver) }
                } else {
                    ProbeOutcome::Broken {
                        reason: "exited 0 with empty --version output".to_string(),
                    }
                }
            } else {
                let code = status
                    .code()
                    .map_or_else(|| "signal".to_string(), |c| c.to_string());
                let detail = first_line.unwrap_or_default();
                ProbeOutcome::Broken {
                    reason: if detail.is_empty() {
                        format!("exited with status {code}")
                    } else {
                        format!("exited with status {code}: {detail}")
                    },
                }
            }
        }
        Err(err) => ProbeOutcome::Broken { reason: err },
    }
}

fn probe_spec_at_path(spec: &CheckSpec, found_path: Option<PathBuf>) -> BinaryCheck {
    let Some(path) = found_path else {
        return BinaryCheck {
            name: spec.name.to_string(),
            category: spec.category.to_string(),
            language: spec.language.to_string(),
            status: BinaryStatus::Missing,
            found: false,
            healthy: false,
            path: None,
            version: None,
            error: None,
            hint: spec.hint.to_string(),
        };
    };

    let outcome = if spec.category == "lsp" {
        let args = lsp_probe_args_for_binary(spec.name);
        let init_options = lsp_probe_init_options_for_binary(spec.name);
        probe_lsp_binary_sync(spec.name, &path, args, &init_options)
    } else {
        probe_eval_binary(&path)
    };

    match outcome {
        ProbeOutcome::Healthy { version } => BinaryCheck {
            name: spec.name.to_string(),
            category: spec.category.to_string(),
            language: spec.language.to_string(),
            status: BinaryStatus::Ok,
            found: true,
            healthy: true,
            path: Some(path.display().to_string()),
            version,
            error: None,
            hint: spec.hint.to_string(),
        },
        ProbeOutcome::Broken { reason } => BinaryCheck {
            name: spec.name.to_string(),
            category: spec.category.to_string(),
            language: spec.language.to_string(),
            status: BinaryStatus::Broken,
            found: true,
            healthy: false,
            path: Some(path.display().to_string()),
            version: None,
            error: Some(reason),
            hint: spec.hint.to_string(),
        },
    }
}

fn probe_spec(spec: &CheckSpec) -> BinaryCheck {
    let path = match spec.name {
        "sourcekit-lsp" => crate::lsp::sourcekit_lsp_path(),
        name => which::which(name).ok(),
    };
    probe_spec_at_path(spec, path)
}

fn probe_specs_parallel(specs: &[CheckSpec]) -> Vec<BinaryCheck> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = specs
            .iter()
            .map(|spec| scope.spawn(move || probe_spec(spec)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("doctor probe thread panicked"))
            .collect()
    })
}

/// Inspect the host PATH (actively probing detected binaries), TypeScript server selection for
/// `project_dir`, and detected coding-agent profiles, returning a structured [`DoctorReport`].
pub fn run_doctor_for_workspace(project_dir: Option<&std::path::Path>) -> DoctorReport {
    let roots = DiscoveryRoots::from_env();
    let cwd = project_dir
        .map(std::path::Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let ts_override = std::env::var(TS_SERVER_ENV_VAR).ok();
    let (eval_runtimes, language_servers, project_typescript_server) =
        std::thread::scope(|scope| {
            let eval_handle = scope.spawn(|| probe_specs_parallel(EVAL_CHECKS));
            let lsp_handle = scope.spawn(|| probe_specs_parallel(LSP_CHECKS));
            let ts_handle =
                scope.spawn(|| resolve_typescript_server_for_project(&cwd, ts_override.as_deref()));
            (
                eval_handle.join().expect("eval probe group panicked"),
                lsp_handle.join().expect("lsp probe group panicked"),
                ts_handle.join().expect("ts project resolution panicked"),
            )
        });
    DoctorReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        eval_runtimes,
        language_servers,
        project_typescript_server,
        profiles: inspect_profiles(&roots),
        schema_footprint: schema_footprint(),
    }
}

/// Inspect the host PATH (actively probing detected binaries) and detected coding-agent profiles
/// for the current working directory, returning a structured [`DoctorReport`].
pub fn run_doctor() -> DoctorReport {
    run_doctor_for_workspace(None)
}

fn format_binary_check(out: &mut String, check: &BinaryCheck) {
    match check.status {
        BinaryStatus::Ok => {
            let path = check.path.as_deref().unwrap_or("");
            if let Some(ref ver) = check.version {
                let _ = writeln!(
                    out,
                    "  [ok]      {:<28} ({}) -> {} ({})",
                    check.name, check.language, path, ver
                );
            } else {
                let _ = writeln!(
                    out,
                    "  [ok]      {:<28} ({}) -> {}",
                    check.name, check.language, path
                );
            }
        }
        BinaryStatus::Broken => {
            let path = check.path.as_deref().unwrap_or("");
            let err = check.error.as_deref().unwrap_or("probe failed");
            let _ = writeln!(
                out,
                "  [broken]  {:<28} ({}) -> {} — {} | Fix: {}",
                check.name, check.language, path, err, check.hint
            );
        }
        BinaryStatus::Missing => {
            let _ = writeln!(
                out,
                "  [missing] {:<28} ({}) — {}",
                check.name, check.language, check.hint
            );
        }
    }
}

/// Format a [`DoctorReport`] for human-readable terminal display.
pub fn format_doctor_report(report: &DoctorReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "rebar {} doctor", report.version);
    let _ = writeln!(out);

    let _ = writeln!(out, "Eval runtimes:");
    for check in &report.eval_runtimes {
        format_binary_check(&mut out, check);
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "Language servers:");
    for check in &report.language_servers {
        format_binary_check(&mut out, check);
    }

    let ts = &report.project_typescript_server;
    let _ = writeln!(out);
    let _ = writeln!(out, "TypeScript server selection ({}):", ts.project_dir);
    if let (Some(ref server), Some(ref path)) = (&ts.selected_server, &ts.selected_path) {
        if let Some(ref ver) = ts.selected_version {
            let _ = writeln!(out, "  [selected] {server} -> {path} ({ver})");
        } else {
            let _ = writeln!(out, "  [selected] {server} -> {path}");
        }
    } else {
        let _ = writeln!(out, "  [none]     No healthy TypeScript server available.");
    }
    let _ = writeln!(out, "  Reason:    {}", ts.reason);
    let env_display = ts
        .override_env
        .as_deref()
        .unwrap_or("(unset; default auto)");
    let _ = writeln!(out, "  Override:  {TS_SERVER_ENV_VAR}={env_display}");

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Coding-agent profiles (Antigravity / Claude Code / Codex / OpenCode):"
    );
    if report.profiles.is_empty() {
        let _ = writeln!(
            out,
            "  [none]    No Antigravity, Claude Code, Codex, or OpenCode profiles detected."
        );
    } else {
        for profile in &report.profiles {
            let status = if profile.plugin_installed {
                if profile.plugin_disabled_in_config {
                    "disabled"
                } else {
                    "installed"
                }
            } else {
                "not installed"
            };
            let mut notes = Vec::new();
            for legacy in &profile.legacy_plugins {
                notes.push(format!("legacy {legacy} plugin present"));
            }
            if profile.legacy_mcp_entry {
                notes.push("legacy MCP entry present".to_string());
            }
            if profile.legacy_agents_symlink.is_some() {
                notes.push("legacy AGENTS.md symlink present".to_string());
            }
            if profile.skill_installed {
                notes.push("skill installed".to_string());
            }
            if profile.rules_installed {
                notes.push("rules block installed".to_string());
            }
            if profile.opencode_plugin_installed {
                notes.push("opencode plugin installed".to_string());
            }
            if notes.is_empty() {
                let _ = writeln!(
                    out,
                    "  [{:<13}] {:<32} -> {}",
                    status, profile.label, profile.plugin_dir
                );
            } else {
                let _ = writeln!(
                    out,
                    "  [{:<13}] {:<32} -> {} ({})",
                    status,
                    profile.label,
                    profile.plugin_dir,
                    notes.join("; ")
                );
            }
        }
    }

    let sf = &report.schema_footprint;
    let _ = writeln!(out);
    let _ = writeln!(out, "MCP schema footprint (estimated tokens ≈ bytes / 4):");
    let _ = writeln!(
        out,
        "  tools/list ({} tools):    {:>7} B (~{} est. tokens)",
        sf.tool_count, sf.tools_list_bytes, sf.tools_list_est_tokens
    );
    let _ = writeln!(
        out,
        "  server instructions:     {:>7} B (~{} est. tokens)",
        sf.instructions_bytes, sf.instructions_est_tokens
    );
    let _ = writeln!(
        out,
        "  total startup overhead:  {:>7} B (~{} est. tokens)",
        sf.total_bytes, sf.total_est_tokens
    );

    out
}

/// Run an offline `rebar undo` command against a workspace's persisted [`EditJournal`].
pub fn run_cli_undo(
    workspace: Option<PathBuf>,
    args: &UndoArgs,
) -> RebarResult<(PathBuf, crate::journal::UndoOutcome)> {
    let raw_cwd = match workspace {
        Some(path) => path,
        None => std::env::current_dir()?,
    };
    let cwd = std::fs::canonicalize(&raw_cwd).map_err(|err| {
        RebarError::NotFound(format!(
            "Cannot open workspace '{}': {err}",
            raw_cwd.display()
        ))
    })?;
    if !cwd.is_dir() {
        return Err(RebarError::InvalidInput(format!(
            "Workspace '{}' is not a directory.",
            cwd.display()
        )));
    }
    let journal_dir = default_journal_dir(&cwd).ok_or_else(|| {
        RebarError::Unavailable(
            "Persisted edit journal is disabled (REBAR_JOURNAL=0) or unavailable.".to_string(),
        )
    })?;
    let journal = EditJournal::with_persistence(journal_dir)?;
    let outcome = journal.undo(&cwd, args)?;
    Ok((cwd, outcome))
}

/// CLI entrypoint called from `main()`.
pub async fn run() -> RebarResult<()> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            let server = McpServer::new();
            server.run_stdio().await
        }
        Command::Doctor {
            workspace,
            file,
            json,
        } => {
            if let Some(file) = file {
                let path = if file.is_absolute() {
                    file
                } else {
                    workspace
                        .clone()
                        .unwrap_or(std::env::current_dir()?)
                        .join(file)
                }
                .canonicalize()?;
                let root = match workspace {
                    Some(dir) => dir.canonicalize()?,
                    None => crate::lsp::infer_workspace_root_for_path(&path),
                };
                let manager = crate::lsp::LspManager::new();
                let answer = crate::lsp::status_for_file(
                    &manager,
                    &root,
                    &path.to_string_lossy(),
                    &tokio_util::sync::CancellationToken::new(),
                )
                .await;
                manager.shutdown_all().await;
                let result = answer?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&result.structured_content)?
                    );
                } else {
                    println!("{}", result.plain_text());
                }
                return Ok(());
            }
            let report = run_doctor_for_workspace(workspace.as_deref());
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_doctor_report(&report));
            }
            Ok(())
        }
        Command::Install {
            target,
            profiles,
            symlink,
            clean_legacy,
            with_rules: _,
            no_rules,
            no_skill,
            no_opencode_plugin,
            dry_run,
            no_validate,
            json,
        } => {
            let roots = DiscoveryRoots::from_env();
            let current_exe = std::env::current_exe()?;
            let report = run_install(
                &roots,
                &current_exe,
                &InstallOptions {
                    target,
                    profiles,
                    symlink,
                    clean_legacy,
                    with_rules: !no_rules,
                    with_skill: !no_skill,
                    opencode_plugin: !no_opencode_plugin,
                    dry_run,
                    validate: !no_validate,
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_install_report(&report));
            }
            Ok(())
        }
        Command::Uninstall {
            target,
            profiles,
            dry_run,
            json,
        } => {
            let roots = DiscoveryRoots::from_env();
            let report = run_uninstall(
                &roots,
                &UninstallOptions {
                    target,
                    profiles,
                    dry_run,
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_uninstall_report(&report));
            }
            Ok(())
        }
        Command::Stats {
            since,
            by_client,
            reset,
            file,
            json,
        } => {
            let ledger_path = file.or_else(default_stats_file_path).ok_or_else(|| {
                RebarError::Internal(
                    "Could not determine local usage ledger path; pass --file <PATH>.".to_string(),
                )
            })?;
            if reset {
                let removed = clear_stats(&ledger_path)?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "log_path": ledger_path.display().to_string(),
                            "removed": removed,
                        }))?
                    );
                } else if removed {
                    println!("Cleared usage ledger: {}", ledger_path.display());
                } else {
                    println!("No usage ledger found at {}", ledger_path.display());
                }
                return Ok(());
            }

            let since_secs = parse_since_duration(&since)?;
            let report = summarize_stats(
                &ledger_path,
                CATALOG_TOOLS,
                since_secs,
                unix_timestamp_secs(),
                &since,
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_stats_report(&report, by_client));
            }
            Ok(())
        }
        Command::Undo {
            workspace,
            tx_id,
            list,
            dry_run,
            force,
            preserve_edits,
            json,
        } => {
            let args = UndoArgs {
                tx_id,
                list,
                dry_run,
                force,
                preserve_edits,
            };
            let (cwd, outcome) = run_cli_undo(workspace, &args)?;
            if json {
                let restored: Vec<String> = outcome
                    .restored_paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                let deleted: Vec<String> = outcome
                    .deleted_paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "workspace": cwd.display().to_string(),
                        "tx_id": outcome.tx_id,
                        "summary": outcome.summary,
                        "dry_run": outcome.dry_run,
                        "restored_paths": restored,
                        "deleted_paths": deleted,
                        "text": outcome.text,
                    }))?
                );
            } else {
                println!("{}", outcome.text);
            }
            Ok(())
        }
        Command::Config { action } => {
            let global_path = default_global_config_path().ok_or_else(|| {
                RebarError::Internal(
                    "Could not determine global config path; set REBAR_CONFIG_PATH.".to_string(),
                )
            })?;
            let sub = action.unwrap_or(ConfigCommand::Show {
                project: None,
                json: false,
            });
            match sub {
                ConfigCommand::Show { project, json } => {
                    let report = load_effective_config(&global_path, project.as_deref())?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        print!("{}", format_config_report(&report));
                    }
                    Ok(())
                }
                ConfigCommand::Path { project } => {
                    let path = match project {
                        Some(dir) => resolve_project_config_path(&dir),
                        None => global_path,
                    };
                    println!("{}", path.display());
                    Ok(())
                }
                ConfigCommand::Get { key, project, json } => {
                    let report = load_effective_config(&global_path, project.as_deref())?;
                    let (canonical, value) = get_config_value(&report.config, &key)?;
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "key": canonical,
                                "value": value,
                            }))?
                        );
                    } else {
                        println!("{canonical} = {value}");
                    }
                    Ok(())
                }
                ConfigCommand::Set {
                    key,
                    value,
                    project,
                    json,
                } => {
                    let scope = match project {
                        Some(dir) => ConfigScope::Project(dir),
                        None => ConfigScope::Global,
                    };
                    let outcome = set_config_value(&global_path, &scope, &key, &value)?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&outcome)?);
                    } else {
                        println!(
                            "Updated {} ({}): {} -> {} ({})",
                            outcome.key,
                            outcome.scope,
                            outcome.previous,
                            outcome.value,
                            outcome.path
                        );
                    }
                    Ok(())
                }
                ConfigCommand::Toggle { key, project, json } => {
                    let scope = match project {
                        Some(dir) => ConfigScope::Project(dir),
                        None => ConfigScope::Global,
                    };
                    let outcome = toggle_config_value(&global_path, &scope, &key)?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&outcome)?);
                    } else {
                        println!(
                            "Toggled {} ({}): {} -> {} ({})",
                            outcome.key,
                            outcome.scope,
                            outcome.previous,
                            outcome.value,
                            outcome.path
                        );
                    }
                    Ok(())
                }
                ConfigCommand::Reset { project, json } => {
                    let scope = match project {
                        Some(dir) => ConfigScope::Project(dir),
                        None => ConfigScope::Global,
                    };
                    let (path, message) = reset_config(&global_path, &scope)?;
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "path": path,
                                "message": message,
                            }))?
                        );
                    } else {
                        println!("{message}: {path}");
                    }
                    Ok(())
                }
            }
        }
        Command::Update {
            version,
            check,
            force,
            binary_only,
            bin_dir,
            repo,
            json,
        } => {
            let mut opts = UpdateOptions {
                version,
                bin_dir,
                mode: if check {
                    UpdateMode::Check
                } else {
                    UpdateMode::Apply
                },
                force,
                harness_refresh: if binary_only {
                    HarnessRefresh::BinaryOnly
                } else {
                    HarnessRefresh::Refresh
                },
                json_install_output: json,
                ..UpdateOptions::default()
            };
            if let Some(repo) = repo {
                opts.repo = repo;
            }
            let report = run_update(&opts)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_update_report(&report));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_default_serve_doctor_install_uninstall_and_stats() {
        let default_cli = Cli::parse_from(["rebar"]);
        assert_eq!(default_cli.command, None);

        let serve_cli = Cli::parse_from(["rebar", "serve"]);
        assert_eq!(serve_cli.command, Some(Command::Serve));

        let doctor_cli = Cli::parse_from(["rebar", "doctor"]);
        assert_eq!(
            doctor_cli.command,
            Some(Command::Doctor {
                file: None,
                workspace: None,
                json: false,
            })
        );

        let doctor_json =
            Cli::parse_from(["rebar", "doctor", "--workspace", "/tmp/proj", "--json"]);
        assert_eq!(
            doctor_json.command,
            Some(Command::Doctor {
                file: None,
                workspace: Some(PathBuf::from("/tmp/proj")),
                json: true,
            })
        );

        for (flag, expected) in [
            ("antigravity", TargetFilter::Antigravity),
            ("claude", TargetFilter::Claude),
            ("codex", TargetFilter::Codex),
            ("opencode", TargetFilter::Opencode),
            ("all", TargetFilter::All),
        ] {
            let install_cli = Cli::parse_from([
                "rebar",
                "install",
                "--target",
                flag,
                "--clean-legacy",
                "--dry-run",
            ]);
            assert_eq!(
                install_cli.command,
                Some(Command::Install {
                    target: expected,
                    profiles: vec![],
                    symlink: false,
                    clean_legacy: true,
                    with_rules: false,
                    no_rules: false,
                    no_skill: false,
                    no_opencode_plugin: false,
                    dry_run: true,
                    no_validate: false,
                    json: false,
                })
            );
        }

        let no_rules_cli = Cli::parse_from([
            "rebar",
            "install",
            "--no-rules",
            "--no-skill",
            "--no-opencode-plugin",
        ]);
        assert_eq!(
            no_rules_cli.command,
            Some(Command::Install {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: false,
                with_rules: false,
                no_rules: true,
                no_skill: true,
                no_opencode_plugin: true,
                dry_run: false,
                no_validate: false,
                json: false,
            })
        );

        let with_rules_cli = Cli::parse_from(["rebar", "install", "--with-rules"]);
        assert_eq!(
            with_rules_cli.command,
            Some(Command::Install {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: false,
                with_rules: true,
                no_rules: false,
                no_skill: false,
                no_opencode_plugin: false,
                dry_run: false,
                no_validate: false,
                json: false,
            })
        );

        let config_toggle = Cli::parse_from(["rebar", "config", "toggle", "diagnostics"]);
        assert_eq!(
            config_toggle.command,
            Some(Command::Config {
                action: Some(ConfigCommand::Toggle {
                    key: "diagnostics".to_string(),
                    project: None,
                    json: false,
                }),
            })
        );

        let config_set = Cli::parse_from([
            "rebar",
            "config",
            "set",
            "guardrails-mode",
            "block",
            "--project",
            "/tmp/repo",
            "--json",
        ]);
        assert_eq!(
            config_set.command,
            Some(Command::Config {
                action: Some(ConfigCommand::Set {
                    key: "guardrails-mode".to_string(),
                    value: "block".to_string(),
                    project: Some(PathBuf::from("/tmp/repo")),
                    json: true,
                }),
            })
        );

        let uninstall_cli = Cli::parse_from(["rebar", "uninstall", "--dry-run"]);
        assert_eq!(
            uninstall_cli.command,
            Some(Command::Uninstall {
                target: TargetFilter::Auto,
                profiles: vec![],
                dry_run: true,
                json: false,
            })
        );

        let stats_default = Cli::parse_from(["rebar", "stats"]);
        assert_eq!(
            stats_default.command,
            Some(Command::Stats {
                since: "30d".to_string(),
                by_client: false,
                reset: false,
                file: None,
                json: false,
            })
        );

        let stats_flags = Cli::parse_from([
            "rebar",
            "stats",
            "--since",
            "7d",
            "--by-client",
            "--json",
            "--file",
            "/tmp/usage.jsonl",
        ]);
        assert_eq!(
            stats_flags.command,
            Some(Command::Stats {
                since: "7d".to_string(),
                by_client: true,
                reset: false,
                file: Some(PathBuf::from("/tmp/usage.jsonl")),
                json: true,
            })
        );

        let undo_cli = Cli::parse_from([
            "rebar",
            "undo",
            "--workspace",
            "/tmp/repo",
            "--tx-id",
            "tx_3",
            "--dry-run",
            "--force",
            "--json",
        ]);
        assert_eq!(
            undo_cli.command,
            Some(Command::Undo {
                workspace: Some(PathBuf::from("/tmp/repo")),
                tx_id: Some("tx_3".to_string()),
                list: false,
                dry_run: true,
                force: true,
                preserve_edits: false,
                json: true,
            })
        );

        let update_default = Cli::parse_from(["rebar", "update"]);
        assert_eq!(
            update_default.command,
            Some(Command::Update {
                version: None,
                check: false,
                force: false,
                binary_only: false,
                bin_dir: None,
                repo: None,
                json: false,
            })
        );

        let update_flags = Cli::parse_from([
            "rebar",
            "update",
            "--version",
            "v0.5.0",
            "--check",
            "--force",
            "--binary-only",
            "--bin-dir",
            "/tmp/bin",
            "--repo",
            "owner/rebar",
            "--json",
        ]);
        assert_eq!(
            update_flags.command,
            Some(Command::Update {
                version: Some("v0.5.0".to_string()),
                check: true,
                force: true,
                binary_only: true,
                bin_dir: Some(PathBuf::from("/tmp/bin")),
                repo: Some("owner/rebar".to_string()),
                json: true,
            })
        );
    }

    #[test]
    fn doctor_checks_all_required_binaries_and_formats() {
        let report = run_doctor();

        let eval_names: Vec<&str> = report
            .eval_runtimes
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(eval_names, vec!["python3", "bun", "node"]);

        let lsp_names: Vec<&str> = report
            .language_servers
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(
            lsp_names,
            vec![
                "tsrs",
                "tsgo",
                "tsc",
                "typescript-language-server",
                "basedpyright-langserver",
                "pyright-langserver",
                "rust-analyzer",
                "gopls",
                "clangd",
                "sourcekit-lsp",
                "zls",
            ]
        );

        let rendered = format_doctor_report(&report);
        assert!(rendered.contains("Eval runtimes:"));
        assert!(rendered.contains("Language servers:"));
        assert!(rendered.contains("TypeScript server selection"));
        assert!(rendered.contains("REBAR_TS_SERVER="));
        assert!(rendered.contains("MCP schema footprint"));
        assert!(rendered.contains("est. tokens"));
        assert!(rendered.contains("rust-analyzer"));
        assert!(rendered.contains("python3"));
        assert!(rendered.contains("bun"));
        assert!(rendered.contains("node"));

        assert_eq!(report.schema_footprint.tool_count, CATALOG_TOOLS.len());
        assert!(report.schema_footprint.tools_list_bytes > 1000);
        assert!(report.schema_footprint.total_est_tokens > 250);

        let json_val = serde_json::to_value(&report).unwrap();
        assert_eq!(
            json_val["language_servers"].as_array().unwrap().len(),
            LSP_CHECKS.len()
        );
        assert_eq!(
            json_val["schema_footprint"]["tool_count"],
            CATALOG_TOOLS.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_reports_broken_rust_analyzer_shim_with_fix_hint() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fake_ra = dir.path().join("rust-analyzer");
        std::fs::write(
            &fake_ra,
            "#!/bin/sh\necho \"error: Unknown binary 'rust-analyzer' in official toolchain 'stable-aarch64-apple-darwin'\" >&2\nexit 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_ra).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_ra, perms).unwrap();

        let ra_spec = LSP_CHECKS
            .iter()
            .find(|s| s.name == "rust-analyzer")
            .expect("rust-analyzer spec exists");
        let check = probe_spec_at_path(ra_spec, Some(fake_ra));
        assert_eq!(check.status, BinaryStatus::Broken);
        assert!(check.found);
        assert!(!check.healthy);
        let err = check.error.as_deref().unwrap_or("");
        assert!(err.contains("Unknown binary 'rust-analyzer'"), "err: {err}");
        assert_eq!(check.hint, "rustup component add rust-analyzer");

        let report = DoctorReport {
            version: "0.4.0".to_string(),
            eval_runtimes: vec![],
            language_servers: vec![check],
            project_typescript_server: TypeScriptServerSelection {
                project_dir: dir.path().display().to_string(),
                override_env: None,
                selected_server: None,
                selected_path: None,
                selected_version: None,
                reason: "none".to_string(),
                candidates_checked: vec![],
            },
            profiles: vec![],
            schema_footprint: schema_footprint(),
        };
        let rendered = format_doctor_report(&report);
        assert!(rendered.contains("[broken]"), "rendered:\n{rendered}");
        assert!(
            rendered.contains("Unknown binary 'rust-analyzer'"),
            "rendered:\n{rendered}"
        );
        assert!(
            rendered.contains("Fix: rustup component add rust-analyzer"),
            "rendered:\n{rendered}"
        );
    }
}
