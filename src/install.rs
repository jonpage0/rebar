use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command as StdCommand;

use clap::ValueEnum;
use serde::Serialize;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::types::{RebarError, RebarResult};

pub const PLUGIN_NAME: &str = "rebar";
pub const LEGACY_PLUGIN_NAMES: &[&str] = &["agy-rebar", "agy-devkit"];
pub const RULES_BLOCK_START: &str = "<!-- rebar:rules:start -->";
pub const RULES_BLOCK_END: &str = "<!-- rebar:rules:end -->";

const EMBEDDED_PLUGIN_JSON: &str = include_str!("../packaging/plugin.json");
const EMBEDDED_MCP_CONFIG_JSON: &str = include_str!("../packaging/mcp_config.json");
const EMBEDDED_LAUNCH_SH: &str = include_str!("../packaging/bin/launch.sh");
const EMBEDDED_RULES_MD: &str = include_str!("../rules/rebar.md");
const CLAUDE_TOOL_HINT: &str =
    "If a chosen Rebar tool is deferred, `ToolSearch` can load it on demand. No preload is needed.";
const EMBEDDED_SKILL_MD: &str = include_str!("../skills/rebar/SKILL.md");
const EMBEDDED_README_MD: &str = include_str!("../packaging/README.md");
const EMBEDDED_LOGO_SVG: &str = include_str!("../packaging/assets/logo.svg");
const EMBEDDED_OPENCODE_SHARED_JS: &str = include_str!("../packaging/opencode/shared.js");
const EMBEDDED_OPENCODE_SERVER_JS: &str = include_str!("../packaging/opencode/server.js");
const EMBEDDED_OPENCODE_TUI_JS: &str = include_str!("../packaging/opencode/tui.js");
#[cfg(windows)]
const BINARY_FILENAME: &str = "rebar.exe";
#[cfg(not(windows))]
const BINARY_FILENAME: &str = "rebar";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetFilter {
    /// Auto-detect installed Antigravity, Claude Code, Codex, and OpenCode profiles.
    Auto,
    /// Target Antigravity, Claude Code, Codex, and OpenCode (initializing missing defaults).
    All,
    /// Target only Antigravity profiles (~/.gemini/config and any detected embedded Antigravity profiles).
    Antigravity,
    /// Target only Claude Code (~/.claude.json and detected ~/.claude-*/.claude.json profiles).
    Claude,
    /// Target only OpenAI Codex CLI (~/.codex/config.toml).
    Codex,
    /// Target only OpenCode (~/.config/opencode/opencode.json).
    Opencode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetKind {
    Antigravity,
    Claude,
    Codex,
    Opencode,
    Custom,
}

impl TargetKind {
    pub fn is_antigravity_plugin(self) -> bool {
        matches!(self, Self::Antigravity | Self::Custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstallTarget {
    pub kind: TargetKind,
    pub label: String,
    /// For Antigravity/Custom: the `config` directory. For Claude/Codex/OpenCode: the parent dir of the config file.
    pub config_dir: PathBuf,
    /// For Antigravity/Custom: `config/plugins/rebar`. For Claude/Codex/OpenCode: the config file (`~/.claude.json`, `config.toml`, or `opencode.json`).
    pub plugin_dir: PathBuf,
    /// Managed session-start guidance in the profile's instruction file.
    /// Omitted when the user opts out with `--no-rules`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules_path: Option<PathBuf>,
    /// On-demand `skills/rebar/SKILL.md` playbook path (inside `plugins/rebar/` for Antigravity,
    /// or `<harness-dir>/skills/rebar/SKILL.md` for Claude Code, Codex, and OpenCode).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct DiscoveryRoots {
    pub home_dir: Option<PathBuf>,
    pub gemini_home: Option<PathBuf>,
    pub t3_userdata: Option<PathBuf>,
    pub claude_config_dir: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub opencode_config_dir: Option<PathBuf>,
    pub user_bin_dir: Option<PathBuf>,
}

impl DiscoveryRoots {
    pub fn from_env() -> Self {
        let home_dir = dirs::home_dir();
        let gemini_home = std::env::var_os("GEMINI_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home_dir.as_ref().map(|h| h.join(".gemini")));
        let t3_userdata = std::env::var_os("T3_USERDATA_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home_dir.as_ref().map(|h| h.join(".t3").join("userdata")));
        let claude_config_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let codex_home = std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home_dir.as_ref().map(|h| h.join(".codex")));
        let opencode_config_dir = std::env::var_os("OPENCODE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| default_opencode_config_dir(home_dir.as_deref()));
        let user_bin_dir = std::env::var_os("REBAR_BIN_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| default_user_bin_dir(home_dir.as_deref()));
        Self {
            home_dir,
            gemini_home,
            t3_userdata,
            claude_config_dir,
            codex_home,
            opencode_config_dir,
            user_bin_dir,
        }
    }
}

fn default_opencode_config_dir(home: Option<&Path>) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        dirs::config_dir()
            .map(|d| d.join("opencode"))
            .or_else(|| home.map(|h| h.join(".config").join("opencode")))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(|d| PathBuf::from(d).join("opencode"))
            .or_else(|| home.map(|h| h.join(".config").join("opencode")))
    }
}

fn default_user_bin_dir(home: Option<&Path>) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        dirs::data_local_dir()
            .map(|d| d.join(PLUGIN_NAME).join("bin"))
            .or_else(|| home.map(|h| h.join(".local").join("bin")))
    }
    #[cfg(not(windows))]
    {
        home.map(|h| h.join(".local").join("bin"))
    }
}

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub target: TargetFilter,
    pub profiles: Vec<PathBuf>,
    pub symlink: bool,
    pub clean_legacy: bool,
    pub with_rules: bool,
    pub with_skill: bool,
    pub opencode_plugin: bool,
    pub dry_run: bool,
    pub validate: bool,
}

#[derive(Debug, Clone)]
pub struct UninstallOptions {
    pub target: TargetFilter,
    pub profiles: Vec<PathBuf>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileStatus {
    pub kind: TargetKind,
    pub label: String,
    pub config_dir: String,
    pub plugin_dir: String,
    pub plugin_installed: bool,
    pub plugin_disabled_in_config: bool,
    pub legacy_plugins: Vec<String>,
    pub legacy_mcp_entry: bool,
    pub legacy_agents_symlink: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules_path: Option<String>,
    pub rules_installed: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub skill_installed: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub opencode_plugin_installed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TargetInstallOutcome {
    pub kind: TargetKind,
    pub label: String,
    pub config_dir: String,
    pub plugin_dir: String,
    pub action: String,
    pub binary_mode: String,
    pub validated: Option<bool>,
    pub cleaned_legacy_plugins: Vec<String>,
    pub cleaned_legacy_mcp: bool,
    pub cleaned_legacy_agents_symlink: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules_action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opencode_plugin_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opencode_plugin_action: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallReport {
    pub version: String,
    pub source_binary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_binary: Option<String>,
    pub dry_run: bool,
    pub targets: Vec<TargetInstallOutcome>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TargetUninstallOutcome {
    pub kind: TargetKind,
    pub label: String,
    pub plugin_dir: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules_action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opencode_plugin_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opencode_plugin_action: Option<String>,
}
#[derive(Debug, Clone, Serialize)]
pub struct UninstallReport {
    pub dry_run: bool,
    pub targets: Vec<TargetUninstallOutcome>,
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn dedup_key(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| normalize_lexical(path))
}

fn short_profile_id(name: &str) -> &str {
    let end = name
        .char_indices()
        .nth(8)
        .map(|(idx, _)| idx)
        .unwrap_or(name.len());
    &name[..end]
}

fn is_t3_antigravity_profile(dir: &Path) -> bool {
    dir.join("config").is_dir()
        || dir.join("antigravity-acp").is_dir()
        || dir.join("antigravity-cli").is_dir()
}

/// Discover Antigravity, Claude Code, Codex, and OpenCode configuration targets.
pub fn discover_targets(
    roots: &DiscoveryRoots,
    filter: TargetFilter,
    custom_profiles: &[PathBuf],
) -> Vec<InstallTarget> {
    let mut targets = Vec::new();
    let mut seen = BTreeSet::new();

    let mut push_unique = |kind: TargetKind,
                           label: String,
                           config_dir: PathBuf,
                           plugin_dir: PathBuf,
                           rules_path: Option<PathBuf>| {
        let key = (kind.is_antigravity_plugin(), dedup_key(&plugin_dir));
        if seen.insert(key) {
            let skill_path = if kind.is_antigravity_plugin() {
                Some(plugin_dir.join("skills").join(PLUGIN_NAME).join("SKILL.md"))
            } else {
                rules_path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(|dir| dir.join("skills").join(PLUGIN_NAME).join("SKILL.md"))
            };
            targets.push(InstallTarget {
                kind,
                label,
                config_dir,
                plugin_dir,
                rules_path,
                skill_path,
            });
        }
    };

    // Custom Antigravity config profiles always apply first when explicitly requested.
    for profile in custom_profiles {
        let resolved = if profile.is_absolute() {
            profile.clone()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(profile))
                .unwrap_or_else(|_| profile.clone())
        };
        let label = format!("custom ({})", resolved.display());
        let plugin_dir = resolved.join("plugins").join(PLUGIN_NAME);
        push_unique(TargetKind::Custom, label, resolved, plugin_dir, None);
    }

    // If the user explicitly passed `--profile` with default `--target auto`,
    // respect only the requested profiles instead of also mutating global profiles.
    if !custom_profiles.is_empty() && filter == TargetFilter::Auto {
        return targets;
    }

    let include_antigravity = matches!(
        filter,
        TargetFilter::Auto | TargetFilter::All | TargetFilter::Antigravity
    );
    let include_claude = matches!(
        filter,
        TargetFilter::Auto | TargetFilter::All | TargetFilter::Claude
    );
    let include_codex = matches!(
        filter,
        TargetFilter::Auto | TargetFilter::All | TargetFilter::Codex
    );
    let include_opencode = matches!(
        filter,
        TargetFilter::Auto | TargetFilter::All | TargetFilter::Opencode
    );
    if include_antigravity {
        if let Some(ref gemini_home) = roots.gemini_home {
            let config_dir = gemini_home.join("config");
            let detected = gemini_home.is_dir() || config_dir.is_dir();
            if detected || filter != TargetFilter::Auto {
                let plugin_dir = config_dir.join("plugins").join(PLUGIN_NAME);
                push_unique(
                    TargetKind::Antigravity,
                    "antigravity (~/.gemini/config)".to_string(),
                    config_dir,
                    plugin_dir,
                    None,
                );
            }
        }

        // Also auto-discover sandboxed Antigravity provider profiles (e.g. ~/.t3/userdata/providers/antigravity/*).
        if let Some(ref t3_userdata) = roots.t3_userdata {
            let providers_dir = t3_userdata.join("providers").join("antigravity");
            if let Ok(entries) = fs::read_dir(&providers_dir) {
                let mut profile_dirs: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.is_dir() && is_t3_antigravity_profile(p))
                    .collect();
                profile_dirs.sort();

                for profile_dir in profile_dirs {
                    let name = profile_dir
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("profile");
                    let label = format!("antigravity ({})", short_profile_id(name));
                    let config_dir = profile_dir.join("config");
                    let plugin_dir = config_dir.join("plugins").join(PLUGIN_NAME);
                    push_unique(TargetKind::Antigravity, label, config_dir, plugin_dir, None);
                }
            }
        }
    }

    if include_claude {
        if let Some(ref claude_dir) = roots.claude_config_dir {
            let claude_json = claude_dir.join(".claude.json");
            let detected = claude_dir.is_dir() || claude_json.is_file();
            if detected || filter != TargetFilter::Auto {
                let rules_path = claude_dir.join("CLAUDE.md");
                push_unique(
                    TargetKind::Claude,
                    format!("claude-code ({})", claude_dir.display()),
                    claude_dir.clone(),
                    claude_json,
                    Some(rules_path),
                );
            }
        } else if let Some(ref home) = roots.home_dir {
            let default_json = home.join(".claude.json");
            let default_dir = home.join(".claude");
            let detected = default_json.is_file() || default_dir.is_dir();
            if detected || filter != TargetFilter::Auto {
                let rules_path = default_dir.join("CLAUDE.md");
                push_unique(
                    TargetKind::Claude,
                    "claude-code (~/.claude.json)".to_string(),
                    home.clone(),
                    default_json,
                    Some(rules_path),
                );
            }

            // Detect alternate CLAUDE_CONFIG_DIR profiles (`~/.claude-*` containing `.claude.json`).
            if let Ok(entries) = fs::read_dir(home) {
                let mut alt_dirs: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_dir()
                            && p.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.starts_with(".claude-"))
                            && p.join(".claude.json").is_file()
                    })
                    .collect();
                alt_dirs.sort();

                for dir in alt_dirs {
                    let name = dir
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(".claude-profile");
                    let json_path = dir.join(".claude.json");
                    let rules_path = dir.join("CLAUDE.md");
                    push_unique(
                        TargetKind::Claude,
                        format!("claude-code (~/{name})"),
                        dir,
                        json_path,
                        Some(rules_path),
                    );
                }
            }
        }
    }

    if include_codex {
        if let Some(ref codex_home) = roots.codex_home {
            let config_toml = codex_home.join("config.toml");
            let detected = codex_home.is_dir() || config_toml.is_file();
            if detected || filter != TargetFilter::Auto {
                let rules_path = codex_home.join("AGENTS.md");
                push_unique(
                    TargetKind::Codex,
                    "codex (~/.codex/config.toml)".to_string(),
                    codex_home.clone(),
                    config_toml,
                    Some(rules_path),
                );
            }
        }
    }

    if include_opencode {
        if let Some(ref opencode_dir) = roots.opencode_config_dir {
            let opencode_json = opencode_dir.join("opencode.json");
            let detected = opencode_dir.is_dir() || opencode_json.is_file();
            if detected || filter != TargetFilter::Auto {
                let rules_path = opencode_dir.join("AGENTS.md");
                push_unique(
                    TargetKind::Opencode,
                    "opencode (~/.config/opencode/opencode.json)".to_string(),
                    opencode_dir.clone(),
                    opencode_json,
                    Some(rules_path),
                );
            }
        }
    }

    targets
}

fn read_json_file(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn has_legacy_mcp_entry(config_dir: &Path) -> bool {
    let Some(doc) = read_json_file(&config_dir.join("mcp_config.json")) else {
        return false;
    };
    doc.get("mcpServers")
        .and_then(Value::as_object)
        .is_some_and(|servers| {
            servers.contains_key(PLUGIN_NAME)
                || LEGACY_PLUGIN_NAMES
                    .iter()
                    .any(|legacy| servers.contains_key(*legacy))
        })
}

fn find_legacy_plugin_dirs(config_dir: &Path) -> Vec<String> {
    LEGACY_PLUGIN_NAMES
        .iter()
        .filter(|name| config_dir.join("plugins").join(name).exists())
        .map(|name| (*name).to_string())
        .collect()
}

fn is_plugin_disabled_in_config(config_dir: &Path) -> bool {
    let Some(doc) = read_json_file(&config_dir.join("config.json")) else {
        return false;
    };
    doc.get("plugins")
        .and_then(Value::as_object)
        .and_then(|plugins| plugins.get(PLUGIN_NAME))
        .and_then(Value::as_object)
        .and_then(|entry| entry.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
}

/// Detect whether `<profile_root>/AGENTS.md` is a symlink pointing (directly or
/// transitively) to a legacy `agy-devkit/rules/devkit.md`, `agy-rebar/rules/rebar.md`,
/// or `rebar/rules/rebar.md` file.
fn find_legacy_agents_symlink(config_dir: &Path) -> Option<PathBuf> {
    let profile_root = config_dir.parent()?;
    let agents_md = profile_root.join("AGENTS.md");
    let meta = fs::symlink_metadata(&agents_md).ok()?;
    if !meta.file_type().is_symlink() {
        return None;
    }

    let direct_target = fs::read_link(&agents_md).ok()?;
    let resolved = fs::canonicalize(&agents_md).unwrap_or(direct_target);
    let rendered = resolved.to_string_lossy();
    let is_legacy = (rendered.contains("agy-devkit") && rendered.ends_with("rules/devkit.md"))
        || (rendered.contains("agy-rebar") && rendered.ends_with("rules/rebar.md"))
        || (rendered.contains("rebar") && rendered.ends_with("rules/rebar.md"));
    if is_legacy {
        Some(agents_md)
    } else {
        None
    }
}

fn has_claude_mcp_entry(claude_json: &Path, server_name: &str) -> bool {
    let Some(doc) = read_json_file(claude_json) else {
        return false;
    };
    doc.get("mcpServers")
        .and_then(Value::as_object)
        .is_some_and(|servers| servers.contains_key(server_name))
}

fn has_claude_legacy_entries(claude_json: &Path) -> bool {
    LEGACY_PLUGIN_NAMES
        .iter()
        .any(|legacy| has_claude_mcp_entry(claude_json, legacy))
}

fn opencode_mcp_server_entry<'a>(doc: &'a Value, server_name: &str) -> Option<&'a Value> {
    doc.get("mcp")
        .and_then(Value::as_object)
        .and_then(|mcp| mcp.get("servers"))
        .and_then(Value::as_object)
        .and_then(|servers| servers.get(server_name))
}

fn has_opencode_mcp_entry(opencode_json: &Path, server_name: &str) -> bool {
    let Some(doc) = read_json_file(opencode_json) else {
        return false;
    };
    opencode_mcp_server_entry(&doc, server_name).is_some()
}

fn has_opencode_legacy_entries(opencode_json: &Path) -> bool {
    LEGACY_PLUGIN_NAMES
        .iter()
        .any(|legacy| has_opencode_mcp_entry(opencode_json, legacy))
}

fn is_opencode_mcp_disabled(opencode_json: &Path, server_name: &str) -> bool {
    let Some(doc) = read_json_file(opencode_json) else {
        return false;
    };
    let Some(entry) = opencode_mcp_server_entry(&doc, server_name).and_then(Value::as_object)
    else {
        return false;
    };
    entry.get("disabled").and_then(Value::as_bool) == Some(true)
        || entry.get("enabled").and_then(Value::as_bool) == Some(false)
}

/// Inspect all detected Antigravity, Claude Code, Codex, and OpenCode profiles (used by `rebar doctor`).
pub fn inspect_profiles(roots: &DiscoveryRoots) -> Vec<ProfileStatus> {
    discover_targets(roots, TargetFilter::Auto, &[])
        .into_iter()
        .map(|target| match target.kind {
            TargetKind::Antigravity | TargetKind::Custom => {
                let plugin_installed = target.plugin_dir.join("plugin.json").is_file();
                let plugin_disabled_in_config = is_plugin_disabled_in_config(&target.config_dir);
                let legacy_plugins = find_legacy_plugin_dirs(&target.config_dir);
                let legacy_mcp_entry = has_legacy_mcp_entry(&target.config_dir);
                let legacy_agents_symlink =
                    find_legacy_agents_symlink(&target.config_dir).map(|p| p.display().to_string());
                let plugin_rules_path = target.plugin_dir.join("rules/AGENTS.md");
                let rules_installed = plugin_rules_path.is_file();
                let skill_installed = target.skill_path.as_deref().is_some_and(Path::is_file);
                ProfileStatus {
                    kind: target.kind,
                    label: target.label,
                    config_dir: target.config_dir.display().to_string(),
                    plugin_dir: target.plugin_dir.display().to_string(),
                    plugin_installed,
                    plugin_disabled_in_config,
                    legacy_plugins,
                    legacy_mcp_entry,
                    legacy_agents_symlink,
                    rules_path: rules_installed.then(|| plugin_rules_path.display().to_string()),
                    rules_installed,
                    skill_installed,
                    opencode_plugin_installed: false,
                }
            }
            TargetKind::Claude => {
                let plugin_installed = has_claude_mcp_entry(&target.plugin_dir, PLUGIN_NAME);
                let legacy_mcp_entry = has_claude_legacy_entries(&target.plugin_dir);
                let rules_installed = target
                    .rules_path
                    .as_deref()
                    .and_then(|p| fs::read_to_string(p).ok())
                    .is_some_and(|c| has_managed_rules_block(&c));
                let skill_installed = target.skill_path.as_deref().is_some_and(Path::is_file);
                ProfileStatus {
                    kind: target.kind,
                    label: target.label,
                    config_dir: target.config_dir.display().to_string(),
                    plugin_dir: target.plugin_dir.display().to_string(),
                    plugin_installed,
                    plugin_disabled_in_config: false,
                    legacy_plugins: Vec::new(),
                    legacy_mcp_entry,
                    legacy_agents_symlink: None,
                    rules_path: target.rules_path.map(|p| p.display().to_string()),
                    rules_installed,
                    skill_installed,
                    opencode_plugin_installed: false,
                }
            }
            TargetKind::Codex => {
                let content = fs::read_to_string(&target.plugin_dir).unwrap_or_default();
                let plugin_installed = has_codex_mcp_server(&content, PLUGIN_NAME);
                let plugin_disabled_in_config = is_codex_mcp_server_disabled(&content, PLUGIN_NAME);
                let legacy_mcp_entry = LEGACY_PLUGIN_NAMES
                    .iter()
                    .any(|legacy| has_codex_mcp_server(&content, legacy));
                let rules_installed = target
                    .rules_path
                    .as_deref()
                    .and_then(|p| fs::read_to_string(p).ok())
                    .is_some_and(|c| has_managed_rules_block(&c));
                let skill_installed = target.skill_path.as_deref().is_some_and(Path::is_file);
                ProfileStatus {
                    kind: target.kind,
                    label: target.label,
                    config_dir: target.config_dir.display().to_string(),
                    plugin_dir: target.plugin_dir.display().to_string(),
                    plugin_installed,
                    plugin_disabled_in_config,
                    legacy_plugins: Vec::new(),
                    legacy_mcp_entry,
                    legacy_agents_symlink: None,
                    rules_path: target.rules_path.map(|p| p.display().to_string()),
                    rules_installed,
                    skill_installed,
                    opencode_plugin_installed: false,
                }
            }
            TargetKind::Opencode => {
                let plugin_installed = has_opencode_mcp_entry(&target.plugin_dir, PLUGIN_NAME);
                let plugin_disabled_in_config =
                    is_opencode_mcp_disabled(&target.plugin_dir, PLUGIN_NAME);
                let legacy_mcp_entry = has_opencode_legacy_entries(&target.plugin_dir);
                let rules_installed = target
                    .rules_path
                    .as_deref()
                    .and_then(|p| fs::read_to_string(p).ok())
                    .is_some_and(|c| has_managed_rules_block(&c));
                let skill_installed = target.skill_path.as_deref().is_some_and(Path::is_file);
                let opencode_plugin_installed = is_opencode_plugin_installed(&target.config_dir);
                ProfileStatus {
                    kind: target.kind,
                    label: target.label,
                    config_dir: target.config_dir.display().to_string(),
                    plugin_dir: target.plugin_dir.display().to_string(),
                    plugin_installed,
                    plugin_disabled_in_config,
                    legacy_plugins: Vec::new(),
                    legacy_mcp_entry,
                    legacy_agents_symlink: None,
                    rules_path: target.rules_path.map(|p| p.display().to_string()),
                    rules_installed,
                    skill_installed,
                    opencode_plugin_installed,
                }
            }
        })
        .collect()
}

/// Outcome of upserting the marked rebar rules block into a `CLAUDE.md` / `AGENTS.md` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulesBlockAction {
    Added,
    Updated,
    Unchanged,
}

