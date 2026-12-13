//! Shared configuration management for Rebar (`~/.config/rebar/config.json` and
//! optional per-project `.rebar/config.json` overrides).

use std::fmt::{self, Write as _};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::types::{RebarError, RebarResult};

/// Environment variable overriding the global Rebar config file path.
pub const REBAR_CONFIG_PATH_ENV: &str = "REBAR_CONFIG_PATH";

/// Default maximum number of edited files automatically checked per OpenCode edit/patch.
pub const DEFAULT_AUTO_DIAGNOSTICS_MAX_FILES: usize = 4;

/// Maximum permitted value for `opencode.auto_diagnostics_max_files`.
pub const MAX_AUTO_DIAGNOSTICS_MAX_FILES: usize = 20;

/// Default Rebar MCP tools pinned into OpenCode's Code Mode catalog (all 11 lean tools).
pub const DEFAULT_CODEMODE_PIN_TOOLS: &[&str] = &[
    "open_workspace",
    "close_workspace",
    "eval",
    "result_read",
    "lsp",
    "lsp_rename",
    "ast_grep",
    "ast_edit",
    "snapshot_read",
    "block_edit",
    "undo",
];

/// Scope for reading or mutating configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigScope {
    /// User-global config (`~/.config/rebar/config.json` or `REBAR_CONFIG_PATH`).
    Global,
    /// Project-local override (`<project>/.rebar/config.json`).
    Project(PathBuf),
}

/// Severity threshold for OpenCode auto-injected post-edit LSP diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverityFilter {
    /// Inject compiler/type errors (plus broken-LSP / blocked-target notices).
    #[default]
    Error,
    /// Inject errors and warnings.
    Warning,
    /// Inject errors, warnings, info, and hints.
    All,
}

impl fmt::Display for DiagnosticSeverityFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Error => f.write_str("error"),
            Self::Warning => f.write_str("warning"),
            Self::All => f.write_str("all"),
        }
    }
}

impl FromStr for DiagnosticSeverityFilter {
    type Err = RebarError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "error" | "errors" => Ok(Self::Error),
            "warning" | "warnings" | "warn" => Ok(Self::Warning),
            "all" | "info" | "hint" => Ok(Self::All),
            other => Err(RebarError::InvalidInput(format!(
                "Invalid diagnostics severity '{other}'; expected one of: error, warning, all."
            ))),
        }
    }
}

/// Enforcement mode for OpenCode pre-tool guardrails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuardrailMode {
    /// Allow the call and append a `<rebar-guardrail>` reminder pointing to Rebar's safer tool.
    #[default]
    Warn,
    /// Reject the risky call in `execute.before` and instruct the agent to use Rebar's tool instead.
    Block,
}

impl fmt::Display for GuardrailMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Warn => f.write_str("warn"),
            Self::Block => f.write_str("block"),
        }
    }
}

impl FromStr for GuardrailMode {
    type Err = RebarError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "warn" | "warning" => Ok(Self::Warn),
            "block" | "deny" | "strict" => Ok(Self::Block),
            other => Err(RebarError::InvalidInput(format!(
                "Invalid guardrail mode '{other}'; expected one of: warn, block."
            ))),
        }
    }
}

/// Pre-tool guardrail settings for the OpenCode plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuardrailsConfig {
    /// Master switch for pre-tool guardrails.
    pub enabled: bool,
    /// Whether guardrails warn after the call (`warn`) or block before execution (`block`).
    pub mode: GuardrailMode,
    /// Guard against bulk in-place shell renames (`sed -i`, `perl -pi`, `xargs sed`) on code files.
    pub shell_bulk_rename: bool,
    /// Guard against `edit(replaceAll: true)` used to rename code identifiers.
    pub edit_replace_all: bool,
}

impl Default for GuardrailsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: GuardrailMode::Warn,
            shell_bulk_rename: true,
            edit_replace_all: true,
        }
    }
}

