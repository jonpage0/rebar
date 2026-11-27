use std::fmt::Write as _;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::install::{
    format_install_report, format_uninstall_report, inspect_profiles, run_install, run_uninstall,
    DiscoveryRoots, InstallOptions, ProfileStatus, TargetFilter, UninstallOptions,
};
use crate::journal::{default_journal_dir, EditJournal, UndoArgs};
use crate::mcp::{schema_footprint, McpServer, SchemaFootprint};
use crate::stats::{
    clear_stats, default_stats_file_path, format_stats_report, parse_since_duration,
    summarize_stats, unix_timestamp_secs, CATALOG_TOOLS,
};
use crate::types::{RebarError, RebarResult};

/// Structural Rust reinforcement for AI coding agents: persistent eval, LSP navigation/impact/rename,
/// AST search/rewrite, snapshot-verified block edits, transactional undo, and usage stats.
#[derive(Parser, Debug)]
#[command(
    name = "rebar",
    version,
    about = "Standalone Rust MCP server and multi-harness installer for Antigravity, T3 Code, Claude Code, and Codex"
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
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// Install rebar into detected Antigravity, T3 Code, Claude Code, and Codex profiles.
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
    /// Uninstall rebar from detected Antigravity, T3 Code, Claude Code, and Codex profiles.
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
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct BinaryCheck {
    pub name: String,
    pub category: String,
    pub language: String,
    pub found: bool,
    pub path: Option<String>,
    pub hint: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub version: String,
    pub eval_runtimes: Vec<BinaryCheck>,
    pub language_servers: Vec<BinaryCheck>,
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
        name: "zls",
        category: "lsp",
        language: "Zig",
        hint: "Install zls matching your Zig toolchain (https://zigtools.org/zls)",
    },
];

fn probe_spec(spec: &CheckSpec) -> BinaryCheck {
    let found_path: Option<PathBuf> = which::which(spec.name).ok();
    BinaryCheck {
        name: spec.name.to_string(),
        category: spec.category.to_string(),
        language: spec.language.to_string(),
        found: found_path.is_some(),
        path: found_path.map(|p| p.display().to_string()),
        hint: spec.hint.to_string(),
    }
}

/// Inspect the host PATH and detected coding-agent profiles and return a structured [`DoctorReport`].
pub fn run_doctor() -> DoctorReport {
    let roots = DiscoveryRoots::from_env();
    DoctorReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        eval_runtimes: EVAL_CHECKS.iter().map(probe_spec).collect(),
        language_servers: LSP_CHECKS.iter().map(probe_spec).collect(),
        profiles: inspect_profiles(&roots),
        schema_footprint: schema_footprint(),
    }
}

/// Format a [`DoctorReport`] for human-readable terminal display.
pub fn format_doctor_report(report: &DoctorReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "rebar {} doctor", report.version);
    let _ = writeln!(out);

    let _ = writeln!(out, "Eval runtimes:");
    for check in &report.eval_runtimes {
        if let Some(ref path) = check.path {
            let _ = writeln!(
                out,
                "  [ok]      {:<28} ({}) -> {}",
                check.name, check.language, path
            );
        } else {
            let _ = writeln!(
                out,
                "  [missing] {:<28} ({}) — {}",
                check.name, check.language, check.hint
            );
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "Language servers:");
    for check in &report.language_servers {
        if let Some(ref path) = check.path {
            let _ = writeln!(
                out,
                "  [ok]      {:<28} ({}) -> {}",
                check.name, check.language, path
            );
        } else {
            let _ = writeln!(
                out,
                "  [missing] {:<28} ({}) — {}",
                check.name, check.language, check.hint
            );
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Coding-agent profiles (Antigravity / T3 Code / Claude Code / Codex):"
    );
    if report.profiles.is_empty() {
        let _ = writeln!(
            out,
            "  [none]    No Antigravity, T3 Code, Claude Code, or Codex profiles detected."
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
        Command::Doctor { json } => {
            let report = run_doctor();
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
            json,
        } => {
            let args = UndoArgs {
                tx_id,
                list,
                dry_run,
                force,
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
        assert_eq!(doctor_cli.command, Some(Command::Doctor { json: false }));

        let doctor_json = Cli::parse_from(["rebar", "doctor", "--json"]);
        assert_eq!(doctor_json.command, Some(Command::Doctor { json: true }));

        for (flag, expected) in [
            ("t3", TargetFilter::T3),
            ("claude", TargetFilter::Claude),
            ("codex", TargetFilter::Codex),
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
                    dry_run: true,
                    no_validate: false,
                    json: false,
                })
            );
        }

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
                "tsgo",
                "tsc",
                "typescript-language-server",
                "basedpyright-langserver",
                "pyright-langserver",
                "rust-analyzer",
                "gopls",
                "clangd",
                "zls",
            ]
        );

        let rendered = format_doctor_report(&report);
        assert!(rendered.contains("Eval runtimes:"));
        assert!(rendered.contains("Language servers:"));
        assert!(rendered.contains("MCP schema footprint"));
        assert!(rendered.contains("est. tokens"));
        assert!(rendered.contains("rust-analyzer"));
        assert!(rendered.contains("python3"));
        assert!(rendered.contains("bun"));
        assert!(rendered.contains("node"));

        assert_eq!(report.schema_footprint.tool_count, 10);
        assert!(report.schema_footprint.tools_list_bytes > 1000);
        assert!(report.schema_footprint.total_est_tokens > 250);

        let json_val = serde_json::to_value(&report).unwrap();
        assert_eq!(json_val["language_servers"].as_array().unwrap().len(), 9);
        assert_eq!(json_val["schema_footprint"]["tool_count"], 10);
    }
}