fn render_managed_rules_block(rules_body: &str) -> String {
    format!(
        "{RULES_BLOCK_START}\n{}\n{RULES_BLOCK_END}",
        rules_body.trim()
    )
}

/// Return `true` when `content` contains a well-formed `<!-- rebar:rules:start --> ... <!-- rebar:rules:end -->` block.
#[must_use]
pub fn has_managed_rules_block(content: &str) -> bool {
    let Some(start) = content.find(RULES_BLOCK_START) else {
        return false;
    };
    let after_start = start + RULES_BLOCK_START.len();
    content[after_start..].contains(RULES_BLOCK_END)
}

/// Insert or update the marked rebar rules block in `existing`, preserving all surrounding
/// personal instructions verbatim. Refuses to edit when only one marker is present.
pub fn upsert_managed_rules_block(
    existing: &str,
    rules_body: &str,
) -> RebarResult<(String, RulesBlockAction)> {
    let block = render_managed_rules_block(rules_body);
    let start_pos = existing.find(RULES_BLOCK_START);
    let end_pos = existing.find(RULES_BLOCK_END);

    match (start_pos, end_pos) {
        (Some(start), Some(end)) if start < end => {
            let after_end = end + RULES_BLOCK_END.len();
            let mut rendered = String::with_capacity(existing.len() + block.len());
            rendered.push_str(&existing[..start]);
            rendered.push_str(&block);
            rendered.push_str(&existing[after_end..]);
            if rendered == existing {
                Ok((rendered, RulesBlockAction::Unchanged))
            } else {
                Ok((rendered, RulesBlockAction::Updated))
            }
        }
        (Some(_), _) | (_, Some(_)) => Err(RebarError::InvalidInput(format!(
            "Found malformed rebar rules marker (`{RULES_BLOCK_START}` / `{RULES_BLOCK_END}`); fix or remove the partial marker manually before retrying."
        ))),
        (None, None) => {
            let mut rendered = String::with_capacity(existing.len() + block.len() + 4);
            if existing.trim().is_empty() {
                rendered.push_str(&block);
                rendered.push('\n');
            } else {
                rendered.push_str(existing.trim_end_matches(['\r', '\n']));
                rendered.push_str("\n\n");
                rendered.push_str(&block);
                rendered.push('\n');
            }
            Ok((rendered, RulesBlockAction::Added))
        }
    }
}

/// Remove the marked rebar rules block from `existing`, preserving all surrounding personal
/// instructions verbatim. Returns `(cleaned_content, removed)`.
pub fn remove_managed_rules_block(existing: &str) -> RebarResult<(String, bool)> {
    let start_pos = existing.find(RULES_BLOCK_START);
    let end_pos = existing.find(RULES_BLOCK_END);

    match (start_pos, end_pos) {
        (None, None) => Ok((existing.to_string(), false)),
        (Some(start), Some(end)) if start < end => {
            let before = &existing[..start];
            let after = &existing[end + RULES_BLOCK_END.len()..];
            let cleaned = match (before.trim().is_empty(), after.trim().is_empty()) {
                (true, true) => String::new(),
                (true, false) => {
                    let tail = after.trim_start_matches(['\r', '\n']);
                    if tail.ends_with('\n') {
                        tail.to_string()
                    } else {
                        format!("{tail}\n")
                    }
                }
                (false, true) => {
                    format!("{}\n", before.trim_end_matches(['\r', '\n']))
                }
                (false, false) => {
                    let head = before.trim_end_matches(['\r', '\n']);
                    let tail = after.trim_start_matches(['\r', '\n']);
                    if tail.ends_with('\n') {
                        format!("{head}\n\n{tail}")
                    } else {
                        format!("{head}\n\n{tail}\n")
                    }
                }
            };
            Ok((cleaned, true))
        }
        (Some(_), _) | (_, Some(_)) => Err(RebarError::InvalidInput(format!(
            "Found malformed rebar rules marker (`{RULES_BLOCK_START}` / `{RULES_BLOCK_END}`); fix or remove the partial marker manually before retrying."
        ))),
    }
}

fn write_atomic_following_symlink(path: &Path, contents: &str) -> RebarResult<()> {
    let target = if fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    write_atomic_text(&target, contents)
}