/// Session context and compaction hook settings for the OpenCode plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionContextConfig {
    /// Master switch for opt-in compaction context injection (off by default).
    pub enabled: bool,
    /// Preserve active Rebar `workspace` handle across compaction when enabled.
    pub preserve_workspace_handle: bool,
    /// Include a 1-line summary of healthy LSP servers on compaction when enabled.
    pub inject_lsp_status: bool,
}

/// OpenCode Code Mode integration settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CodeModeConfig {
    /// Rebar MCP tool names pinned into OpenCode's always-visible Code Mode catalog.
    pub pin_tools: Vec<String>,
}

impl Default for CodeModeConfig {
    fn default() -> Self {
        Self {
            pin_tools: DEFAULT_CODEMODE_PIN_TOOLS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }
}

/// OpenCode plugin settings stored under `opencode` in Rebar's configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpencodeConfig {
    /// Master switch for the OpenCode plugin's runtime hooks (slash commands remain available).
    pub plugin_enabled: bool,
    /// Automatically run Rebar LSP diagnostics after OpenCode's native `edit`, `write`, and `patch`.
    pub auto_diagnostics: bool,
    /// Minimum severity included in auto-injected diagnostics (`error`, `warning`, or `all`).
    pub auto_diagnostics_severity: DiagnosticSeverityFilter,
    /// Maximum number of edited code files checked per multi-file `patch` (1..=20).
    pub auto_diagnostics_max_files: usize,
    /// Pre-tool guardrail settings.
    pub guardrails: GuardrailsConfig,
    /// Session context & compaction hook settings.
    pub session_context: SessionContextConfig,
    /// OpenCode Code Mode tool-pinning settings.
    pub codemode: CodeModeConfig,
}

impl Default for OpencodeConfig {
    fn default() -> Self {
        Self {
            plugin_enabled: true,
            auto_diagnostics: true,
            auto_diagnostics_severity: DiagnosticSeverityFilter::Error,
            auto_diagnostics_max_files: DEFAULT_AUTO_DIAGNOSTICS_MAX_FILES,
            guardrails: GuardrailsConfig::default(),
            session_context: SessionContextConfig::default(),
            codemode: CodeModeConfig::default(),
        }
    }
}

/// Root Rebar configuration document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RebarConfig {
    /// OpenCode plugin behavior and hook toggles.
    pub opencode: OpencodeConfig,
}

/// Metadata describing one supported configuration key.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ConfigKeySpec {
    pub key: &'static str,
    pub aliases: &'static [&'static str],
    pub value_type: &'static str,
    pub description: &'static str,
}

