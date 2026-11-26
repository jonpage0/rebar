use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command as StdCommand;

use clap::ValueEnum;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::types::{RebarError, RebarResult};

pub const PLUGIN_NAME: &str = "agy-rebar";
pub const LEGACY_PLUGIN_NAME: &str = "agy-devkit";

const EMBEDDED_PLUGIN_JSON: &str = include_str!("../packaging/plugin.json");
const EMBEDDED_MCP_CONFIG_JSON: &str = include_str!("../packaging/mcp_config.json");
const EMBEDDED_LAUNCH_SH: &str = include_str!("../packaging/bin/launch.sh");
const EMBEDDED_RULES_AGENTS_MD: &str = include_str!("../packaging/rules/AGENTS.md");
const EMBEDDED_README_MD: &str = include_str!("../packaging/README.md");
const EMBEDDED_LOGO_SVG: &str = include_str!("../packaging/assets/logo.svg");

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetFilter {
    /// Auto-detect installed Antigravity CLI/App and T3 Code profiles.
    Auto,
    /// Install into stock Antigravity (~/.gemini/config) plus every detected T3 Code profile.
    All,
    /// Target only stock Antigravity (~/.gemini/config).
    Antigravity,
    /// Target only T3 Code Antigravity provider profiles (~/.t3/userdata/providers/antigravity/*/config).
    T3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetKind {
    Antigravity,
    T3,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstallTarget {
    pub kind: TargetKind,
    pub label: String,
    pub config_dir: PathBuf,
    pub plugin_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct DiscoveryRoots {
    pub gemini_home: Option<PathBuf>,
    pub t3_userdata: Option<PathBuf>,
}

impl DiscoveryRoots {
    pub fn from_env() -> Self {
        let home = dirs::home_dir();
        let gemini_home = std::env::var_os("GEMINI_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".gemini")));
        let t3_userdata = std::env::var_os("T3_USERDATA_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".t3").join("userdata")));
        Self {
            gemini_home,
            t3_userdata,
        }
    }
}

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub target: TargetFilter,
    pub profiles: Vec<PathBuf>,
    pub symlink: bool,
    pub clean_legacy: bool,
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
    pub legacy_devkit_plugin: bool,
    pub legacy_mcp_entry: bool,
    pub legacy_agents_symlink: Option<String>,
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
    pub cleaned_legacy_plugin: bool,
    pub cleaned_legacy_mcp: bool,
    pub cleaned_legacy_agents_symlink: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallReport {
    pub version: String,
    pub source_binary: String,
    pub dry_run: bool,
    pub targets: Vec<TargetInstallOutcome>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TargetUninstallOutcome {
    pub kind: TargetKind,
    pub label: String,
    pub plugin_dir: String,
    pub action: String,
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

/// Discover Antigravity CLI/App and T3 Code Antigravity provider config directories.
pub fn discover_targets(
    roots: &DiscoveryRoots,
    filter: TargetFilter,
    custom_profiles: &[PathBuf],
) -> Vec<InstallTarget> {
    let mut targets = Vec::new();
    let mut seen = BTreeSet::new();

    let mut push_unique = |kind: TargetKind, label: String, config_dir: PathBuf| {
        let key = dedup_key(&config_dir);
        if seen.insert(key) {
            let plugin_dir = config_dir.join("plugins").join(PLUGIN_NAME);
            targets.push(InstallTarget {
                kind,
                label,
                config_dir,
                plugin_dir,
            });
        }
    };

    // Custom profiles always apply first when explicitly requested.
    for profile in custom_profiles {
        let resolved = if profile.is_absolute() {
            profile.clone()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(profile))
                .unwrap_or_else(|_| profile.clone())
        };
        let label = format!("custom ({})", resolved.display());
        push_unique(TargetKind::Custom, label, resolved);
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
    let include_t3 = matches!(
        filter,
        TargetFilter::Auto | TargetFilter::All | TargetFilter::T3
    );

    if include_antigravity {
        if let Some(ref gemini_home) = roots.gemini_home {
            let config_dir = gemini_home.join("config");
            let detected = gemini_home.is_dir() || config_dir.is_dir();
            if detected || filter != TargetFilter::Auto {
                push_unique(
                    TargetKind::Antigravity,
                    "antigravity (~/.gemini/config)".to_string(),
                    config_dir,
                );
            }
        }
    }

    if include_t3 {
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
                    let label = format!("t3-code ({})", short_profile_id(name));
                    push_unique(TargetKind::T3, label, profile_dir.join("config"));
                }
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
            servers.contains_key(PLUGIN_NAME) || servers.contains_key(LEGACY_PLUGIN_NAME)
        })
}

fn has_legacy_devkit_plugin(config_dir: &Path) -> bool {
    config_dir.join("plugins").join(LEGACY_PLUGIN_NAME).exists()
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
/// transitively) to a legacy `agy-devkit/rules/devkit.md` or `agy-rebar/rules/rebar.md` file.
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
    if (rendered.contains("agy-devkit") && rendered.ends_with("rules/devkit.md"))
        || (rendered.contains("agy-rebar") && rendered.ends_with("rules/rebar.md"))
    {
        Some(agents_md)
    } else {
        None
    }
}

/// Inspect all detected Antigravity and T3 Code profiles (used by `agy-rebar doctor`).
pub fn inspect_profiles(roots: &DiscoveryRoots) -> Vec<ProfileStatus> {
    discover_targets(roots, TargetFilter::Auto, &[])
        .into_iter()
        .map(|target| {
            let plugin_installed = target.plugin_dir.join("plugin.json").is_file();
            let plugin_disabled_in_config = is_plugin_disabled_in_config(&target.config_dir);
            let legacy_devkit_plugin = has_legacy_devkit_plugin(&target.config_dir);
            let legacy_mcp_entry = has_legacy_mcp_entry(&target.config_dir);
            let legacy_agents_symlink = find_legacy_agents_symlink(&target.config_dir)
                .map(|p| p.display().to_string());
            ProfileStatus {
                kind: target.kind,
                label: target.label,
                config_dir: target.config_dir.display().to_string(),
                plugin_dir: target.plugin_dir.display().to_string(),
                plugin_installed,
                plugin_disabled_in_config,
                legacy_devkit_plugin,
                legacy_mcp_entry,
                legacy_agents_symlink,
            }
        })
        .collect()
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
    let parent = path
        .parent()
        .ok_or_else(|| RebarError::InvalidInput(format!("Invalid file path: {}", path.display())))?;
    let tmp = parent.join(format!(".agy-rebar-tmp-{}", Uuid::new_v4().simple()));
    let existing_perms = fs::metadata(path).ok().map(|m| m.permissions());

    let write_res = (|| -> RebarResult<()> {
        fs::write(&tmp, contents)?;
        if let Some(perms) = existing_perms {
            let _ = fs::set_permissions(&tmp, perms);
        }
        fs::rename(&tmp, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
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
            let removed_current = servers.remove(PLUGIN_NAME).is_some();
            let removed_legacy = servers.remove(LEGACY_PLUGIN_NAME).is_some();
            removed_current || removed_legacy
        });

    if !removed {
        return Ok(false);
    }

    let mut rendered = serde_json::to_string_pretty(&doc)?;
    rendered.push('\n');
    write_atomic_text(&mcp_path, &rendered)?;
    Ok(true)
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

fn install_single_target(
    target: &InstallTarget,
    source_binary: &Path,
    options: &InstallOptions,
    legacy_agents: Option<PathBuf>,
) -> RebarResult<TargetInstallOutcome> {
    let canonical_source = fs::canonicalize(source_binary).unwrap_or_else(|_| source_binary.to_path_buf());
    let dest_binary_final = target.plugin_dir.join("bin").join(PLUGIN_NAME);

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
    let legacy_devkit_plugin = has_legacy_devkit_plugin(&target.config_dir);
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

    if options.dry_run {
        if legacy_devkit_plugin && !options.clean_legacy {
            warnings.push(format!(
                "Legacy `{LEGACY_PLUGIN_NAME}` plugin detected at {}/plugins/{LEGACY_PLUGIN_NAME} (pass --clean-legacy to remove it and avoid duplicate servers).",
                target.config_dir.display()
            ));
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
                    "Legacy rules symlink detected at {} (pass --clean-legacy to remove it; the plugin ships its own rules/AGENTS.md).",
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
            cleaned_legacy_plugin: legacy_devkit_plugin && options.clean_legacy,
            cleaned_legacy_mcp: legacy_mcp && options.clean_legacy,
            cleaned_legacy_agents_symlink: legacy_agents.is_some() && options.clean_legacy,
            warnings,
        });
    }

    let plugins_dir = target.config_dir.join("plugins");
    fs::create_dir_all(&plugins_dir)?;

    let stage_dir = plugins_dir.join(format!(".{PLUGIN_NAME}-stage-{}", Uuid::new_v4().simple()));
    let stage_res = (|| -> RebarResult<()> {
        fs::create_dir_all(stage_dir.join("bin"))?;
        fs::create_dir_all(stage_dir.join("rules"))?;
        fs::create_dir_all(stage_dir.join("assets"))?;

        fs::write(stage_dir.join("plugin.json"), EMBEDDED_PLUGIN_JSON)?;
        fs::write(stage_dir.join("mcp_config.json"), EMBEDDED_MCP_CONFIG_JSON)?;
        fs::write(stage_dir.join("rules/AGENTS.md"), EMBEDDED_RULES_AGENTS_MD)?;
        fs::write(stage_dir.join("README.md"), EMBEDDED_README_MD)?;
        fs::write(stage_dir.join("assets/logo.svg"), EMBEDDED_LOGO_SVG)?;

        let launch_path = stage_dir.join("bin/launch.sh");
        fs::write(&launch_path, EMBEDDED_LAUNCH_SH)?;
        set_executable(&launch_path)?;

        let staged_bin = stage_dir.join("bin").join(PLUGIN_NAME);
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

    let mut cleaned_legacy_plugin = false;
    if legacy_devkit_plugin {
        let legacy_plugin_dir = target.config_dir.join("plugins").join(LEGACY_PLUGIN_NAME);
        if options.clean_legacy {
            fs::remove_dir_all(&legacy_plugin_dir)?;
            cleaned_legacy_plugin = true;
        } else {
            warnings.push(format!(
                "Legacy `{LEGACY_PLUGIN_NAME}` plugin still exists at {} (re-run with --clean-legacy to remove the old plugin directory).",
                legacy_plugin_dir.display()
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
                "Legacy rules symlink still exists at {} (re-run with --clean-legacy to remove it; the plugin already bundles rules/AGENTS.md).",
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
        cleaned_legacy_plugin,
        cleaned_legacy_mcp,
        cleaned_legacy_agents_symlink,
        warnings,
    })
}

/// Install the standalone `agy-rebar` Antigravity plugin into all selected/detected profiles.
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
            "No Antigravity or T3 Code profiles were detected. Pass `--target antigravity` to initialize ~/.gemini/config or `--profile <config-dir>` to specify a directory."
                .to_string(),
        ));
    }

    // Resolve legacy AGENTS.md symlinks across all targets BEFORE mutating any
    // profile so chained symlinks (e.g. T3 AGENTS.md -> ~/.gemini/AGENTS.md ->
    // agy-devkit/rules/devkit.md) are still identified even after the first link is removed.
    let predetected_agents: Vec<Option<PathBuf>> = targets
        .iter()
        .map(|target| find_legacy_agents_symlink(&target.config_dir))
        .collect();

    let mut outcomes = Vec::with_capacity(targets.len());
    for (target, legacy_agents) in targets.iter().zip(predetected_agents) {
        outcomes.push(install_single_target(
            target,
            source_binary,
            options,
            legacy_agents,
        )?);
    }

    Ok(InstallReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        source_binary: source_binary.display().to_string(),
        dry_run: options.dry_run,
        targets: outcomes,
    })
}

/// Uninstall the `agy-rebar` Antigravity plugin from all selected/detected profiles.
pub fn run_uninstall(
    roots: &DiscoveryRoots,
    options: &UninstallOptions,
) -> RebarResult<UninstallReport> {
    let targets = discover_targets(roots, options.target, &options.profiles);
    let mut outcomes = Vec::with_capacity(targets.len());

    for target in &targets {
        let existed = target.plugin_dir.exists();
        let action = if !existed {
            "not installed".to_string()
        } else if options.dry_run {
            "would remove".to_string()
        } else {
            fs::remove_dir_all(&target.plugin_dir)?;
            "removed".to_string()
        };

        outcomes.push(TargetUninstallOutcome {
            kind: target.kind,
            label: target.label.clone(),
            plugin_dir: target.plugin_dir.display().to_string(),
            action,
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
    let _ = writeln!(out, "agy-rebar {} install{mode_note}", report.version);
    let _ = writeln!(out, "Source binary: {}", report.source_binary);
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
        if item.cleaned_legacy_plugin {
            let _ = writeln!(
                out,
                "    - {} legacy `{LEGACY_PLUGIN_NAME}` plugin from {}/plugins/{LEGACY_PLUGIN_NAME}",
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
                "    - {} legacy standalone `mcpServers` entry from {}/mcp_config.json",
                if report.dry_run {
                    "would remove"
                } else {
                    "removed"
                },
                item.config_dir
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
        for warning in &item.warnings {
            let _ = writeln!(out, "    ! {warning}");
        }
    }

    if !report.dry_run {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "Start a fresh Antigravity or T3 Code thread to load `agy-rebar_tools`."
        );
    }

    out
}

pub fn format_uninstall_report(report: &UninstallReport) -> String {
    let mut out = String::new();
    let mode_note = if report.dry_run { " (dry run)" } else { "" };
    let _ = writeln!(out, "agy-rebar uninstall{mode_note}");
    let _ = writeln!(out);
    if report.targets.is_empty() {
        let _ = writeln!(out, "  No Antigravity or T3 Code profiles detected.");
    } else {
        for item in &report.targets {
            let _ = writeln!(out, "  [{}] {} -> {}", item.action, item.label, item.plugin_dir);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_fake_binary(dir: &Path) -> PathBuf {
        let bin = dir.join("fake-agy-rebar");
        fs::write(&bin, "#!/bin/sh\necho ok\n").unwrap();
        set_executable(&bin).unwrap();
        bin
    }

    #[test]
    fn auto_detects_antigravity_and_t3_code_profiles() {
        let tmp = TempDir::new().unwrap();
        let gemini = tmp.path().join(".gemini");
        fs::create_dir_all(gemini.join("config")).unwrap();

        let t3 = tmp.path().join(".t3").join("userdata");
        let t3_profile_a = t3.join("providers/antigravity/ac0a3dfd12345678");
        let t3_profile_b = t3.join("providers/antigravity/ff99887766554433");
        let t3_non_profile = t3.join("providers/antigravity/empty-junk");
        fs::create_dir_all(t3_profile_a.join("config")).unwrap();
        fs::create_dir_all(t3_profile_b.join("antigravity-acp")).unwrap();
        fs::create_dir_all(&t3_non_profile).unwrap();

        let roots = DiscoveryRoots {
            gemini_home: Some(gemini.clone()),
            t3_userdata: Some(t3),
        };

        let all = discover_targets(&roots, TargetFilter::Auto, &[]);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].kind, TargetKind::Antigravity);
        assert_eq!(all[0].config_dir, gemini.join("config"));
        assert_eq!(all[1].kind, TargetKind::T3);
        assert_eq!(all[1].label, "t3-code (ac0a3dfd)");
        assert_eq!(all[1].config_dir, t3_profile_a.join("config"));
        assert_eq!(all[2].kind, TargetKind::T3);
        assert_eq!(all[2].label, "t3-code (ff998877)");
        assert_eq!(all[2].config_dir, t3_profile_b.join("config"));

        let t3_only = discover_targets(&roots, TargetFilter::T3, &[]);
        assert_eq!(t3_only.len(), 2);
        assert!(t3_only.iter().all(|t| t.kind == TargetKind::T3));

        let agy_only = discover_targets(&roots, TargetFilter::Antigravity, &[]);
        assert_eq!(agy_only.len(), 1);
        assert_eq!(agy_only[0].kind, TargetKind::Antigravity);
    }

    #[test]
    fn install_writes_complete_plugin_and_cleans_legacy_config_safely() {
        let tmp = TempDir::new().unwrap();
        let fake_bin = make_fake_binary(tmp.path());

        let gemini = tmp.path().join(".gemini");
        let t3 = tmp.path().join(".t3/userdata");
        let t3_profile = t3.join("providers/antigravity/ac0a3dfd9999");
        fs::create_dir_all(gemini.join("config")).unwrap();
        fs::create_dir_all(t3_profile.join("config")).unwrap();

        // Populate legacy mcp_config.json with both agy-devkit and an unrelated server (dig).
        let legacy_mcp = r#"{
  "mcpServers": {
    "agy-devkit": {
      "command": "/Users/test/.bun/bin/bun",
      "args": ["/tmp/server.ts"]
    },
    "dig": {
      "command": "node",
      "args": ["/tmp/dig.mjs"]
    }
  }
}
"#;
        fs::write(t3_profile.join("config/mcp_config.json"), legacy_mcp).unwrap();
        // Populate a legacy `plugins/agy-devkit` directory on T3 profile to verify migration cleanup.
        let legacy_plugin_dir = t3_profile.join("config/plugins/agy-devkit");
        fs::create_dir_all(&legacy_plugin_dir).unwrap();
        fs::write(legacy_plugin_dir.join("plugin.json"), "{}\n").unwrap();

        // Create a legacy symlink to agy-devkit/rules/devkit.md on T3 profile
        // and a regular non-symlink AGENTS.md on gemini (which MUST NOT be removed!).
        let fake_repo_rule = tmp.path().join("agy-devkit/rules/devkit.md");
        fs::create_dir_all(fake_repo_rule.parent().unwrap()).unwrap();
        fs::write(&fake_repo_rule, "# rules\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&fake_repo_rule, t3_profile.join("AGENTS.md")).unwrap();
        fs::write(gemini.join("AGENTS.md"), "# user custom rules\n").unwrap();

        let roots = DiscoveryRoots {
            gemini_home: Some(gemini.clone()),
            t3_userdata: Some(t3),
        };

        // Dry run must not write anything.
        let dry = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: false,
                dry_run: true,
                validate: false,
            },
        )
        .unwrap();
        assert_eq!(dry.targets.len(), 2);
        assert!(!gemini.join("config/plugins/agy-rebar").exists());
        assert!(!t3_profile.join("config/plugins/agy-rebar").exists());
        assert!(legacy_plugin_dir.exists());
        assert!(dry.targets[1]
            .warnings
            .iter()
            .any(|w| w.contains("mcp_config.json")));
        assert!(dry.targets[1]
            .warnings
            .iter()
            .any(|w| w.contains("plugins/agy-devkit")));

        // Real install with --clean-legacy.
        let installed = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: true,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap();
        assert_eq!(installed.targets.len(), 2);
        assert_eq!(installed.targets[0].action, "installed");
        assert_eq!(installed.targets[1].action, "installed");
        assert!(installed.targets[1].cleaned_legacy_plugin);
        assert!(installed.targets[1].cleaned_legacy_mcp);
        #[cfg(unix)]
        assert!(installed.targets[1].cleaned_legacy_agents_symlink);
        assert!(!legacy_plugin_dir.exists());

        // Verify all plugin files exist on both Antigravity and T3 Code.
        for plugin_dir in [
            gemini.join("config/plugins/agy-rebar"),
            t3_profile.join("config/plugins/agy-rebar"),
        ] {
            assert!(plugin_dir.join("plugin.json").is_file());
            assert!(plugin_dir.join("mcp_config.json").is_file());
            assert!(plugin_dir.join("rules/AGENTS.md").is_file());
            assert!(plugin_dir.join("README.md").is_file());
            assert!(plugin_dir.join("assets/logo.svg").is_file());
            assert!(plugin_dir.join("bin/launch.sh").is_file());
            assert!(plugin_dir.join("bin/agy-rebar").is_file());
        }

        // Verify legacy agy-devkit was removed while unrelated `dig` was preserved.
        let updated_mcp: Value =
            serde_json::from_str(&fs::read_to_string(t3_profile.join("config/mcp_config.json")).unwrap())
                .unwrap();
        assert!(updated_mcp["mcpServers"].get("agy-devkit").is_none());
        assert_eq!(updated_mcp["mcpServers"]["dig"]["command"], "node");

        // Regular non-symlink AGENTS.md is untouched; legacy symlink was removed.
        assert!(gemini.join("AGENTS.md").is_file());
        #[cfg(unix)]
        assert!(fs::symlink_metadata(t3_profile.join("AGENTS.md")).is_err());

        // Re-running reports "updated" cleanly.
        let updated = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: true,
                clean_legacy: false,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap();
        assert!(updated.targets.iter().all(|t| t.action == "updated"));
        #[cfg(unix)]
        assert!(
            fs::symlink_metadata(t3_profile.join("config/plugins/agy-rebar/bin/agy-rebar"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // Uninstall removes both plugins cleanly.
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
        assert!(!gemini.join("config/plugins/agy-rebar").exists());
        assert!(!t3_profile.join("config/plugins/agy-rebar").exists());
    }

    #[test]
    fn symlink_install_refuses_self_referential_binary() {
        let tmp = TempDir::new().unwrap();
        let config_dir = tmp.path().join("custom-config");
        let plugin_bin = config_dir.join("plugins/agy-rebar/bin/agy-rebar");
        fs::create_dir_all(plugin_bin.parent().unwrap()).unwrap();
        fs::write(&plugin_bin, "#!/bin/sh\n").unwrap();

        let roots = DiscoveryRoots {
            gemini_home: None,
            t3_userdata: None,
        };
        let err = run_install(
            &roots,
            &plugin_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![config_dir],
                symlink: true,
                clean_legacy: false,
                dry_run: false,
                validate: false,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("--symlink"));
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
        std::os::unix::fs::symlink(gemini.join("AGENTS.md"), t3_profile.join("AGENTS.md"))
            .unwrap();

        let roots = DiscoveryRoots {
            gemini_home: Some(gemini.clone()),
            t3_userdata: Some(t3),
        };
        let report = run_install(
            &roots,
            &fake_bin,
            &InstallOptions {
                target: TargetFilter::Auto,
                profiles: vec![],
                symlink: false,
                clean_legacy: true,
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
}