fn apply_opt_in_rules_install(
    rules_path: &Path,
    rules_body: &str,
    dry_run: bool,
) -> RebarResult<(String, String)> {
    let existing = match fs::read_to_string(rules_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };
    let (next, action) = upsert_managed_rules_block(&existing, rules_body)?;
    let label = match (dry_run, action) {
        (true, RulesBlockAction::Added) => "would add",
        (true, RulesBlockAction::Updated) => "would update",
        (true, RulesBlockAction::Unchanged) => "unchanged",
        (false, RulesBlockAction::Added) => {
            write_atomic_following_symlink(rules_path, &next)?;
            "added"
        }
        (false, RulesBlockAction::Updated) => {
            write_atomic_following_symlink(rules_path, &next)?;
            "updated"
        }
        (false, RulesBlockAction::Unchanged) => "unchanged",
    };
    Ok((rules_path.display().to_string(), label.to_string()))
}

fn apply_rules_uninstall(
    rules_path: &Path,
    dry_run: bool,
) -> RebarResult<Option<(String, String)>> {
    let existing = match fs::read_to_string(rules_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let (cleaned, removed) = remove_managed_rules_block(&existing)?;
    if !removed {
        return Ok(None);
    }
    if dry_run {
        return Ok(Some((
            rules_path.display().to_string(),
            "would remove".to_string(),
        )));
    }
    let is_symlink = fs::symlink_metadata(rules_path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if cleaned.is_empty() && !is_symlink {
        fs::remove_file(rules_path)?;
    } else {
        write_atomic_following_symlink(rules_path, &cleaned)?;
    }
    Ok(Some((
        rules_path.display().to_string(),
        "removed".to_string(),
    )))
}

fn apply_skill_install(skill_path: &Path, dry_run: bool) -> RebarResult<(String, String)> {
    let existing = match fs::read_to_string(skill_path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    let label = match (dry_run, existing.as_deref()) {
        (_, Some(cur)) if cur == EMBEDDED_SKILL_MD => "unchanged",
        (true, None) => "would add",
        (true, Some(_)) => "would update",
        (false, None) => {
            write_atomic_text_with_default_mode(skill_path, EMBEDDED_SKILL_MD, Some(0o644))?;
            "added"
        }
        (false, Some(_)) => {
            write_atomic_text_with_default_mode(skill_path, EMBEDDED_SKILL_MD, Some(0o644))?;
            "updated"
        }
    };
    Ok((skill_path.display().to_string(), label.to_string()))
}

fn apply_skill_uninstall(
    skill_path: &Path,
    dry_run: bool,
) -> RebarResult<Option<(String, String)>> {
    if !skill_path.exists() {
        return Ok(None);
    }
    if dry_run {
        return Ok(Some((
            skill_path.display().to_string(),
            "would remove".to_string(),
        )));
    }
    fs::remove_file(skill_path)?;
    if let Some(skill_dir) = skill_path.parent() {
        // Only remove the `rebar/` folder if it is now empty.
        let _ = fs::remove_dir(skill_dir);
    }
    Ok(Some((
        skill_path.display().to_string(),
        "removed".to_string(),
    )))
}

fn apply_rules_for_target(
    target: &InstallTarget,
    options: &InstallOptions,
) -> RebarResult<(Option<String>, Option<String>)> {
    let Some(rp) = target.rules_path.as_deref() else {
        return Ok((None, None));
    };
    if options.with_rules {
        let claude_rules;
        let rules = if target.kind == TargetKind::Claude {
            claude_rules = format!("{}\n\n{CLAUDE_TOOL_HINT}", EMBEDDED_RULES_MD.trim_end());
            claude_rules.as_str()
        } else {
            EMBEDDED_RULES_MD
        };
        let (p, act) = apply_opt_in_rules_install(rp, rules, options.dry_run)?;
        Ok((Some(p), Some(act)))
    } else {
        match apply_rules_uninstall(rp, options.dry_run)? {
            Some((p, act)) => Ok((Some(p), Some(act))),
            None => Ok((None, None)),
        }
    }
}

fn apply_skill_for_target(
    skill_path: Option<&Path>,
    with_skill: bool,
    dry_run: bool,
) -> RebarResult<(Option<String>, Option<String>)> {
    let Some(sp) = skill_path else {
        return Ok((None, None));
    };
    if with_skill {
        let (p, act) = apply_skill_install(sp, dry_run)?;
        Ok((Some(p), Some(act)))
    } else {
        match apply_skill_uninstall(sp, dry_run)? {
            Some((p, act)) => Ok((Some(p), Some(act))),
            None => Ok((None, None)),
        }
    }
}

#[cfg(unix)]
fn set_executable(path: &Path) -> RebarResult<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms)?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> RebarResult<()> {
    Ok(())
}

#[cfg(unix)]
fn create_binary_symlink(source: &Path, dest: &Path) -> RebarResult<()> {
    std::os::unix::fs::symlink(source, dest)?;
    Ok(())
}

#[cfg(not(unix))]
fn create_binary_symlink(source: &Path, dest: &Path) -> RebarResult<()> {
    fs::copy(source, dest)?;
    Ok(())
}

fn write_atomic_text(path: &Path, contents: &str) -> RebarResult<()> {
    write_atomic_text_with_default_mode(path, contents, None)
}

fn write_atomic_private_text(path: &Path, contents: &str) -> RebarResult<()> {
    write_atomic_text_with_default_mode(path, contents, Some(0o600))
}

fn write_atomic_text_with_default_mode(
    path: &Path,
    contents: &str,
    #[cfg_attr(not(unix), allow(unused_variables))] default_unix_mode: Option<u32>,
) -> RebarResult<()> {
    let parent = path.parent().ok_or_else(|| {
        RebarError::InvalidInput(format!("Invalid file path: {}", path.display()))
    })?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".rebar-tmp-{}", Uuid::new_v4().simple()));
    let existing_perms = fs::metadata(path).ok().map(|m| m.permissions());

    let write_res = (|| -> RebarResult<()> {
        fs::write(&tmp, contents)?;
        if let Some(perms) = existing_perms {
            let _ = fs::set_permissions(&tmp, perms);
        } else {
            #[cfg(unix)]
            if let Some(mode) = default_unix_mode {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(&tmp)?.permissions();
                perms.set_mode(mode);
                let _ = fs::set_permissions(&tmp, perms);
            }
        }
        fs::rename(&tmp, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

fn install_shared_binary(
    source_binary: &Path,
    dest_binary: &Path,
    symlink: bool,
    dry_run: bool,
) -> RebarResult<PathBuf> {
    let canonical_source =
        fs::canonicalize(source_binary).unwrap_or_else(|_| source_binary.to_path_buf());
    let same_path = dedup_key(dest_binary) == dedup_key(&canonical_source);

    if symlink && same_path {
        return Err(RebarError::InvalidInput(format!(
            "Cannot use --symlink when running directly from the target binary ({}).",
            dest_binary.display()
        )));
    }

    if dry_run || same_path {
        return Ok(dest_binary.to_path_buf());
    }

    let parent = dest_binary.parent().ok_or_else(|| {
        RebarError::InvalidInput(format!("Invalid binary path: {}", dest_binary.display()))
    })?;
    fs::create_dir_all(parent)?;

    let tmp = parent.join(format!(".rebar-bin-{}", Uuid::new_v4().simple()));
    let stage_res = (|| -> RebarResult<()> {
        if symlink {
            create_binary_symlink(&canonical_source, &tmp)?;
        } else {
            fs::copy(&canonical_source, &tmp)?;
            set_executable(&tmp)?;
        }
        fs::rename(&tmp, dest_binary)?;
        Ok(())
    })();

    if stage_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    stage_res?;
    Ok(dest_binary.to_path_buf())
}

fn remove_legacy_mcp_entry(config_dir: &Path) -> RebarResult<bool> {
    let mcp_path = config_dir.join("mcp_config.json");
    let raw = match fs::read_to_string(&mcp_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };

    let mut doc: Value = serde_json::from_str(&raw)?;
    let removed = doc
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .is_some_and(|servers| {
            let mut any = servers.remove(PLUGIN_NAME).is_some();
            for legacy in LEGACY_PLUGIN_NAMES {
                if servers.remove(*legacy).is_some() {
                    any = true;
                }
            }
            any
        });

    if !removed {
        return Ok(false);
    }

    let mut rendered = serde_json::to_string_pretty(&doc)?;
    rendered.push('\n');
    write_atomic_text(&mcp_path, &rendered)?;
    Ok(true)
}

fn upsert_claude_mcp_entry(
    claude_json: &Path,
    command_path: &Path,
    clean_legacy: bool,
) -> RebarResult<(bool, bool)> {
    let mut doc: Value = match fs::read_to_string(claude_json) {
        Ok(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).map_err(|err| {
            RebarError::InvalidInput(format!(
                "Failed to parse Claude config {}: {err}",
                claude_json.display()
            ))
        })?,
        Ok(_) => Value::Object(Map::new()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Value::Object(Map::new()),
        Err(err) => return Err(err.into()),
    };

    let root = doc.as_object_mut().ok_or_else(|| {
        RebarError::InvalidInput(format!(
            "Claude config {} is not a JSON object.",
            claude_json.display()
        ))
    })?;

    let servers = root
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            RebarError::InvalidInput(format!(
                "Claude config {} has a non-object `mcpServers` field.",
                claude_json.display()
            ))
        })?;

    let existed = servers.contains_key(PLUGIN_NAME);
    servers.insert(
        PLUGIN_NAME.to_string(),
        json!({
            "type": "stdio",
            "command": command_path.display().to_string(),
            "args": []
        }),
    );

    let mut cleaned_legacy = false;
    if clean_legacy {
        for legacy in LEGACY_PLUGIN_NAMES {
            if servers.remove(*legacy).is_some() {
                cleaned_legacy = true;
            }
        }
    }

    let mut rendered = serde_json::to_string_pretty(&doc)?;
    rendered.push('\n');
    write_atomic_text(claude_json, &rendered)?;
    Ok((existed, cleaned_legacy))
}

fn remove_claude_mcp_entry(claude_json: &Path) -> RebarResult<bool> {
    let raw = match fs::read_to_string(claude_json) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    if raw.trim().is_empty() {
        return Ok(false);
    }

    let mut doc: Value = serde_json::from_str(&raw)?;
    let removed = doc
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .and_then(|servers| servers.remove(PLUGIN_NAME))
        .is_some();

    if !removed {
        return Ok(false);
    }

    let mut rendered = serde_json::to_string_pretty(&doc)?;
    rendered.push('\n');
    write_atomic_text(claude_json, &rendered)?;
    Ok(true)
}

// Generous execution timeout (ms) for OpenCode local MCP calls so cold rust-analyzer
// flycheck or multi-package TypeScript priming never hits a short default timeout.
const OPENCODE_DEFAULT_EXECUTION_TIMEOUT_MS: u64 = 120_000;

fn upsert_opencode_mcp_entry(
    opencode_json: &Path,
    command_path: &Path,
    clean_legacy: bool,
) -> RebarResult<(bool, bool)> {
    let mut doc: Value = match fs::read_to_string(opencode_json) {
        Ok(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).map_err(|err| {
            RebarError::InvalidInput(format!(
                "Failed to parse OpenCode config {}: {err}",
                opencode_json.display()
            ))
        })?,
        Ok(_) => Value::Object(Map::new()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Value::Object(Map::new()),
        Err(err) => return Err(err.into()),
    };

    let root = doc.as_object_mut().ok_or_else(|| {
        RebarError::InvalidInput(format!(
            "OpenCode config {} is not a JSON object.",
            opencode_json.display()
        ))
    })?;

    let mcp = root
        .entry("mcp".to_string())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            RebarError::InvalidInput(format!(
                "OpenCode config {} has a non-object `mcp` field.",
                opencode_json.display()
            ))
        })?;

    let servers = mcp
        .entry("servers".to_string())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            RebarError::InvalidInput(format!(
                "OpenCode config {} has a non-object `mcp.servers` field.",
                opencode_json.display()
            ))
        })?;

    let existed = servers.contains_key(PLUGIN_NAME);
    let mut entry = servers
        .get(PLUGIN_NAME)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    entry.insert("type".to_string(), Value::String("local".to_string()));
    entry.insert(
        "command".to_string(),
        json!([command_path.display().to_string(), "serve"]),
    );
    if !entry.contains_key("timeout") {
        entry.insert(
            "timeout".to_string(),
            json!({ "execution": OPENCODE_DEFAULT_EXECUTION_TIMEOUT_MS }),
        );
    }
    servers.insert(PLUGIN_NAME.to_string(), Value::Object(entry));

    let mut cleaned_legacy = false;
    if clean_legacy {
        for legacy in LEGACY_PLUGIN_NAMES {
            if servers.remove(*legacy).is_some() {
                cleaned_legacy = true;
            }
        }
    }

    let mut rendered = serde_json::to_string_pretty(&doc)?;
    rendered.push('\n');
    write_atomic_private_text(opencode_json, &rendered)?;
    Ok((existed, cleaned_legacy))
}

fn remove_opencode_mcp_entry(opencode_json: &Path) -> RebarResult<bool> {
    let raw = match fs::read_to_string(opencode_json) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    if raw.trim().is_empty() {
        return Ok(false);
    }

    let mut doc: Value = serde_json::from_str(&raw)?;
    let removed = doc
        .get_mut("mcp")
        .and_then(Value::as_object_mut)
        .and_then(|mcp| mcp.get_mut("servers"))
        .and_then(Value::as_object_mut)
        .and_then(|servers| servers.remove(PLUGIN_NAME))
        .is_some();

    if !removed {
        return Ok(false);
    }

    let mut rendered = serde_json::to_string_pretty(&doc)?;
    rendered.push('\n');
    write_atomic_private_text(opencode_json, &rendered)?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Surgical, comment-preserving TOML editing for Codex `~/.codex/config.toml`
// ---------------------------------------------------------------------------

fn parse_toml_table_header(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') || trimmed.starts_with("[[") {
        return None;
    }
    let rest = &trimmed[1..];
    // Find closing bracket outside of quotes.
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in rest.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                ']' => {
                    let after = rest[idx + 1..].trim();
                    if after.is_empty() || after.starts_with('#') {
                        return Some(rest[..idx].trim());
                    }
                    return None;
                }
                _ => {}
            }
        }
    }
    None
}