/// All supported Rebar configuration keys in stable display order.
pub const CONFIG_KEY_SPECS: &[ConfigKeySpec] = &[
    ConfigKeySpec {
        key: "opencode.plugin_enabled",
        aliases: &["enabled", "plugin", "plugin-enabled", "opencode.enabled"],
        value_type: "bool",
        description: "Master switch for OpenCode plugin hooks (slash commands stay available)",
    },
    ConfigKeySpec {
        key: "opencode.auto_diagnostics",
        aliases: &[
            "diagnostics",
            "auto-diagnostics",
            "auto_diagnostics",
            "opencode.diagnostics",
        ],
        value_type: "bool",
        description: "Auto-inject Rebar LSP diagnostics after native edit/write/patch",
    },
    ConfigKeySpec {
        key: "opencode.auto_diagnostics_severity",
        aliases: &[
            "diagnostics-severity",
            "severity",
            "auto-diagnostics-severity",
        ],
        value_type: "error|warning|all",
        description: "Minimum severity included in auto-injected post-edit diagnostics",
    },
    ConfigKeySpec {
        key: "opencode.auto_diagnostics_max_files",
        aliases: &["diagnostics-max-files", "max-files", "auto-diagnostics-max-files"],
        value_type: "1..=20",
        description: "Maximum edited code files checked per patch call",
    },
    ConfigKeySpec {
        key: "opencode.guardrails.enabled",
        aliases: &["guardrails", "guardrails-enabled", "opencode.guardrails"],
        value_type: "bool",
        description: "Enable pre-tool guardrails for risky bulk shell/edit renames",
    },
    ConfigKeySpec {
        key: "opencode.guardrails.mode",
        aliases: &["guardrails-mode", "guardrail-mode", "mode"],
        value_type: "warn|block",
        description: "Guardrail enforcement mode (warn after call, or block before call)",
    },
    ConfigKeySpec {
        key: "opencode.guardrails.shell_bulk_rename",
        aliases: &["shell-rename", "shell-bulk-rename", "guardrails.shell_bulk_rename"],
        value_type: "bool",
        description: "Guard against bulk in-place shell renames (sed -i / perl -pi) on code files",
    },
    ConfigKeySpec {
        key: "opencode.guardrails.edit_replace_all",
        aliases: &["edit-replace-all", "replace-all", "guardrails.edit_replace_all"],
        value_type: "bool",
        description: "Guard against edit(replaceAll: true) identifier renames on code files",
    },
    ConfigKeySpec {
        key: "opencode.session_context.enabled",
        aliases: &["context", "session-context", "opencode.session_context"],
        value_type: "bool",
        description: "Enable session context and compaction hooks",
    },
    ConfigKeySpec {
        key: "opencode.session_context.preserve_workspace_handle",
        aliases: &[
            "workspace-handle",
            "preserve-handle",
            "preserve-workspace-handle",
        ],
        value_type: "bool",
        description: "Preserve active Rebar workspace handle across turns and compaction",
    },
    ConfigKeySpec {
        key: "opencode.session_context.inject_lsp_status",
        aliases: &["lsp-status", "inject-lsp-status"],
        value_type: "bool",
        description: "Inject healthy workspace LSP server summary into session system context",
    },
    ConfigKeySpec {
        key: "opencode.codemode.pin_tools",
        aliases: &["pin-tools", "codemode-pin", "codemode.pin_tools"],
        value_type: "list<tool>",
        description: "Rebar MCP tools pinned into OpenCode's Code Mode catalog (comma-separated, none, or default)",
    },
];

/// Summary of resolved configuration and its backing files.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigReport {
    pub global_path: String,
    pub global_exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
    pub project_exists: bool,
    pub config: RebarConfig,
}

/// Outcome of a single `set` / `toggle` mutation.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigMutationOutcome {
    pub path: String,
    pub scope: String,
    pub key: String,
    pub previous: Value,
    pub value: Value,
}

/// Resolve the default user-global config file path (`~/.config/rebar/config.json`).
#[must_use]
pub fn default_global_config_path() -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os(REBAR_CONFIG_PATH_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(override_path));
    }
    #[cfg(windows)]
    {
        dirs::config_dir()
            .map(|d| d.join("rebar").join("config.json"))
            .or_else(|| {
                dirs::home_dir().map(|h| h.join(".config").join("rebar").join("config.json"))
            })
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(|d| PathBuf::from(d).join("rebar").join("config.json"))
            .or_else(|| {
                dirs::home_dir().map(|h| h.join(".config").join("rebar").join("config.json"))
            })
    }
}

/// Resolve the project-local config file path for `project_dir`.
///
/// Prefers `<project>/.rebar/config.json`, falling back to an existing `<project>/.rebar.json`
/// if present and `.rebar/config.json` does not yet exist.
#[must_use]
pub fn resolve_project_config_path(project_dir: &Path) -> PathBuf {
    let preferred = project_dir.join(".rebar").join("config.json");
    if preferred.is_file() {
        return preferred;
    }
    let alt = project_dir.join(".rebar.json");
    if alt.is_file() {
        return alt;
    }
    preferred
}