fn split_toml_key_path(header: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for ch in header.chars() {
        if in_double {
            if escaped {
                current.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '.' => {
                    parts.push(current.trim().to_string());
                    current.clear();
                }
                _ => current.push(ch),
            }
        }
    }
    if !current.trim().is_empty() || !parts.is_empty() {
        parts.push(current.trim().to_string());
    }
    parts
}

fn is_mcp_server_exact_header(header: &str, name: &str) -> bool {
    let parts = split_toml_key_path(header);
    parts.len() == 2 && parts[0] == "mcp_servers" && parts[1] == name
}

fn is_mcp_server_any_header(header: &str, name: &str) -> bool {
    let parts = split_toml_key_path(header);
    parts.len() >= 2 && parts[0] == "mcp_servers" && parts[1] == name
}

fn toml_quote_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn toml_key_name(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
        return None;
    }
    let (lhs, _) = trimmed.split_once('=')?;
    Some(lhs.trim().trim_matches('"').trim_matches('\''))
}

pub fn has_codex_mcp_server(content: &str, name: &str) -> bool {
    content
        .lines()
        .filter_map(parse_toml_table_header)
        .any(|header| is_mcp_server_exact_header(header, name))
}

fn is_codex_mcp_server_disabled(content: &str, name: &str) -> bool {
    let mut in_target = false;
    for line in content.lines() {
        if let Some(header) = parse_toml_table_header(line) {
            in_target = is_mcp_server_exact_header(header, name);
            continue;
        }
        if in_target && toml_key_name(line) == Some("enabled") {
            if let Some((_, rhs)) = line.split_once('=') {
                let value = rhs.split('#').next().unwrap_or("").trim();
                return value == "false";
            }
        }
    }
    false
}

/// Remove `[mcp_servers.<name>]` and any `[mcp_servers.<name>.*]` subtables while
/// preserving every unrelated line and comment verbatim.
pub fn remove_codex_mcp_server(content: &str, name: &str) -> (String, bool) {
    let mut out_lines: Vec<&str> = Vec::new();
    let mut skipping = false;
    let mut removed = false;

    for line in content.lines() {
        if let Some(header) = parse_toml_table_header(line) {
            if is_mcp_server_any_header(header, name) {
                skipping = true;
                removed = true;
                // Trim a single blank separator line immediately preceding the removed section.
                if out_lines.last().is_some_and(|prev| prev.trim().is_empty()) {
                    out_lines.pop();
                }
                continue;
            }
            skipping = false;
        }
        if !skipping {
            out_lines.push(line);
        }
    }

    if !removed {
        return (content.to_string(), false);
    }

    while out_lines.last().is_some_and(|l| l.trim().is_empty()) {
        out_lines.pop();
    }
    let mut rendered = out_lines.join("\n");
    if !rendered.is_empty() {
        rendered.push('\n');
    }
    (rendered, true)
}

/// Upsert `[mcp_servers.<name>]` with `command` and `args = []` in-place when present
/// (preserving extra keys like `tool_timeout_sec` and `[mcp_servers.<name>.env]`), or
/// append cleanly at EOF when absent.
pub fn upsert_codex_mcp_server(content: &str, name: &str, command: &str) -> (String, bool) {
    let cmd_line = format!("command = {}", toml_quote_string(command));
    let args_line = "args = []".to_string();

    if !has_codex_mcp_server(content, name) {
        let mut rendered = content.to_string();
        if !rendered.is_empty() {
            if !rendered.ends_with('\n') {
                rendered.push('\n');
            }
            if !rendered.ends_with("\n\n") {
                rendered.push('\n');
            }
        }
        let header = if name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            format!("[mcp_servers.{name}]")
        } else {
            format!("[mcp_servers.{}]", toml_quote_string(name))
        };
        let _ = writeln!(rendered, "{header}");
        let _ = writeln!(rendered, "{cmd_line}");
        let _ = writeln!(rendered, "{args_line}");
        return (rendered, false);
    }

    let mut out_lines: Vec<String> = Vec::new();
    let mut in_target = false;
    let mut wrote_cmd = false;
    let mut wrote_args = false;

    for line in content.lines() {
        if let Some(header) = parse_toml_table_header(line) {
            if in_target {
                let trailing_blank = out_lines.last().is_some_and(|l| l.trim().is_empty());
                let saved_blank = if trailing_blank {
                    out_lines.pop()
                } else {
                    None
                };
                if !wrote_cmd {
                    out_lines.push(cmd_line.clone());
                }
                if !wrote_args {
                    out_lines.push(args_line.clone());
                }
                if let Some(blank) = saved_blank {
                    out_lines.push(blank);
                }
            }
            in_target = is_mcp_server_exact_header(header, name);
            if in_target {
                wrote_cmd = false;
                wrote_args = false;
            }
            out_lines.push(line.to_string());
            continue;
        }

        if in_target {
            match toml_key_name(line) {
                Some("command") => {
                    if !wrote_cmd {
                        out_lines.push(cmd_line.clone());
                        wrote_cmd = true;
                    }
                    continue;
                }
                Some("args") => {
                    if !wrote_args {
                        out_lines.push(args_line.clone());
                        wrote_args = true;
                    }
                    continue;
                }
                _ => {}
            }
        }
        out_lines.push(line.to_string());
    }

    if in_target {
        if !wrote_cmd {
            out_lines.push(cmd_line);
        }
        if !wrote_args {
            out_lines.push(args_line);
        }
    }

    let mut rendered = out_lines.join("\n");
    if !rendered.is_empty() {
        rendered.push('\n');
    }
    (rendered, true)
}

fn validate_with_agy(plugin_dir: &Path) -> Option<Result<(), String>> {
    let agy_bin = which::which("agy").ok()?;
    let output = match StdCommand::new(agy_bin)
        .args(["plugin", "validate", "--strict"])
        .arg(plugin_dir)
        .output()
    {
        Ok(out) => out,
        Err(err) => return Some(Err(format!("failed to run agy plugin validate: {err}"))),
    };

    if output.status.success() {
        Some(Ok(()))
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else {
            stdout.trim().to_string()
        };
        Some(Err(detail))
    }
}

fn install_antigravity_target(
    target: &InstallTarget,
    source_binary: &Path,
    options: &InstallOptions,
    legacy_agents: Option<PathBuf>,
) -> RebarResult<TargetInstallOutcome> {
    let canonical_source =
        fs::canonicalize(source_binary).unwrap_or_else(|_| source_binary.to_path_buf());
    let dest_binary_final = target.plugin_dir.join("bin").join(BINARY_FILENAME);

    if options.symlink {
        let final_norm = dedup_key(&dest_binary_final);
        if final_norm == dedup_key(&canonical_source) {
            return Err(RebarError::InvalidInput(format!(
                "Cannot use --symlink when running directly from the target plugin binary ({}).",
                dest_binary_final.display()
            )));
        }
    }

    let existed = target.plugin_dir.exists();
    let legacy_plugins = find_legacy_plugin_dirs(&target.config_dir);
    let legacy_mcp = has_legacy_mcp_entry(&target.config_dir);
    let disabled_in_config = is_plugin_disabled_in_config(&target.config_dir);

    let mut warnings = Vec::new();
    if disabled_in_config {
        warnings.push(format!(
            "Plugin is currently disabled in {}/config.json (set plugins.{PLUGIN_NAME}.enabled = true or run `agy plugin enable {PLUGIN_NAME}`).",
            target.config_dir.display()
        ));
    }

    let binary_mode = if options.symlink {
        "symlink".to_string()
    } else {
        "copy".to_string()
    };

    let existing_plugin_rules = target.plugin_dir.join("rules/AGENTS.md");
    let existing_plugin_skill = target
        .plugin_dir
        .join("skills")
        .join(PLUGIN_NAME)
        .join("SKILL.md");
    let had_plugin_rules = existing_plugin_rules.is_file();
    let existing_rules_text = if had_plugin_rules {
        fs::read_to_string(&existing_plugin_rules).ok()
    } else {
        None
    };
    let existing_skill_text = if existing_plugin_skill.is_file() {
        fs::read_to_string(&existing_plugin_skill).ok()
    } else {
        None
    };

    let (rules_path, rules_action) = if options.with_rules {
        let act = match (options.dry_run, existing_rules_text.as_deref()) {
            (_, Some(cur)) if cur == EMBEDDED_RULES_MD => "unchanged",
            (true, None) => "would add",
            (true, Some(_)) => "would update",
            (false, None) => "added",
            (false, Some(_)) => "updated",
        };
        (
            Some(existing_plugin_rules.display().to_string()),
            Some(act.to_string()),
        )
    } else if had_plugin_rules {
        (
            Some(existing_plugin_rules.display().to_string()),
            Some(if options.dry_run {
                "would remove".to_string()
            } else {
                "removed".to_string()
            }),
        )
    } else {
        (None, None)
    };

    let (skill_path, skill_action) = if options.with_skill {
        let act = match (options.dry_run, existing_skill_text.as_deref()) {
            (_, Some(cur)) if cur == EMBEDDED_SKILL_MD => "unchanged",
            (true, None) => "would add",
            (true, Some(_)) => "would update",
            (false, None) => "added",
            (false, Some(_)) => "updated",
        };
        (
            Some(existing_plugin_skill.display().to_string()),
            Some(act.to_string()),
        )
    } else if existing_skill_text.is_some() {
        (
            Some(existing_plugin_skill.display().to_string()),
            Some(if options.dry_run {
                "would remove".to_string()
            } else {
                "removed".to_string()
            }),
        )
    } else {
        (None, None)
    };

    if options.dry_run {
        if !legacy_plugins.is_empty() && !options.clean_legacy {
            for legacy in &legacy_plugins {
                warnings.push(format!(
                    "Legacy `{legacy}` plugin detected at {}/plugins/{legacy} (pass --clean-legacy to remove it and avoid duplicate servers).",
                    target.config_dir.display()
                ));
            }
        }
        if legacy_mcp && !options.clean_legacy {
            warnings.push(format!(
                "Legacy standalone `mcpServers` entry detected in {}/mcp_config.json (pass --clean-legacy to remove it and avoid duplicate servers).",
                target.config_dir.display()
            ));
        }
        if let Some(ref agents_path) = legacy_agents {
            if !options.clean_legacy {
                warnings.push(format!(
                    "Legacy rules symlink detected at {} (pass --clean-legacy to remove it).",
                    agents_path.display()
                ));
            }
        }

        return Ok(TargetInstallOutcome {
            kind: target.kind,
            label: target.label.clone(),
            config_dir: target.config_dir.display().to_string(),
            plugin_dir: target.plugin_dir.display().to_string(),
            action: if existed {
                "would update".to_string()
            } else {
                "would install".to_string()
            },
            binary_mode,
            validated: None,
            cleaned_legacy_plugins: if options.clean_legacy {
                legacy_plugins
            } else {
                Vec::new()
            },
            cleaned_legacy_mcp: legacy_mcp && options.clean_legacy,
            cleaned_legacy_agents_symlink: legacy_agents.is_some() && options.clean_legacy,
            rules_path,
            rules_action,
            skill_path,
            skill_action,
            opencode_plugin_path: None,
            opencode_plugin_action: None,
            warnings,
        });
    }

    let plugins_dir = target.config_dir.join("plugins");
    fs::create_dir_all(&plugins_dir)?;

    let stage_dir = plugins_dir.join(format!(".{PLUGIN_NAME}-stage-{}", Uuid::new_v4().simple()));
    let stage_res = (|| -> RebarResult<()> {
        fs::create_dir_all(stage_dir.join("bin"))?;
        fs::create_dir_all(stage_dir.join("assets"))?;

        fs::write(stage_dir.join("plugin.json"), EMBEDDED_PLUGIN_JSON)?;
        fs::write(stage_dir.join("mcp_config.json"), EMBEDDED_MCP_CONFIG_JSON)?;
        if options.with_rules {
            fs::create_dir_all(stage_dir.join("rules"))?;
            fs::write(stage_dir.join("rules/AGENTS.md"), EMBEDDED_RULES_MD)?;
        }
        if options.with_skill {
            let skill_dir = stage_dir.join("skills").join(PLUGIN_NAME);
            fs::create_dir_all(&skill_dir)?;
            fs::write(skill_dir.join("SKILL.md"), EMBEDDED_SKILL_MD)?;
        }
        fs::write(stage_dir.join("README.md"), EMBEDDED_README_MD)?;
        fs::write(stage_dir.join("assets/logo.svg"), EMBEDDED_LOGO_SVG)?;

        let launch_path = stage_dir.join("bin/launch.sh");
        fs::write(&launch_path, EMBEDDED_LAUNCH_SH)?;
        set_executable(&launch_path)?;

        let staged_bin = stage_dir.join("bin").join(BINARY_FILENAME);
        if options.symlink {
            create_binary_symlink(&canonical_source, &staged_bin)?;
        } else {
            fs::copy(&canonical_source, &staged_bin)?;
            set_executable(&staged_bin)?;
        }
        Ok(())
    })();

    if let Err(err) = stage_res {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(err);
    }

    let backup_dir = if existed {
        let backup = plugins_dir.join(format!(".{PLUGIN_NAME}-backup-{}", Uuid::new_v4().simple()));
        if let Err(err) = fs::rename(&target.plugin_dir, &backup) {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(err.into());
        }
        Some(backup)
    } else {
        None
    };

    if let Err(err) = fs::rename(&stage_dir, &target.plugin_dir) {
        let _ = fs::remove_dir_all(&stage_dir);
        if let Some(ref backup) = backup_dir {
            let _ = fs::rename(backup, &target.plugin_dir);
        }
        return Err(err.into());
    }

    if let Some(backup) = backup_dir {
        let _ = fs::remove_dir_all(backup);
    }

    let mut cleaned_legacy_plugins = Vec::new();
    for legacy in legacy_plugins {
        let legacy_dir = target.config_dir.join("plugins").join(&legacy);
        if options.clean_legacy {
            fs::remove_dir_all(&legacy_dir)?;
            cleaned_legacy_plugins.push(legacy);
        } else {
            warnings.push(format!(
                "Legacy `{legacy}` plugin still exists at {} (re-run with --clean-legacy to remove the old plugin directory).",
                legacy_dir.display()
            ));
        }
    }

    let mut cleaned_legacy_mcp = false;
    if legacy_mcp {
        if options.clean_legacy {
            cleaned_legacy_mcp = remove_legacy_mcp_entry(&target.config_dir)?;
        } else {
            warnings.push(format!(
                "Legacy standalone `mcpServers` entry still exists in {}/mcp_config.json (re-run with --clean-legacy to remove the duplicate registration).",
                target.config_dir.display()
            ));
        }
    }

    let mut cleaned_legacy_agents_symlink = false;
    if let Some(ref agents_path) = legacy_agents {
        if options.clean_legacy {
            fs::remove_file(agents_path)?;
            cleaned_legacy_agents_symlink = true;
        } else {
            warnings.push(format!(
                "Legacy rules symlink still exists at {} (re-run with --clean-legacy to remove it).",
                agents_path.display()
            ));
        }
    }

    let validated = if options.validate {
        match validate_with_agy(&target.plugin_dir) {
            Some(Ok(())) => Some(true),
            Some(Err(msg)) => {
                warnings.push(format!("`agy plugin validate --strict` reported: {msg}"));
                Some(false)
            }
            None => None,
        }
    } else {
        None
    };

    Ok(TargetInstallOutcome {
        kind: target.kind,
        label: target.label.clone(),
        config_dir: target.config_dir.display().to_string(),
        plugin_dir: target.plugin_dir.display().to_string(),
        action: if existed {
            "updated".to_string()
        } else {
            "installed".to_string()
        },
        binary_mode,
        validated,
        cleaned_legacy_plugins,
        cleaned_legacy_mcp,
        cleaned_legacy_agents_symlink,
        rules_path,
        rules_action,
        skill_path,
        skill_action,
        opencode_plugin_path: None,
        opencode_plugin_action: None,
        warnings,
    })
}

fn install_claude_target(
    target: &InstallTarget,
    shared_binary: &Path,
    options: &InstallOptions,
) -> RebarResult<TargetInstallOutcome> {
    let existed = has_claude_mcp_entry(&target.plugin_dir, PLUGIN_NAME);
    let legacy_mcp = has_claude_legacy_entries(&target.plugin_dir);
    let mut warnings = Vec::new();

    let (rules_path, rules_action) = apply_rules_for_target(target, options)?;
    let (skill_path, skill_action) = apply_skill_for_target(
        target.skill_path.as_deref(),
        options.with_skill,
        options.dry_run,
    )?;

    if options.dry_run {
        if legacy_mcp && !options.clean_legacy {
            warnings.push(format!(
                "Legacy `agy-devkit`/`agy-rebar` MCP entry detected in {} (pass --clean-legacy to remove it).",
                target.plugin_dir.display()
            ));
        }
        return Ok(TargetInstallOutcome {
            kind: target.kind,
            label: target.label.clone(),
            config_dir: target.config_dir.display().to_string(),
            plugin_dir: target.plugin_dir.display().to_string(),
            action: if existed {
                "would update".to_string()
            } else {
                "would install".to_string()
            },
            binary_mode: "mcp".to_string(),
            validated: None,
            cleaned_legacy_plugins: Vec::new(),
            cleaned_legacy_mcp: legacy_mcp && options.clean_legacy,
            cleaned_legacy_agents_symlink: false,
            rules_path,
            rules_action,
            skill_path,
            skill_action,
            opencode_plugin_path: None,
            opencode_plugin_action: None,
            warnings,
        });
    }

    let (was_present, cleaned_legacy_mcp) =
        upsert_claude_mcp_entry(&target.plugin_dir, shared_binary, options.clean_legacy)?;

    if legacy_mcp && !options.clean_legacy {
        warnings.push(format!(
            "Legacy `agy-devkit`/`agy-rebar` MCP entry still exists in {} (re-run with --clean-legacy to remove it).",
            target.plugin_dir.display()
        ));
    }

    Ok(TargetInstallOutcome {
        kind: target.kind,
        label: target.label.clone(),
        config_dir: target.config_dir.display().to_string(),
        plugin_dir: target.plugin_dir.display().to_string(),
        action: if was_present {
            "updated".to_string()
        } else {
            "installed".to_string()
        },
        binary_mode: "mcp".to_string(),
        validated: None,
        cleaned_legacy_plugins: Vec::new(),
        cleaned_legacy_mcp,
        cleaned_legacy_agents_symlink: false,
        rules_path,
        rules_action,
        skill_path,
        skill_action,
        opencode_plugin_path: None,
        opencode_plugin_action: None,
        warnings,
    })
}

fn install_codex_target(
    target: &InstallTarget,
    shared_binary: &Path,
    options: &InstallOptions,
) -> RebarResult<TargetInstallOutcome> {
    let content = match fs::read_to_string(&target.plugin_dir) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };

    let existed = has_codex_mcp_server(&content, PLUGIN_NAME);
    let disabled = is_codex_mcp_server_disabled(&content, PLUGIN_NAME);
    let legacy_mcp = LEGACY_PLUGIN_NAMES
        .iter()
        .any(|legacy| has_codex_mcp_server(&content, legacy));
    let mut warnings = Vec::new();

    if disabled {
        warnings.push(format!(
            "`[mcp_servers.{PLUGIN_NAME}]` has `enabled = false` in {} (set `enabled = true` to enable it).",
            target.plugin_dir.display()
        ));
    }

    let (rules_path, rules_action) = apply_rules_for_target(target, options)?;
    let (skill_path, skill_action) = apply_skill_for_target(
        target.skill_path.as_deref(),
        options.with_skill,
        options.dry_run,
    )?;

    if options.dry_run {
        if legacy_mcp && !options.clean_legacy {
            warnings.push(format!(
                "Legacy `[mcp_servers.agy-*]` entry detected in {} (pass --clean-legacy to remove it).",
                target.plugin_dir.display()
            ));
        }
        return Ok(TargetInstallOutcome {
            kind: target.kind,
            label: target.label.clone(),
            config_dir: target.config_dir.display().to_string(),
            plugin_dir: target.plugin_dir.display().to_string(),
            action: if existed {
                "would update".to_string()
            } else {
                "would install".to_string()
            },
            binary_mode: "mcp".to_string(),
            validated: None,
            cleaned_legacy_plugins: Vec::new(),
            cleaned_legacy_mcp: legacy_mcp && options.clean_legacy,
            cleaned_legacy_agents_symlink: false,
            rules_path,
            rules_action,
            skill_path,
            skill_action,
            opencode_plugin_path: None,
            opencode_plugin_action: None,
            warnings,
        });
    }

    let (mut next, was_present) =
        upsert_codex_mcp_server(&content, PLUGIN_NAME, &shared_binary.display().to_string());

    let mut cleaned_legacy_mcp = false;
    if options.clean_legacy {
        for legacy in LEGACY_PLUGIN_NAMES {
            let (stripped, removed) = remove_codex_mcp_server(&next, legacy);
            if removed {
                next = stripped;
                cleaned_legacy_mcp = true;
            }
        }
    } else if legacy_mcp {
        warnings.push(format!(
            "Legacy `[mcp_servers.agy-*]` entry still exists in {} (re-run with --clean-legacy to remove it).",
            target.plugin_dir.display()
        ));
    }

    write_atomic_text(&target.plugin_dir, &next)?;

    Ok(TargetInstallOutcome {
        kind: target.kind,
        label: target.label.clone(),
        config_dir: target.config_dir.display().to_string(),
        plugin_dir: target.plugin_dir.display().to_string(),
        action: if was_present {
            "updated".to_string()
        } else {
            "installed".to_string()
        },
        binary_mode: "mcp".to_string(),
        validated: None,
        cleaned_legacy_plugins: Vec::new(),
        cleaned_legacy_mcp,
        cleaned_legacy_agents_symlink: false,
        rules_path,
        rules_action,
        skill_path,
        skill_action,
        opencode_plugin_path: None,
        opencode_plugin_action: None,
        warnings,
    })
}

fn opencode_plugin_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("plugins").join(PLUGIN_NAME)
}

fn is_opencode_plugin_installed(config_dir: &Path) -> bool {
    opencode_plugin_dir(config_dir).join("server.js").is_file()
}

fn opencode_plugin_matches_embedded(plugin_dir: &Path) -> bool {
    let files = [
        ("shared.js", EMBEDDED_OPENCODE_SHARED_JS),
        ("server.js", EMBEDDED_OPENCODE_SERVER_JS),
        ("tui.js", EMBEDDED_OPENCODE_TUI_JS),
    ];
    files.iter().all(|(name, expected)| {
        fs::read_to_string(plugin_dir.join(name))
            .map(|actual| actual == *expected)
            .unwrap_or(false)
    })
}

fn install_opencode_plugin_bundle(
    config_dir: &Path,
    dry_run: bool,
) -> RebarResult<(String, String)> {
    let plugin_dir = opencode_plugin_dir(config_dir);
    let existed = plugin_dir.exists();
    let unchanged = existed && opencode_plugin_matches_embedded(&plugin_dir);

    if unchanged {
        return Ok((plugin_dir.display().to_string(), "unchanged".to_string()));
    }
    if dry_run {
        let act = if existed {
            "would update"
        } else {
            "would install"
        };
        return Ok((plugin_dir.display().to_string(), act.to_string()));
    }

    let plugins_dir = config_dir.join("plugins");
    fs::create_dir_all(&plugins_dir)?;
    let stage_dir = plugins_dir.join(format!(".{PLUGIN_NAME}-stage-{}", Uuid::new_v4().simple()));
    let stage_res = (|| -> RebarResult<()> {
        fs::create_dir_all(&stage_dir)?;
        fs::write(stage_dir.join("shared.js"), EMBEDDED_OPENCODE_SHARED_JS)?;
        fs::write(stage_dir.join("server.js"), EMBEDDED_OPENCODE_SERVER_JS)?;
        fs::write(stage_dir.join("tui.js"), EMBEDDED_OPENCODE_TUI_JS)?;
        Ok(())
    })();
    if let Err(err) = stage_res {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(err);
    }

    let backup_dir = if existed {
        let backup = plugins_dir.join(format!(".{PLUGIN_NAME}-backup-{}", Uuid::new_v4().simple()));
        if let Err(err) = fs::rename(&plugin_dir, &backup) {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(err.into());
        }
        Some(backup)
    } else {
        None
    };

    if let Err(err) = fs::rename(&stage_dir, &plugin_dir) {
        let _ = fs::remove_dir_all(&stage_dir);
        if let Some(ref backup) = backup_dir {
            let _ = fs::rename(backup, &plugin_dir);
        }
        return Err(err.into());
    }

    if let Some(backup) = backup_dir {
        let _ = fs::remove_dir_all(backup);
    }

    let act = if existed { "updated" } else { "installed" };
    Ok((plugin_dir.display().to_string(), act.to_string()))
}

fn remove_opencode_plugin_bundle(
    config_dir: &Path,
    dry_run: bool,
) -> RebarResult<Option<(String, String)>> {
    let plugin_dir = opencode_plugin_dir(config_dir);
    if !plugin_dir.exists() {
        return Ok(None);
    }
    if dry_run {
        return Ok(Some((
            plugin_dir.display().to_string(),
            "would remove".to_string(),
        )));
    }
    fs::remove_dir_all(&plugin_dir)?;
    Ok(Some((
        plugin_dir.display().to_string(),
        "removed".to_string(),
    )))
}

fn install_opencode_target(
    target: &InstallTarget,
    shared_binary: &Path,
    options: &InstallOptions,
) -> RebarResult<TargetInstallOutcome> {
    let existed = has_opencode_mcp_entry(&target.plugin_dir, PLUGIN_NAME);
    let disabled = is_opencode_mcp_disabled(&target.plugin_dir, PLUGIN_NAME);
    let legacy_mcp = has_opencode_legacy_entries(&target.plugin_dir);
    let mut warnings = Vec::new();

    if disabled {
        warnings.push(format!(
            "`mcp.servers.{PLUGIN_NAME}` is currently disabled in {} (remove `disabled: true` / `enabled: false` to enable it).",
            target.plugin_dir.display()
        ));
    }

    let (rules_path, rules_action) = apply_rules_for_target(target, options)?;
    let (skill_path, skill_action) = apply_skill_for_target(
        target.skill_path.as_deref(),
        options.with_skill,
        options.dry_run,
    )?;

    let (opencode_plugin_path, opencode_plugin_action) = if options.opencode_plugin {
        let (p, act) = install_opencode_plugin_bundle(&target.config_dir, options.dry_run)?;
        (Some(p), Some(act))
    } else {
        (None, None)
    };

    if options.dry_run {
        if legacy_mcp && !options.clean_legacy {
            warnings.push(format!(
                "Legacy `agy-devkit`/`agy-rebar` MCP entry detected in {} (pass --clean-legacy to remove it).",
                target.plugin_dir.display()
            ));
        }
        return Ok(TargetInstallOutcome {
            kind: target.kind,
            label: target.label.clone(),
            config_dir: target.config_dir.display().to_string(),
            plugin_dir: target.plugin_dir.display().to_string(),
            action: if existed {
                "would update".to_string()
            } else {
                "would install".to_string()
            },
            binary_mode: "mcp".to_string(),
            validated: None,
            cleaned_legacy_plugins: Vec::new(),
            cleaned_legacy_mcp: legacy_mcp && options.clean_legacy,
            cleaned_legacy_agents_symlink: false,
            rules_path,
            rules_action,
            skill_path,
            skill_action,
            opencode_plugin_path,
            opencode_plugin_action,
            warnings,
        });
    }

    let (was_present, cleaned_legacy_mcp) =
        upsert_opencode_mcp_entry(&target.plugin_dir, shared_binary, options.clean_legacy)?;

    if legacy_mcp && !options.clean_legacy {
        warnings.push(format!(
            "Legacy `agy-devkit`/`agy-rebar` MCP entry still exists in {} (re-run with --clean-legacy to remove it).",
            target.plugin_dir.display()
        ));
    }

    Ok(TargetInstallOutcome {
        kind: target.kind,
        label: target.label.clone(),
        config_dir: target.config_dir.display().to_string(),
        plugin_dir: target.plugin_dir.display().to_string(),
        action: if was_present {
            "updated".to_string()
        } else {
            "installed".to_string()
        },
        binary_mode: "mcp".to_string(),
        validated: None,
        cleaned_legacy_plugins: Vec::new(),
        cleaned_legacy_mcp,
        cleaned_legacy_agents_symlink: false,
        rules_path,
        rules_action,
        skill_path,
        skill_action,
        opencode_plugin_path,
        opencode_plugin_action,
        warnings,
    })
}