/// Resolve a canonical config key from either its full dot-path or a friendly alias.
///
/// # Errors
/// Returns [`RebarError::InvalidInput`] if `raw_key` does not match any known config key.
pub fn resolve_config_key(raw_key: &str) -> RebarResult<&'static str> {
    let normalized = raw_key.trim().to_ascii_lowercase().replace('-', "_");
    let raw_lower = raw_key.trim().to_ascii_lowercase();
    for spec in CONFIG_KEY_SPECS {
        if spec.key == raw_lower || spec.key == normalized {
            return Ok(spec.key);
        }
        if spec
            .aliases
            .iter()
            .any(|alias| *alias == raw_lower || alias.replace('-', "_") == normalized)
        {
            return Ok(spec.key);
        }
    }
    let valid_keys: Vec<&str> = CONFIG_KEY_SPECS.iter().map(|s| s.key).collect();
    Err(RebarError::InvalidInput(format!(
        "Unknown config key '{raw_key}'. Valid keys: {}",
        valid_keys.join(", ")
    )))
}

fn read_json_object_if_exists(path: &Path) -> RebarResult<Option<Value>> {
    let raw = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if raw.trim().is_empty() {
        return Ok(Some(Value::Object(Map::new())));
    }
    let val: Value = serde_json::from_str(&raw).map_err(|err| {
        RebarError::InvalidInput(format!(
            "Failed to parse rebar config {}: {err}",
            path.display()
        ))
    })?;
    if !val.is_object() {
        return Err(RebarError::InvalidInput(format!(
            "Rebar config {} must be a JSON object.",
            path.display()
        )));
    }
    Ok(Some(val))
}

fn deep_merge_json(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            for (k, v) in overlay_map {
                match base_map.get_mut(&k) {
                    Some(existing) if existing.is_object() && v.is_object() => {
                        deep_merge_json(existing, v);
                    }
                    _ => {
                        base_map.insert(k, v);
                    }
                }
            }
        }
        (target, replacement) => *target = replacement,
    }
}