/// Install `rebar` into all selected/detected harnesses (Antigravity, Claude Code, Codex, OpenCode).
pub fn run_install(
    roots: &DiscoveryRoots,
    source_binary: &Path,
    options: &InstallOptions,
) -> RebarResult<InstallReport> {
    if !source_binary.is_file() {
        return Err(RebarError::NotFound(format!(
            "Source binary not found at {}",
            source_binary.display()
        )));
    }

    let targets = discover_targets(roots, options.target, &options.profiles);
    if targets.is_empty() {
        return Err(RebarError::NotFound(
            "No Antigravity, Claude Code, Codex, or OpenCode profiles were detected. Pass `--target <antigravity|claude|codex|opencode|all>` or `--profile <config-dir>` to specify a target."
                .to_string(),
        ));
    }

    // Install shared `~/.local/bin/rebar` binary when any Claude Code, Codex, or OpenCode target is selected.
    let needs_shared_bin = targets.iter().any(|t| {
        matches!(
            t.kind,
            TargetKind::Claude | TargetKind::Codex | TargetKind::Opencode
        )
    });
    let installed_binary = if needs_shared_bin {
        let bin_dir = roots.user_bin_dir.as_ref().ok_or_else(|| {
            RebarError::Internal(
                "Could not determine user bin directory; set REBAR_BIN_DIR.".to_string(),
            )
        })?;
        let dest_bin = bin_dir.join(BINARY_FILENAME);
        let path =
            install_shared_binary(source_binary, &dest_bin, options.symlink, options.dry_run)?;
        Some(path)
    } else {
        None
    };

    // Resolve legacy AGENTS.md symlinks across all Antigravity targets BEFORE mutating
    // any profile so chained symlinks are still identified even after the first link is removed.
    let predetected_agents: Vec<Option<PathBuf>> = targets
        .iter()
        .map(|target| {
            if target.kind.is_antigravity_plugin() {
                find_legacy_agents_symlink(&target.config_dir)
            } else {
                None
            }
        })
        .collect();

    let mut outcomes = Vec::with_capacity(targets.len());
    for (target, legacy_agents) in targets.iter().zip(predetected_agents) {
        let outcome = match target.kind {
            TargetKind::Antigravity | TargetKind::Custom => {
                install_antigravity_target(target, source_binary, options, legacy_agents)?
            }
            TargetKind::Claude => {
                let bin = installed_binary.as_deref().unwrap_or(source_binary);
                install_claude_target(target, bin, options)?
            }
            TargetKind::Codex => {
                let bin = installed_binary.as_deref().unwrap_or(source_binary);
                install_codex_target(target, bin, options)?
            }
            TargetKind::Opencode => {
                let bin = installed_binary.as_deref().unwrap_or(source_binary);
                install_opencode_target(target, bin, options)?
            }
        };
        outcomes.push(outcome);
    }

    Ok(InstallReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        source_binary: source_binary.display().to_string(),
        installed_binary: installed_binary.map(|p| p.display().to_string()),
        dry_run: options.dry_run,
        targets: outcomes,
    })
}

/// Uninstall `rebar` from all selected/detected harnesses.
pub fn run_uninstall(
    roots: &DiscoveryRoots,
    options: &UninstallOptions,
) -> RebarResult<UninstallReport> {
    let targets = discover_targets(roots, options.target, &options.profiles);
    let mut outcomes = Vec::with_capacity(targets.len());

    for target in &targets {
        let action = match target.kind {
            TargetKind::Antigravity | TargetKind::Custom => {
                if !target.plugin_dir.exists() {
                    "not installed".to_string()
                } else if options.dry_run {
                    "would remove".to_string()
                } else {
                    fs::remove_dir_all(&target.plugin_dir)?;
                    "removed".to_string()
                }
            }
            TargetKind::Claude => {
                if !has_claude_mcp_entry(&target.plugin_dir, PLUGIN_NAME) {
                    "not installed".to_string()
                } else if options.dry_run {
                    "would remove".to_string()
                } else {
                    let removed = remove_claude_mcp_entry(&target.plugin_dir)?;
                    if removed {
                        "removed".to_string()
                    } else {
                        "not installed".to_string()
                    }
                }
            }
            TargetKind::Codex => {
                let content = fs::read_to_string(&target.plugin_dir).unwrap_or_default();
                if !has_codex_mcp_server(&content, PLUGIN_NAME) {
                    "not installed".to_string()
                } else if options.dry_run {
                    "would remove".to_string()
                } else {
                    let (next, removed) = remove_codex_mcp_server(&content, PLUGIN_NAME);
                    if removed {
                        write_atomic_text(&target.plugin_dir, &next)?;
                        "removed".to_string()
                    } else {
                        "not installed".to_string()
                    }
                }
            }
            TargetKind::Opencode => {
                if !has_opencode_mcp_entry(&target.plugin_dir, PLUGIN_NAME) {
                    "not installed".to_string()
                } else if options.dry_run {
                    "would remove".to_string()
                } else {
                    let removed = remove_opencode_mcp_entry(&target.plugin_dir)?;
                    if removed {
                        "removed".to_string()
                    } else {
                        "not installed".to_string()
                    }
                }
            }
        };

        let (rules_path, rules_action) = match target.rules_path {
            Some(ref rp) => match apply_rules_uninstall(rp, options.dry_run)? {
                Some((p, act)) => (Some(p), Some(act)),
                None => (None, None),
            },
            None => (None, None),
        };

        let (skill_path, skill_action) = if target.kind.is_antigravity_plugin() {
            (None, None)
        } else {
            match target.skill_path {
                Some(ref sp) => match apply_skill_uninstall(sp, options.dry_run)? {
                    Some((p, act)) => (Some(p), Some(act)),
                    None => (None, None),
                },
                None => (None, None),
            }
        };

        let (opencode_plugin_path, opencode_plugin_action) = if target.kind == TargetKind::Opencode
        {
            match remove_opencode_plugin_bundle(&target.config_dir, options.dry_run)? {
                Some((p, act)) => (Some(p), Some(act)),
                None => (None, None),
            }
        } else {
            (None, None)
        };

        outcomes.push(TargetUninstallOutcome {
            kind: target.kind,
            label: target.label.clone(),
            plugin_dir: target.plugin_dir.display().to_string(),
            action,
            rules_path,
            rules_action,
            skill_path,
            skill_action,
            opencode_plugin_path,
            opencode_plugin_action,
        });
    }

    Ok(UninstallReport {
        dry_run: options.dry_run,
        targets: outcomes,
    })
}

pub fn format_install_report(report: &InstallReport) -> String {
    let mut out = String::new();
    let mode_note = if report.dry_run { " (dry run)" } else { "" };
    let _ = writeln!(out, "rebar {} install{mode_note}", report.version);
    let _ = writeln!(out, "Source binary: {}", report.source_binary);
    if let Some(ref installed_bin) = report.installed_binary {
        let verb = if report.dry_run {
            "Planned CLI binary"
        } else {
            "Installed CLI binary"
        };
        let _ = writeln!(out, "{verb}: {installed_bin}");
    }
    let _ = writeln!(out);

    for item in &report.targets {
        let valid_note = match item.validated {
            Some(true) => " [validated]",
            Some(false) => " [validation warning]",
            None => "",
        };
        let _ = writeln!(
            out,
            "  [{}] {} -> {} ({}){}",
            item.action, item.label, item.plugin_dir, item.binary_mode, valid_note
        );
        for legacy in &item.cleaned_legacy_plugins {
            let _ = writeln!(
                out,
                "    - {} legacy `{legacy}` plugin from {}/plugins/{legacy}",
                if report.dry_run {
                    "would remove"
                } else {
                    "removed"
                },
                item.config_dir
            );
        }
        if item.cleaned_legacy_mcp {
            let _ = writeln!(
                out,
                "    - {} legacy MCP entry",
                if report.dry_run {
                    "would remove"
                } else {
                    "removed"
                }
            );
        }
        if item.cleaned_legacy_agents_symlink {
            let _ = writeln!(
                out,
                "    - {} legacy `AGENTS.md` rules symlink",
                if report.dry_run {
                    "would remove"
                } else {
                    "removed"
                }
            );
        }
        if let (Some(ref rp), Some(ref act)) = (&item.rules_path, &item.rules_action) {
            let _ = writeln!(out, "    - rules block ({act}): {rp}");
        }
        if let (Some(ref sp), Some(ref act)) = (&item.skill_path, &item.skill_action) {
            let _ = writeln!(out, "    - skill ({act}): {sp}");
        }
        if let (Some(ref pp), Some(ref act)) =
            (&item.opencode_plugin_path, &item.opencode_plugin_action)
        {
            let _ = writeln!(out, "    - opencode plugin ({act}): {pp}");
        }
        for warning in &item.warnings {
            let _ = writeln!(out, "    ! {warning}");
        }
    }

    if !report.dry_run {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "Start a fresh Antigravity, Claude Code, Codex, or OpenCode session (or run `opencode reload`) to load `rebar` (`rebar_tools` in Antigravity plugins)."
        );
    }

    out
}