fn write_atomic_private_json(path: &Path, doc: &Value) -> RebarResult<()> {
    let parent = path.parent().ok_or_else(|| {
        RebarError::InvalidInput(format!("Invalid config path: {}", path.display()))
    })?;
    fs::create_dir_all(parent)?;
    let mut rendered = serde_json::to_string_pretty(doc)?;
    rendered.push('\n');

    let tmp = parent.join(format!(".rebar-cfg-{}", Uuid::new_v4().simple()));
    let existing_perms = fs::metadata(path).ok().map(|m| m.permissions());

    let write_res = (|| -> RebarResult<()> {
        fs::write(&tmp, &rendered)?;
        if let Some(perms) = existing_perms {
            let _ = fs::set_permissions(&tmp, perms);
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(&tmp)?.permissions();
                perms.set_mode(0o600);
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

/// Load effective configuration by merging defaults, `global_path`, and optional `project_dir`.
///
/// # Errors
/// Returns an error if an existing config file cannot be read or fails JSON/schema parsing.
pub fn load_effective_config(
    global_path: &Path,
    project_dir: Option<&Path>,
) -> RebarResult<ConfigReport> {
    let mut merged = serde_json::to_value(RebarConfig::default())?;
    let global_val = read_json_object_if_exists(global_path)?;
    let global_exists = global_val.is_some();
    if let Some(val) = global_val {
        deep_merge_json(&mut merged, val);
    }

    let (project_path, project_exists) = if let Some(dir) = project_dir {
        let path = resolve_project_config_path(dir);
        let project_val = read_json_object_if_exists(&path)?;
        let exists = project_val.is_some();
        if let Some(val) = project_val {
            deep_merge_json(&mut merged, val);
        }
        (Some(path.display().to_string()), exists)
    } else {
        (None, false)
    };

    let mut config: RebarConfig = serde_json::from_value(merged).map_err(|err| {
        RebarError::InvalidInput(format!("Invalid rebar configuration value: {err}"))
    })?;
    config.opencode.auto_diagnostics_max_files = config
        .opencode
        .auto_diagnostics_max_files
        .clamp(1, MAX_AUTO_DIAGNOSTICS_MAX_FILES);

    Ok(ConfigReport {
        global_path: global_path.display().to_string(),
        global_exists,
        project_path,
        project_exists,
        config,
    })
}

/// Read a single key's effective value from [`RebarConfig`].
///
/// # Errors
/// Returns [`RebarError::InvalidInput`] if `raw_key` is unknown.
pub fn get_config_value(config: &RebarConfig, raw_key: &str) -> RebarResult<(&'static str, Value)> {
    let key = resolve_config_key(raw_key)?;
    let val = match key {
        "opencode.plugin_enabled" => Value::Bool(config.opencode.plugin_enabled),
        "opencode.auto_diagnostics" => Value::Bool(config.opencode.auto_diagnostics),
        "opencode.auto_diagnostics_severity" => {
            Value::String(config.opencode.auto_diagnostics_severity.to_string())
        }
        "opencode.auto_diagnostics_max_files" => {
            Value::from(config.opencode.auto_diagnostics_max_files)
        }
        "opencode.guardrails.enabled" => Value::Bool(config.opencode.guardrails.enabled),
        "opencode.guardrails.mode" => Value::String(config.opencode.guardrails.mode.to_string()),
        "opencode.guardrails.shell_bulk_rename" => {
            Value::Bool(config.opencode.guardrails.shell_bulk_rename)
        }
        "opencode.guardrails.edit_replace_all" => {
            Value::Bool(config.opencode.guardrails.edit_replace_all)
        }
        "opencode.session_context.enabled" => Value::Bool(config.opencode.session_context.enabled),
        "opencode.session_context.preserve_workspace_handle" => {
            Value::Bool(config.opencode.session_context.preserve_workspace_handle)
        }
        "opencode.session_context.inject_lsp_status" => {
            Value::Bool(config.opencode.session_context.inject_lsp_status)
        }
        "opencode.codemode.pin_tools" => serde_json::to_value(&config.opencode.codemode.pin_tools)?,
        _ => return Err(RebarError::Internal(format!("Unhandled config key: {key}"))),
    };
    Ok((key, val))
}

fn parse_bool_value(raw: &str) -> RebarResult<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" | "enable" | "enabled" => Ok(true),
        "false" | "0" | "no" | "off" | "disable" | "disabled" => Ok(false),
        other => Err(RebarError::InvalidInput(format!(
            "Invalid boolean value '{other}'; expected true/false (or on/off)."
        ))),
    }
}

fn parse_pin_tools_value(raw: &str) -> RebarResult<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed == "[]"
    {
        return Ok(Vec::new());
    }
    if trimmed.eq_ignore_ascii_case("default") {
        return Ok(DEFAULT_CODEMODE_PIN_TOOLS
            .iter()
            .map(|s| (*s).to_string())
            .collect());
    }
    let items: Vec<String> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed).map_err(|err| {
            RebarError::InvalidInput(format!("Invalid JSON array for pin_tools: {err}"))
        })?
    } else {
        trimmed
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };

    let mut deduped = Vec::with_capacity(items.len());
    for item in items {
        let valid = crate::stats::CATALOG_TOOLS.contains(&item.as_str());
        if !valid {
            return Err(RebarError::InvalidInput(format!(
                "Unknown rebar tool '{item}' in pin_tools. Valid tools: {}",
                crate::stats::CATALOG_TOOLS.join(", ")
            )));
        }
        if !deduped.contains(&item) {
            deduped.push(item);
        }
    }
    Ok(deduped)
}

fn parse_typed_value(canonical_key: &str, raw_value: &str) -> RebarResult<Value> {
    match canonical_key {
        "opencode.plugin_enabled"
        | "opencode.auto_diagnostics"
        | "opencode.guardrails.enabled"
        | "opencode.guardrails.shell_bulk_rename"
        | "opencode.guardrails.edit_replace_all"
        | "opencode.session_context.enabled"
        | "opencode.session_context.preserve_workspace_handle"
        | "opencode.session_context.inject_lsp_status" => {
            Ok(Value::Bool(parse_bool_value(raw_value)?))
        }
        "opencode.auto_diagnostics_severity" => {
            let parsed = DiagnosticSeverityFilter::from_str(raw_value)?;
            Ok(Value::String(parsed.to_string()))
        }
        "opencode.auto_diagnostics_max_files" => {
            let parsed: usize = raw_value.trim().parse().map_err(|_| {
                RebarError::InvalidInput(format!(
                    "Invalid integer '{raw_value}' for {canonical_key}; expected 1..={MAX_AUTO_DIAGNOSTICS_MAX_FILES}."
                ))
            })?;
            if parsed == 0 || parsed > MAX_AUTO_DIAGNOSTICS_MAX_FILES {
                return Err(RebarError::InvalidInput(format!(
                    "{canonical_key} must be between 1 and {MAX_AUTO_DIAGNOSTICS_MAX_FILES} (got {parsed})."
                )));
            }
            Ok(Value::from(parsed))
        }
        "opencode.guardrails.mode" => {
            let parsed = GuardrailMode::from_str(raw_value)?;
            Ok(Value::String(parsed.to_string()))
        }
        "opencode.codemode.pin_tools" => {
            let tools = parse_pin_tools_value(raw_value)?;
            Ok(serde_json::to_value(tools)?)
        }
        _ => Err(RebarError::Internal(format!(
            "Unhandled config key: {canonical_key}"
        ))),
    }
}