pub fn format_uninstall_report(report: &UninstallReport) -> String {
    let mut out = String::new();
    let mode_note = if report.dry_run { " (dry run)" } else { "" };
    let _ = writeln!(out, "rebar uninstall{mode_note}");
    let _ = writeln!(out);
    if report.targets.is_empty() {
        let _ = writeln!(
            out,
            "  No Antigravity, Claude Code, Codex, or OpenCode profiles detected."
        );
    } else {
        for item in &report.targets {
            let _ = writeln!(
                out,
                "  [{}] {} -> {}",
                item.action, item.label, item.plugin_dir
            );
            if let (Some(ref rp), Some(ref act)) = (&item.rules_path, &item.rules_action) {
                let _ = writeln!(out, "    - rules block ({act}): {rp}");
            }
            if let (Some(ref sp), Some(ref act)) = (&item.skill_path, &item.skill_action) {
                let _ = writeln!(out, "    - skill ({act}): {sp}");
            }
            if let (Some(ref pp), Some(ref act)) =
                (&item.opencode_plugin_path, &item.opencode_plugin_action)
            {
                let _ = writeln!(out, "    - opencode plugin ({act}): {pp}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_fake_binary(dir: &Path) -> PathBuf {
        let bin = dir.join("fake-rebar");
        fs::write(&bin, "#!/bin/sh\necho ok\n").unwrap();
        set_executable(&bin).unwrap();
        bin
    }

    #[test]
    fn auto_detects_antigravity_t3_claude_and_codex_profiles() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let gemini = home.join(".gemini");
        fs::create_dir_all(gemini.join("config")).unwrap();

        let t3 = home.join(".t3").join("userdata");
        let t3_profile_a = t3.join("providers/antigravity/ac0a3dfd12345678");
        let t3_profile_b = t3.join("providers/antigravity/ff99887766554433");
        let t3_non_profile = t3.join("providers/antigravity/empty-junk");
        fs::create_dir_all(t3_profile_a.join("config")).unwrap();
        fs::create_dir_all(t3_profile_b.join("antigravity-acp")).unwrap();
        fs::create_dir_all(&t3_non_profile).unwrap();

        // Default Claude Code + alternate profile + unrelated `.claude-mem` (no .claude.json).
        fs::write(home.join(".claude.json"), "{}\n").unwrap();
        fs::create_dir_all(home.join(".claude-kaena")).unwrap();
        fs::write(home.join(".claude-kaena/.claude.json"), "{}\n").unwrap();
        fs::create_dir_all(home.join(".claude-mem")).unwrap();

        // Codex CLI config.
        let codex = home.join(".codex");
        fs::create_dir_all(&codex).unwrap();
        fs::write(codex.join("config.toml"), "model = \"gpt-6\"\n").unwrap();

        // OpenCode config.
        let opencode = home.join(".config/opencode");
        fs::create_dir_all(&opencode).unwrap();
        fs::write(opencode.join("opencode.json"), "{}\n").unwrap();

        let roots = DiscoveryRoots {
            home_dir: Some(home.clone()),
            gemini_home: Some(gemini.clone()),
            t3_userdata: Some(t3),
            claude_config_dir: None,
            codex_home: Some(codex.clone()),
            opencode_config_dir: Some(opencode.clone()),
            user_bin_dir: Some(home.join(".local/bin")),
        };

        let all = discover_targets(&roots, TargetFilter::Auto, &[]);
        assert_eq!(all.len(), 7);
        assert_eq!(all[0].kind, TargetKind::Antigravity);
        assert_eq!(all[1].kind, TargetKind::Antigravity);
        assert_eq!(all[2].kind, TargetKind::Antigravity);
        assert_eq!(all[3].kind, TargetKind::Claude);
        assert_eq!(all[3].plugin_dir, home.join(".claude.json"));
        assert_eq!(all[4].kind, TargetKind::Claude);
        assert_eq!(all[4].plugin_dir, home.join(".claude-kaena/.claude.json"));
        assert_eq!(all[5].kind, TargetKind::Codex);
        assert_eq!(all[5].plugin_dir, codex.join("config.toml"));
        assert_eq!(all[6].kind, TargetKind::Opencode);
        assert_eq!(all[6].plugin_dir, opencode.join("opencode.json"));

        assert_eq!(
            discover_targets(&roots, TargetFilter::Antigravity, &[]).len(),
            3
        );
        assert_eq!(discover_targets(&roots, TargetFilter::Claude, &[]).len(), 2);
        assert_eq!(discover_targets(&roots, TargetFilter::Codex, &[]).len(), 1);
        assert_eq!(
            discover_targets(&roots, TargetFilter::Opencode, &[]).len(),
            1
        );
    }

    #[test]
    fn install_writes_all_harnesses_cleans_legacy_and_uninstalls_cleanly() {
        let tmp = TempDir::new().unwrap();
        let fake_bin = make_fake_binary(tmp.path());

        let home = tmp.path().join("home");
        let gemini = home.join(".gemini");
        let t3 = home.join(".t3/userdata");
        let t3_profile = t3.join("providers/antigravity/ac0a3dfd9999");
        let codex = home.join(".codex");
        let user_bin = home.join(".local/bin");
        fs::create_dir_all(gemini.join("config")).unwrap();
        fs::create_dir_all(t3_profile.join("config")).unwrap();
        fs::create_dir_all(&codex).unwrap();

        // Populate legacy Antigravity mcp_config + both legacy plugins (agy-devkit & agy-rebar).
        fs::write(
            t3_profile.join("config/mcp_config.json"),
            r#"{
  "mcpServers": {
    "agy-devkit": { "command": "bun", "args": [] },
    "dig": { "command": "node", "args": ["/tmp/dig.mjs"] }
  }
}
"#,
        )
        .unwrap();
        let legacy_devkit_dir = t3_profile.join("config/plugins/agy-devkit");
        let legacy_agy_rebar_dir = t3_profile.join("config/plugins/agy-rebar");
        fs::create_dir_all(&legacy_devkit_dir).unwrap();
        fs::create_dir_all(&legacy_agy_rebar_dir).unwrap();
        fs::write(legacy_devkit_dir.join("plugin.json"), "{}\n").unwrap();
        fs::write(legacy_agy_rebar_dir.join("plugin.json"), "{}\n").unwrap();

        // Legacy AGENTS.md symlink on T3, normal AGENTS.md on gemini (must NOT be removed!).
        let fake_repo_rule = tmp.path().join("agy-devkit/rules/devkit.md");
        fs::create_dir_all(fake_repo_rule.parent().unwrap()).unwrap();
        fs::write(&fake_repo_rule, "# rules\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&fake_repo_rule, t3_profile.join("AGENTS.md")).unwrap();
        fs::write(gemini.join("AGENTS.md"), "# user custom rules\n").unwrap();

        // Claude Code `~/.claude.json` with existing unrelated MCP server + legacy `agy-rebar`.
        fs::write(
            home.join(".claude.json"),
            r#"{
  "numStartups": 42,
  "mcpServers": {
    "dig": { "type": "stdio", "command": "node", "args": ["dig.js"] },
    "agy-rebar": { "type": "stdio", "command": "/old/agy-rebar", "args": [] }
  }
}
"#,
        )
        .unwrap();

        // Codex `~/.codex/config.toml` with comments, unrelated MCP servers, and legacy `[mcp_servers.agy-rebar]`.
        fs::write(
            codex.join("config.toml"),
            r#"# Keep this top comment
model = "gpt-6"

[mcp_servers.dig]
command = "/usr/bin/dig"
args = []

[mcp_servers.agy-rebar]
command = "/old/agy-rebar"
args = []

[mcp_servers.posthog]
url = "https://mcp.posthog.com/mcp"
"#,
        )
        .unwrap();

        let roots = DiscoveryRoots {
            home_dir: Some(home.clone()),
            gemini_home: Some(gemini.clone()),
            t3_userdata: Some(t3),
            claude_config_dir: None,
            codex_home: Some(codex.clone()),
            opencode_config_dir: None,
            user_bin_dir: Some(user_bin.clone()),
        };

        // Dry run must not mutate anything.
        let dry = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: false,
                with_rules: false,
                with_skill: true,
                opencode_plugin: true,
                dry_run: true,
                validate: false,
            },
        )
        .unwrap();
        assert_eq!(dry.targets.len(), 4);
        assert!(!user_bin.join(BINARY_FILENAME).exists());
        assert!(!gemini.join("config/plugins/rebar").exists());
        assert!(legacy_devkit_dir.exists());
        assert!(legacy_agy_rebar_dir.exists());

        // Real install with --clean-legacy across all 4 harnesses (default with_rules: false).
        let installed = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: true,
                with_rules: false,
                with_skill: true,
                opencode_plugin: true,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap();
        assert_eq!(installed.targets.len(), 4);
        assert!(installed.targets.iter().all(|t| t.action == "installed"));
        assert!(installed.targets.iter().all(|t| t.rules_action.is_none()));
        assert!(!home.join(".claude/CLAUDE.md").exists());
        assert!(!codex.join("AGENTS.md").exists());
        assert!(user_bin.join(BINARY_FILENAME).is_file());

        // Antigravity & T3 plugin bundles installed (all 11 lean tools eager + skill, no default rules wall);
        // legacy plugins & mcp entry cleaned.
        for plugin_dir in [
            gemini.join("config/plugins/rebar"),
            t3_profile.join("config/plugins/rebar"),
        ] {
            assert!(plugin_dir.join("plugin.json").is_file());
            assert!(plugin_dir.join("mcp_config.json").is_file());
            let mcp_doc: Value = serde_json::from_str(
                &fs::read_to_string(plugin_dir.join("mcp_config.json")).unwrap(),
            )
            .unwrap();
            let eager_tools = mcp_doc["mcpServers"]["tools"]["tools"].as_object().unwrap();
            assert_eq!(eager_tools.len(), 11);
            assert!(eager_tools
                .values()
                .all(|cfg| cfg.get("eager") == Some(&Value::Bool(true))));
            assert!(!plugin_dir.join("rules/AGENTS.md").exists());
            assert!(plugin_dir.join("skills/rebar/SKILL.md").is_file());
            assert!(plugin_dir.join("assets/logo.svg").is_file());
            assert!(plugin_dir.join("bin/launch.sh").is_file());
            assert!(plugin_dir.join("bin").join(BINARY_FILENAME).is_file());
        }
        assert!(home.join(".claude/skills/rebar/SKILL.md").is_file());
        assert!(codex.join("skills/rebar/SKILL.md").is_file());
        assert!(!legacy_devkit_dir.exists());
        assert!(!legacy_agy_rebar_dir.exists());
        assert!(gemini.join("AGENTS.md").is_file());
        #[cfg(unix)]
        assert!(fs::symlink_metadata(t3_profile.join("AGENTS.md")).is_err());

        // Verify Claude Code config preserved unrelated keys + `dig`, removed `agy-rebar`, added `rebar`.
        let claude_doc: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
        assert_eq!(claude_doc["numStartups"], 42);
        assert_eq!(claude_doc["mcpServers"]["dig"]["command"], "node");
        assert!(claude_doc["mcpServers"].get("agy-rebar").is_none());
        assert_eq!(
            claude_doc["mcpServers"]["rebar"]["command"],
            user_bin.join(BINARY_FILENAME).display().to_string()
        );
        assert_eq!(claude_doc["mcpServers"]["rebar"]["type"], "stdio");

        // Verify Codex config preserved comments + unrelated servers, removed `agy-rebar`, added `rebar`.
        let codex_toml = fs::read_to_string(codex.join("config.toml")).unwrap();
        assert!(codex_toml.contains("# Keep this top comment"));
        assert!(codex_toml.contains("[mcp_servers.dig]"));
        assert!(codex_toml.contains("[mcp_servers.posthog]"));
        assert!(!codex_toml.contains("[mcp_servers.agy-rebar]"));
        assert!(has_codex_mcp_server(&codex_toml, "rebar"));
        assert!(codex_toml.contains(&user_bin.join(BINARY_FILENAME).display().to_string()));

        // Re-running reports "updated" cleanly across all 4 harnesses.
        let updated = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: false,
                with_rules: false,
                with_skill: true,
                opencode_plugin: true,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap();
        assert!(updated.targets.iter().all(|t| t.action == "updated"));

        // Uninstall removes rebar from all 4 harnesses cleanly while preserving unrelated configs.
        let uninstalled = run_uninstall(
            &roots,
            &UninstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                dry_run: false,
            },
        )
        .unwrap();
        assert!(uninstalled.targets.iter().all(|t| t.action == "removed"));
        assert!(!gemini.join("config/plugins/rebar").exists());
        assert!(!t3_profile.join("config/plugins/rebar").exists());
        assert!(!has_claude_mcp_entry(&home.join(".claude.json"), "rebar"));
        assert!(has_claude_mcp_entry(&home.join(".claude.json"), "dig"));
        let codex_after = fs::read_to_string(codex.join("config.toml")).unwrap();
        assert!(!has_codex_mcp_server(&codex_after, "rebar"));
        assert!(has_codex_mcp_server(&codex_after, "dig"));
        assert!(codex_after.contains("[mcp_servers.posthog]"));
    }

    #[test]
    fn codex_toml_upsert_preserves_extra_keys_and_env_subtable() {
        let initial = r#"# header
[mcp_servers.rebar]
command = "/old/path"
args = ["--old"]
tool_timeout_sec = 900

[mcp_servers.rebar.env]
REBAR_STATS = "1"

[mcp_servers.other]
command = "other"
"#;
        let (updated, existed) = upsert_codex_mcp_server(initial, "rebar", "/new/bin/rebar");
        assert!(existed);
        assert!(updated.contains("# header"));
        assert!(updated.contains("command = \"/new/bin/rebar\""));
        assert!(updated.contains("args = []"));
        assert!(updated.contains("tool_timeout_sec = 900"));
        assert!(updated.contains("[mcp_servers.rebar.env]"));
        assert!(updated.contains("REBAR_STATS = \"1\""));
        assert!(updated.contains("[mcp_servers.other]"));

        let (removed_text, removed) = remove_codex_mcp_server(&updated, "rebar");
        assert!(removed);
        assert!(!removed_text.contains("[mcp_servers.rebar"));
        assert!(!removed_text.contains("REBAR_STATS"));
        assert!(removed_text.contains("[mcp_servers.other]"));
    }

    #[test]
    fn symlink_install_refuses_self_referential_binary() {
        let tmp = TempDir::new().unwrap();
        let config_dir = tmp.path().join("custom-config");
        let plugin_bin = config_dir.join("plugins/rebar/bin").join(BINARY_FILENAME);
        fs::create_dir_all(plugin_bin.parent().unwrap()).unwrap();
        fs::write(&plugin_bin, "#!/bin/sh\n").unwrap();

        let roots = DiscoveryRoots {
            home_dir: None,
            gemini_home: None,
            t3_userdata: None,
            claude_config_dir: None,
            codex_home: None,
            opencode_config_dir: None,
            user_bin_dir: None,
        };
        let err = run_install(
            &roots,
            &plugin_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![config_dir],
                symlink: true,
                clean_legacy: false,
                with_rules: false,
                with_skill: true,
                opencode_plugin: true,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("--symlink"));
    }

    #[test]
    fn opt_in_with_rules_is_marked_idempotent_preserves_personal_notes_and_uninstall_removes_it() {
        let tmp = TempDir::new().unwrap();
        let fake_bin = make_fake_binary(tmp.path());
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        let alt_claude = home.join(".claude-alt");
        let codex = home.join(".codex");
        let user_bin = home.join(".local/bin");

        fs::create_dir_all(&claude_dir).unwrap();
        fs::create_dir_all(&alt_claude).unwrap();
        fs::create_dir_all(&codex).unwrap();
        fs::write(home.join(".claude.json"), "{}\n").unwrap();
        fs::write(alt_claude.join(".claude.json"), "{}\n").unwrap();
        fs::write(codex.join("config.toml"), "model = \"gpt-6\"\n").unwrap();

        let personal_claude = "# My Claude Rules\n\nAlways write tests.\n";
        let personal_codex = "# My Codex Rules\n\nKeep diffs small.\n";
        fs::write(claude_dir.join("CLAUDE.md"), personal_claude).unwrap();
        fs::write(codex.join("AGENTS.md"), personal_codex).unwrap();
        // alt_claude has no pre-existing CLAUDE.md (verify uninstall removes the empty file cleanly).

        let roots = DiscoveryRoots {
            home_dir: Some(home.clone()),
            gemini_home: None,
            t3_userdata: None,
            claude_config_dir: None,
            codex_home: Some(codex.clone()),
            opencode_config_dir: None,
            user_bin_dir: Some(user_bin),
        };

        // 1. Dry-run with_rules must not mutate files.
        let dry = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: false,
                with_rules: true,
                with_skill: true,
                opencode_plugin: true,
                dry_run: true,
                validate: false,
            },
        )
        .unwrap();
        assert_eq!(dry.targets.len(), 3);
        assert!(dry
            .targets
            .iter()
            .all(|t| t.rules_action.as_deref() == Some("would add")));
        assert_eq!(
            fs::read_to_string(claude_dir.join("CLAUDE.md")).unwrap(),
            personal_claude
        );
        assert!(!alt_claude.join("CLAUDE.md").exists());

        // 2. Real install with_rules adds marked blocks cleanly.
        let added = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: false,
                with_rules: true,
                with_skill: true,
                opencode_plugin: true,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap();
        assert!(added
            .targets
            .iter()
            .all(|t| t.rules_action.as_deref() == Some("added")));

        let claude_after = fs::read_to_string(claude_dir.join("CLAUDE.md")).unwrap();
        assert!(claude_after.starts_with(personal_claude.trim_end()));
        assert!(claude_after.contains(RULES_BLOCK_START));
        assert!(claude_after.contains("ToolSearch"));
        assert!(claude_after.contains(CLAUDE_TOOL_HINT));
        assert!(!claude_after.contains("select:mcp__rebar__"));
        assert!(claude_after.contains(EMBEDDED_RULES_MD.trim()));
        assert!(claude_after.contains(RULES_BLOCK_END));

        let codex_after = fs::read_to_string(codex.join("AGENTS.md")).unwrap();
        assert!(codex_after.starts_with(personal_codex.trim_end()));
        assert!(codex_after.contains(RULES_BLOCK_START));
        assert!(codex_after.contains(RULES_BLOCK_END));
        assert!(codex_after.contains(&render_managed_rules_block(EMBEDDED_RULES_MD)));
        assert!(codex_after.contains("Rebar (optional)"));
        assert!(codex_after.contains("Use native tools for routine edits"));
        assert!(!codex_after.contains("Choose Rebar when"));
        assert!(!codex_after.contains("ToolSearch"));
        assert!(!codex_after.contains("After code edits run"));

        assert!(alt_claude.join("CLAUDE.md").is_file());

        // 3. Re-running with_rules is strictly idempotent.
        let rerun = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: false,
                with_rules: true,
                with_skill: true,
                opencode_plugin: true,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap();
        assert!(rerun
            .targets
            .iter()
            .all(|t| t.rules_action.as_deref() == Some("unchanged")));
        assert_eq!(
            fs::read_to_string(claude_dir.join("CLAUDE.md")).unwrap(),
            claude_after
        );

        // 4. Updating an older block in place preserves text before AND after it.
        let with_trailer =
            format!("# Top\n\n{RULES_BLOCK_START}\nold rules\n{RULES_BLOCK_END}\n\n# Bottom\n");
        let (updated_doc, act) = upsert_managed_rules_block(&with_trailer, "new rules").unwrap();
        assert_eq!(act, RulesBlockAction::Updated);
        assert_eq!(
            updated_doc,
            format!("# Top\n\n{RULES_BLOCK_START}\nnew rules\n{RULES_BLOCK_END}\n\n# Bottom\n")
        );

        // 5. Malformed single marker is rejected without modifying disk.
        let malformed = format!("# Keep\n{RULES_BLOCK_START}\nmissing end\n");
        assert!(upsert_managed_rules_block(&malformed, "new").is_err());
        assert!(remove_managed_rules_block(&malformed).is_err());

        // 6. Default install (with_rules: false) automatically strips stale managed rules blocks
        // while preserving personal instructions verbatim and keeping the on-demand skill installed.
        let stripped_by_default = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: false,
                with_rules: false,
                with_skill: true,
                opencode_plugin: true,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap();
        assert!(stripped_by_default
            .targets
            .iter()
            .all(|t| t.rules_action.as_deref() == Some("removed")));
        assert_eq!(
            fs::read_to_string(claude_dir.join("CLAUDE.md")).unwrap(),
            personal_claude
        );
        assert_eq!(
            fs::read_to_string(codex.join("AGENTS.md")).unwrap(),
            personal_codex
        );
        assert!(!alt_claude.join("CLAUDE.md").exists());
        assert!(claude_dir.join("skills/rebar/SKILL.md").is_file());
        assert!(codex.join("skills/rebar/SKILL.md").is_file());

        // 7. Re-add opt-in rules, then uninstall removes both managed rules blocks and skills cleanly.
        let _ = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: false,
                with_rules: true,
                with_skill: true,
                opencode_plugin: true,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap();
        let uninstalled = run_uninstall(
            &roots,
            &UninstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                dry_run: false,
            },
        )
        .unwrap();
        assert!(uninstalled
            .targets
            .iter()
            .all(|t| t.rules_action.as_deref() == Some("removed")));
        assert!(uninstalled
            .targets
            .iter()
            .all(|t| t.skill_action.as_deref() == Some("removed")));
        assert_eq!(
            fs::read_to_string(claude_dir.join("CLAUDE.md")).unwrap(),
            personal_claude
        );
        assert_eq!(
            fs::read_to_string(codex.join("AGENTS.md")).unwrap(),
            personal_codex
        );
        assert!(!alt_claude.join("CLAUDE.md").exists());
        assert!(!claude_dir.join("skills/rebar").exists());
        assert!(!codex.join("skills/rebar").exists());
    }

    #[cfg(unix)]
    #[test]
    fn clean_legacy_removes_chained_t3_agents_symlink() {
        let tmp = TempDir::new().unwrap();
        let fake_bin = make_fake_binary(tmp.path());

        let gemini = tmp.path().join(".gemini");
        let t3 = tmp.path().join(".t3/userdata");
        let t3_profile = t3.join("providers/antigravity/ac0a3dfd9999");
        fs::create_dir_all(gemini.join("config")).unwrap();
        fs::create_dir_all(t3_profile.join("config")).unwrap();

        let fake_repo_rule = tmp.path().join("agy-devkit/rules/devkit.md");
        fs::create_dir_all(fake_repo_rule.parent().unwrap()).unwrap();
        fs::write(&fake_repo_rule, "# rules\n").unwrap();

        // Chain: t3/AGENTS.md -> ~/.gemini/AGENTS.md -> .../agy-devkit/rules/devkit.md
        std::os::unix::fs::symlink(&fake_repo_rule, gemini.join("AGENTS.md")).unwrap();
        std::os::unix::fs::symlink(gemini.join("AGENTS.md"), t3_profile.join("AGENTS.md")).unwrap();

        let roots = DiscoveryRoots {
            home_dir: None,
            gemini_home: Some(gemini.clone()),
            t3_userdata: Some(t3),
            claude_config_dir: None,
            codex_home: None,
            opencode_config_dir: None,
            user_bin_dir: None,
        };
        let report = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: true,
                with_rules: false,
                with_skill: true,
                opencode_plugin: true,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap();

        assert_eq!(report.targets.len(), 2);
        assert!(report.targets[0].cleaned_legacy_agents_symlink);
        assert!(report.targets[1].cleaned_legacy_agents_symlink);
        assert!(fs::symlink_metadata(gemini.join("AGENTS.md")).is_err());
        assert!(fs::symlink_metadata(t3_profile.join("AGENTS.md")).is_err());
    }

    #[test]
    fn opencode_install_preserves_settings_permissions_rules_and_uninstalls_cleanly() {
        let tmp = TempDir::new().unwrap();
        let fake_bin = make_fake_binary(tmp.path());
        let home = tmp.path().join("home");
        let opencode = home.join(".config/opencode");
        let user_bin = home.join(".local/bin");
        fs::create_dir_all(&opencode).unwrap();

        let opencode_json = opencode.join("opencode.json");
        let agents_md = opencode.join("AGENTS.md");
        fs::write(
            &opencode_json,
            r#"{
  "plugins": ["opencode-claude-auth@3.0.0"],
  "mcp": {
    "servers": {
      "dig": {
        "type": "local",
        "command": ["node", "/tmp/dig.mjs", "mcp"]
      },
      "agy-rebar": {
        "type": "local",
        "command": ["/old/agy-rebar"]
      }
    }
  }
}
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&opencode_json).unwrap().permissions();
            perms.set_mode(0o600);
            fs::set_permissions(&opencode_json, perms).unwrap();
        }
        let personal_agents = "<!-- dig:routing:start -->\n## Dig\n<!-- dig:routing:end -->\n";
        fs::write(&agents_md, personal_agents).unwrap();

        let roots = DiscoveryRoots {
            home_dir: Some(home.clone()),
            gemini_home: None,
            t3_userdata: None,
            claude_config_dir: None,
            codex_home: None,
            opencode_config_dir: Some(opencode.clone()),
            user_bin_dir: Some(user_bin.clone()),
        };

        // 1. Dry run leaves opencode.json and AGENTS.md untouched.
        let dry = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Opencode,
                profiles: vec![],
                symlink: false,
                clean_legacy: true,
                with_rules: true,
                with_skill: true,
                opencode_plugin: true,
                dry_run: true,
                validate: false,
            },
        )
        .unwrap();
        assert_eq!(dry.targets.len(), 1);
        assert_eq!(dry.targets[0].kind, TargetKind::Opencode);
        assert_eq!(dry.targets[0].action, "would install");
        assert_eq!(dry.targets[0].rules_action.as_deref(), Some("would add"));
        assert_eq!(
            dry.targets[0].opencode_plugin_action.as_deref(),
            Some("would install")
        );
        assert!(dry.targets[0].cleaned_legacy_mcp);
        assert!(!has_opencode_mcp_entry(&opencode_json, PLUGIN_NAME));
        assert!(!opencode.join("plugins/rebar").exists());
        assert_eq!(fs::read_to_string(&agents_md).unwrap(), personal_agents);

        // 2. Real install registers rebar, cleans legacy, adds rules, installs server+TUI plugin, preserves plugins/dig/0600.
        let installed = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Opencode,
                profiles: vec![],
                symlink: false,
                clean_legacy: true,
                with_rules: true,
                with_skill: true,
                opencode_plugin: true,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap();
        assert_eq!(installed.targets[0].action, "installed");
        assert!(installed.targets[0].cleaned_legacy_mcp);
        assert_eq!(installed.targets[0].rules_action.as_deref(), Some("added"));
        assert_eq!(
            installed.targets[0].opencode_plugin_action.as_deref(),
            Some("installed")
        );
        assert!(opencode.join("plugins/rebar/shared.js").is_file());
        assert!(opencode.join("plugins/rebar/server.js").is_file());
        assert!(opencode.join("plugins/rebar/tui.js").is_file());
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(&opencode_json).unwrap()).unwrap();
        assert_eq!(doc["plugins"][0], "opencode-claude-auth@3.0.0");
        assert_eq!(doc["mcp"]["servers"]["dig"]["type"], "local");
        assert!(doc["mcp"]["servers"].get("agy-rebar").is_none());
        let expected_bin = user_bin.join(BINARY_FILENAME).display().to_string();
        assert_eq!(doc["mcp"]["servers"]["rebar"]["type"], "local");
        assert_eq!(
            doc["mcp"]["servers"]["rebar"]["command"],
            json!([expected_bin, "serve"])
        );
        assert_eq!(
            doc["mcp"]["servers"]["rebar"]["timeout"]["execution"],
            OPENCODE_DEFAULT_EXECUTION_TIMEOUT_MS
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&opencode_json).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let profiles = inspect_profiles(&roots);
        assert_eq!(profiles.len(), 1);
        assert!(profiles[0].plugin_installed);
        assert!(!profiles[0].plugin_disabled_in_config);
        assert!(profiles[0].rules_installed);
        assert!(profiles[0].skill_installed);
        assert!(profiles[0].opencode_plugin_installed);
        // 3. Re-install preserves user-customized keys (e.g. codemode: false, disabled: true) and warns if disabled.
        let mut customized = doc;
        customized["mcp"]["servers"]["rebar"]["codemode"] = Value::Bool(false);
        customized["mcp"]["servers"]["rebar"]["disabled"] = Value::Bool(true);
        customized["mcp"]["servers"]["rebar"]["timeout"] = json!({ "execution": 60000 });
        fs::write(
            &opencode_json,
            serde_json::to_string_pretty(&customized).unwrap(),
        )
        .unwrap();

        let disabled_profiles = inspect_profiles(&roots);
        assert!(disabled_profiles[0].plugin_disabled_in_config);

        let rerun = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Opencode,
                profiles: vec![],
                symlink: false,
                clean_legacy: false,
                with_rules: true,
                with_skill: true,
                opencode_plugin: true,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap();
        assert_eq!(rerun.targets[0].action, "updated");
        assert_eq!(rerun.targets[0].rules_action.as_deref(), Some("unchanged"));
        assert_eq!(
            rerun.targets[0].opencode_plugin_action.as_deref(),
            Some("unchanged")
        );
        assert!(rerun.targets[0]
            .warnings
            .iter()
            .any(|w| w.contains("disabled")));
        let doc_after: Value =
            serde_json::from_str(&fs::read_to_string(&opencode_json).unwrap()).unwrap();
        assert_eq!(doc_after["mcp"]["servers"]["rebar"]["codemode"], false);
        assert_eq!(doc_after["mcp"]["servers"]["rebar"]["disabled"], true);
        assert_eq!(
            doc_after["mcp"]["servers"]["rebar"]["timeout"]["execution"],
            60000
        );

        // 4. Uninstall removes only mcp.servers.rebar and the managed rules block, preserving dig & personal AGENTS.md.
        let uninstalled = run_uninstall(
            &roots,
            &UninstallOptions {
                target: TargetFilter::Opencode,
                profiles: vec![],
                dry_run: false,
            },
        )
        .unwrap();
        assert_eq!(uninstalled.targets[0].action, "removed");
        assert_eq!(
            uninstalled.targets[0].rules_action.as_deref(),
            Some("removed")
        );
        assert_eq!(
            uninstalled.targets[0].opencode_plugin_action.as_deref(),
            Some("removed")
        );
        assert!(!opencode.join("plugins/rebar").exists());
        let doc_final: Value =
            serde_json::from_str(&fs::read_to_string(&opencode_json).unwrap()).unwrap();
        assert!(doc_final["mcp"]["servers"].get("rebar").is_none());
        assert_eq!(doc_final["mcp"]["servers"]["dig"]["type"], "local");
        assert_eq!(fs::read_to_string(&agents_md).unwrap(), personal_agents);
    }
}