fn set_json_dot_path(doc: &mut Value, dot_path: &str, value: Value) -> RebarResult<()> {
    let parts: Vec<&str> = dot_path.split('.').collect();
    let mut current = doc;
    for part in &parts[..parts.len().saturating_sub(1)] {
        let obj = current.as_object_mut().ok_or_else(|| {
            RebarError::InvalidInput(format!(
                "Cannot traverse non-object field '{part}' while setting '{dot_path}'."
            ))
        })?;
        current = obj
            .entry((*part).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    if let Some(leaf) = parts.last() {
        let obj = current.as_object_mut().ok_or_else(|| {
            RebarError::InvalidInput(format!(
                "Parent of '{dot_path}' in config file is not a JSON object."
            ))
        })?;
        obj.insert((*leaf).to_string(), value);
    }
    Ok(())
}

fn resolve_target_path(global_path: &Path, scope: &ConfigScope) -> (PathBuf, &'static str) {
    match scope {
        ConfigScope::Global => (global_path.to_path_buf(), "global"),
        ConfigScope::Project(dir) => (resolve_project_config_path(dir), "project"),
    }
}

/// Set a single config key in either the global or project config file.
///
/// # Errors
/// Returns an error if the key or value is invalid or disk I/O fails.
pub fn set_config_value(
    global_path: &Path,
    scope: &ConfigScope,
    raw_key: &str,
    raw_value: &str,
) -> RebarResult<ConfigMutationOutcome> {
    let key = resolve_config_key(raw_key)?;
    let parsed_value = parse_typed_value(key, raw_value)?;
    let project_dir = match scope {
        ConfigScope::Global => None,
        ConfigScope::Project(dir) => Some(dir.as_path()),
    };
    let effective_before = load_effective_config(global_path, project_dir)?;
    let (_, previous) = get_config_value(&effective_before.config, key)?;

    let (target_path, scope_label) = resolve_target_path(global_path, scope);
    let mut doc = match read_json_object_if_exists(&target_path)? {
        Some(existing) => existing,
        None => match scope {
            ConfigScope::Global => serde_json::to_value(RebarConfig::default())?,
            ConfigScope::Project(_) => Value::Object(Map::new()),
        },
    };
    set_json_dot_path(&mut doc, key, parsed_value.clone())?;
    write_atomic_private_json(&target_path, &doc)?;

    Ok(ConfigMutationOutcome {
        path: target_path.display().to_string(),
        scope: scope_label.to_string(),
        key: key.to_string(),
        previous,
        value: parsed_value,
    })
}

/// Toggle a boolean config key in either the global or project config file.
///
/// # Errors
/// Returns [`RebarError::InvalidInput`] if `raw_key` is unknown or not a boolean key.
pub fn toggle_config_value(
    global_path: &Path,
    scope: &ConfigScope,
    raw_key: &str,
) -> RebarResult<ConfigMutationOutcome> {
    let key = resolve_config_key(raw_key)?;
    let project_dir = match scope {
        ConfigScope::Global => None,
        ConfigScope::Project(dir) => Some(dir.as_path()),
    };
    let effective_before = load_effective_config(global_path, project_dir)?;
    let (_, previous) = get_config_value(&effective_before.config, key)?;
    let Some(curr_bool) = previous.as_bool() else {
        return Err(RebarError::InvalidInput(format!(
            "Config key '{key}' is not a boolean (current value: {previous}). Use `rebar config set {key} <value>` instead."
        )));
    };
    let next_str = if curr_bool { "false" } else { "true" };
    set_config_value(global_path, scope, key, next_str)
}

/// Reset either the global config (writing defaults) or a project override (removing override file).
///
/// # Errors
/// Returns an error if disk I/O fails.
pub fn reset_config(global_path: &Path, scope: &ConfigScope) -> RebarResult<(String, String)> {
    let (target_path, scope_label) = resolve_target_path(global_path, scope);
    match scope {
        ConfigScope::Global => {
            let default_doc = serde_json::to_value(RebarConfig::default())?;
            write_atomic_private_json(&target_path, &default_doc)?;
            Ok((
                target_path.display().to_string(),
                format!("reset {scope_label} config to defaults"),
            ))
        }
        ConfigScope::Project(_) => {
            if target_path.exists() {
                fs::remove_file(&target_path)?;
                Ok((
                    target_path.display().to_string(),
                    "removed project config override".to_string(),
                ))
            } else {
                Ok((
                    target_path.display().to_string(),
                    "no project config override existed".to_string(),
                ))
            }
        }
    }
}

fn format_value_inline(value: &Value) -> String {
    match value {
        Value::Bool(b) => b.to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(items) => {
            if items.is_empty() {
                "[]".to_string()
            } else {
                items
                    .iter()
                    .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        other => other.to_string(),
    }
}

/// Format a [`ConfigReport`] for human-readable CLI or OpenCode slash-command output.
#[must_use]
pub fn format_config_report(report: &ConfigReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "rebar {} config", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(
        out,
        "Global config:  {} ({})",
        report.global_path,
        if report.global_exists {
            "present"
        } else {
            "using defaults"
        }
    );
    if let Some(ref proj) = report.project_path {
        let _ = writeln!(
            out,
            "Project config: {} ({})",
            proj,
            if report.project_exists {
                "override active"
            } else {
                "none"
            }
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "OpenCode plugin settings:");
    for spec in CONFIG_KEY_SPECS {
        let val = get_config_value(&report.config, spec.key)
            .map(|(_, v)| format_value_inline(&v))
            .unwrap_or_else(|_| "?".to_string());
        let _ = writeln!(out, "  {:<50} = {}", spec.key, val);
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "Quick commands:");
    let _ = writeln!(out, "  rebar config toggle opencode.auto_diagnostics");
    let _ = writeln!(out, "  rebar config toggle opencode.guardrails.enabled");
    let _ = writeln!(out, "  rebar config set opencode.guardrails.mode block");
    let _ = writeln!(out, "  rebar config set opencode.codemode.pin_tools none");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn defaults_aliases_mutations_project_merge_and_reset_work() {
        let tmp = TempDir::new().unwrap();
        let global_path = tmp.path().join("global/config.json");
        let project_dir = tmp.path().join("repo");
        fs::create_dir_all(&project_dir).unwrap();

        // 1. Missing files load clean defaults.
        let initial = load_effective_config(&global_path, Some(&project_dir)).unwrap();
        assert!(!initial.global_exists);
        assert!(!initial.project_exists);
        assert!(initial.config.opencode.plugin_enabled);
        assert!(initial.config.opencode.auto_diagnostics);
        assert_eq!(
            initial.config.opencode.auto_diagnostics_severity,
            DiagnosticSeverityFilter::Error
        );
        assert_eq!(initial.config.opencode.auto_diagnostics_max_files, 4);
        assert!(initial.config.opencode.guardrails.enabled);
        assert_eq!(initial.config.opencode.guardrails.mode, GuardrailMode::Warn);
        assert!(!initial.config.opencode.session_context.enabled);
        assert!(
            !initial
                .config
                .opencode
                .session_context
                .preserve_workspace_handle
        );
        assert!(!initial.config.opencode.session_context.inject_lsp_status);
        assert_eq!(initial.config.opencode.codemode.pin_tools.len(), 11);
        assert_eq!(
            initial.config.opencode.codemode.pin_tools,
            DEFAULT_CODEMODE_PIN_TOOLS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );

        // 2. Toggle via short alias writes global config with 0600 perms.
        let toggled =
            toggle_config_value(&global_path, &ConfigScope::Global, "diagnostics").unwrap();
        assert_eq!(toggled.key, "opencode.auto_diagnostics");
        assert_eq!(toggled.previous, Value::Bool(true));
        assert_eq!(toggled.value, Value::Bool(false));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&global_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // 3. Project override merges cleanly over global config without overwriting global.
        let proj_set = set_config_value(
            &global_path,
            &ConfigScope::Project(project_dir.clone()),
            "guardrails-mode",
            "block",
        )
        .unwrap();
        assert_eq!(proj_set.key, "opencode.guardrails.mode");
        assert_eq!(proj_set.value, Value::String("block".to_string()));

        let merged = load_effective_config(&global_path, Some(&project_dir)).unwrap();
        assert!(merged.global_exists);
        assert!(merged.project_exists);
        assert!(!merged.config.opencode.auto_diagnostics);
        assert_eq!(merged.config.opencode.guardrails.mode, GuardrailMode::Block);

        // Global-only view still sees default `warn` for guardrails.mode.
        let global_only = load_effective_config(&global_path, None).unwrap();
        assert_eq!(
            global_only.config.opencode.guardrails.mode,
            GuardrailMode::Warn
        );

        // 4. Setting pin_tools supports comma-separated list, `none`, `default`, and rejects bogus tool names.
        let pins = set_config_value(
            &global_path,
            &ConfigScope::Global,
            "pin-tools",
            "lsp,lsp_rename,lsp",
        )
        .unwrap();
        assert_eq!(pins.value, serde_json::json!(["lsp", "lsp_rename"]));
        assert!(set_config_value(
            &global_path,
            &ConfigScope::Global,
            "pin-tools",
            "nonexistent_tool"
        )
        .is_err());
        let cleared =
            set_config_value(&global_path, &ConfigScope::Global, "pin-tools", "none").unwrap();
        assert_eq!(cleared.value, serde_json::json!([]));

        // 5. Non-boolean toggle and out-of-range integer return clear errors.
        assert!(
            toggle_config_value(&global_path, &ConfigScope::Global, "guardrails-mode").is_err()
        );
        assert!(set_config_value(&global_path, &ConfigScope::Global, "max-files", "0").is_err());
        assert!(set_config_value(&global_path, &ConfigScope::Global, "max-files", "99").is_err());

        // 6. Reset project override deletes override file; reset global restores defaults.
        reset_config(&global_path, &ConfigScope::Project(project_dir.clone())).unwrap();
        assert!(!resolve_project_config_path(&project_dir).exists());
        reset_config(&global_path, &ConfigScope::Global).unwrap();
        let final_report = load_effective_config(&global_path, Some(&project_dir)).unwrap();
        assert_eq!(final_report.config, RebarConfig::default());
        let formatted = format_config_report(&final_report);
        assert!(formatted.contains("opencode.auto_diagnostics"));
        assert!(formatted.contains("opencode.guardrails.mode"));
    }
}
