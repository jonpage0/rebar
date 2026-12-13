// Shared helpers for Rebar's OpenCode v2 plugin (zero external dependencies).
// Kept pure & side-effect-light so both server.js, tui.js, and unit tests can import it.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

export const DEFAULT_PIN_TOOLS = [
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

export const DEFAULT_CONFIG = {
  opencode: {
    plugin_enabled: true,
    auto_diagnostics: true,
    auto_diagnostics_severity: "error",
    auto_diagnostics_max_files: 4,
    guardrails: {
      enabled: true,
      mode: "warn",
      shell_bulk_rename: true,
      edit_replace_all: true,
    },
    session_context: {
      enabled: false,
      preserve_workspace_handle: false,
      inject_lsp_status: false,
    },
    codemode: {
      pin_tools: [...DEFAULT_PIN_TOOLS],
    },
  },
};

export const CODE_EXTENSIONS = new Set([
  ".ts",
  ".tsx",
  ".mts",
  ".cts",
  ".js",
  ".jsx",
  ".mjs",
  ".cjs",
  ".rs",
  ".py",
  ".pyi",
  ".go",
  ".c",
  ".h",
  ".cc",
  ".cpp",
  ".cxx",
  ".hpp",
  ".swift",
  ".zig",
]);

export function resolveGlobalConfigPath(env = process.env, homeDir = os.homedir()) {
  if (env.REBAR_CONFIG_PATH && env.REBAR_CONFIG_PATH.trim() !== "") {
    return env.REBAR_CONFIG_PATH.trim();
  }
  if (process.platform === "win32") {
    const appData = env.APPDATA || path.join(homeDir, "AppData", "Roaming");
    return path.join(appData, "rebar", "config.json");
  }
  const xdg =
    env.XDG_CONFIG_HOME && env.XDG_CONFIG_HOME.trim() !== ""
      ? env.XDG_CONFIG_HOME.trim()
      : path.join(homeDir, ".config");
  return path.join(xdg, "rebar", "config.json");
}

export function resolveProjectConfigPath(projectDir) {
  if (!projectDir) return null;
  const preferred = path.join(projectDir, ".rebar", "config.json");
  if (fs.existsSync(preferred)) return preferred;
  const alt = path.join(projectDir, ".rebar.json");
  if (fs.existsSync(alt)) return alt;
  return preferred;
}

function deepClone(obj) {
  return JSON.parse(JSON.stringify(obj));
}

function deepMerge(target, source) {
  if (!source || typeof source !== "object" || Array.isArray(source)) return target;
  for (const [k, v] of Object.entries(source)) {
    if (
      v &&
      typeof v === "object" &&
      !Array.isArray(v) &&
      target[k] &&
      typeof target[k] === "object" &&
      !Array.isArray(target[k])
    ) {
      deepMerge(target[k], v);
    } else if (v !== undefined) {
      target[k] = Array.isArray(v) ? [...v] : v;
    }
  }
  return target;
}

function readJsonSafe(filePath) {
  if (!filePath) return null;
  try {
    const raw = fs.readFileSync(filePath, "utf8");
    if (!raw.trim()) return {};
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : null;
  } catch {
    return null;
  }
}

export function loadEffectiveConfig(projectDir, env = process.env, homeDir = os.homedir()) {
  const globalPath = resolveGlobalConfigPath(env, homeDir);
  const projectPath = resolveProjectConfigPath(projectDir);
  const config = deepClone(DEFAULT_CONFIG);

  const globalDoc = readJsonSafe(globalPath);
  if (globalDoc) deepMerge(config, globalDoc);

  const projectDoc = readJsonSafe(projectPath);
  if (projectDoc) deepMerge(config, projectDoc);

  const maxFiles = Number(config.opencode?.auto_diagnostics_max_files);
  config.opencode.auto_diagnostics_max_files = Number.isFinite(maxFiles)
    ? Math.max(1, Math.min(20, Math.trunc(maxFiles)))
    : 4;

  return {
    globalPath,
    projectPath,
    config,
  };
}

export function resolveRebarBinary(env = process.env, homeDir = os.homedir()) {
  if (env.REBAR_BIN && env.REBAR_BIN.trim() !== "") {
    return env.REBAR_BIN.trim();
  }
  const binaryName = process.platform === "win32" ? "rebar.exe" : "rebar";
  const localBin = path.join(homeDir, ".local", "bin", binaryName);
  if (fs.existsSync(localBin)) {
    return localBin;
  }
  return binaryName;
}

export function runRebarCli(args, cwd, timeoutMs = 15000, env = process.env) {
  const bin = resolveRebarBinary(env);
  try {
    const stdout = execFileSync(bin, args, {
      cwd: cwd || undefined,
      encoding: "utf8",
      timeout: timeoutMs,
      stdio: ["ignore", "pipe", "pipe"],
      env,
    });
    return { ok: true, stdout: stdout.trim(), stderr: "" };
  } catch (err) {
    const stdout = typeof err?.stdout === "string" ? err.stdout.trim() : "";
    const stderr = typeof err?.stderr === "string" ? err.stderr.trim() : "";
    const message = stderr || stdout || (err instanceof Error ? err.message : String(err));
    return { ok: false, stdout, stderr, message };
  }
}

export function isCodeFilePath(filePath) {
  if (typeof filePath !== "string" || !filePath.trim()) return false;
  const ext = path.extname(filePath).toLowerCase();
  return CODE_EXTENSIONS.has(ext);
}

export function extractEditedFiles(toolName, input, workspaceDir, maxFiles = 4) {
  const rawPaths = [];
  if ((toolName === "edit" || toolName === "write") && input && typeof input === "object") {
    const p = input.path || input.filePath || input.file;
    if (typeof p === "string" && p.trim()) rawPaths.push(p.trim());
  } else if (toolName === "patch" && input && typeof input === "object") {
    const patchText = typeof input.patchText === "string" ? input.patchText : "";
    for (const line of patchText.split(/\r?\n/)) {
      const m = line.match(/^\*\*\*\s+(?:Update File|Add File|Move to):\s+(.+?)\s*$/);
      if (m && m[1]) rawPaths.push(m[1].trim());
    }
  }

  const out = [];
  const seen = new Set();
  for (const p of rawPaths) {
    // Strip OpenCode machine prefixes like "local:" if present; skip remote machines.
    let clean = p;
    const colonIdx = clean.indexOf(":");
    if (colonIdx > 1 && !path.isAbsolute(clean) && !/^[a-zA-Z]:[\\/]/.test(clean)) {
      const prefix = clean.slice(0, colonIdx);
      if (prefix === "local") {
        clean = clean.slice(colonIdx + 1);
      } else {
        continue;
      }
    }
    const resolved = workspaceDir && !path.isAbsolute(clean) ? path.resolve(workspaceDir, clean) : clean;
    if (!isCodeFilePath(resolved)) continue;
    if (seen.has(resolved)) continue;
    seen.add(resolved);
    out.push(resolved);
    if (out.length >= maxFiles) break;
  }
  return out;
}

const CODE_EXT_RE =
  /\.(?:tsx?|jsx?|mjs|cjs|mts|cts|rs|py|pyi|go|c|h|cc|cpp|cxx|hpp|swift|zig)\b/i;

export function detectShellBulkRename(command) {
  if (typeof command !== "string") return null;
  const cmd = command.trim();
  if (!cmd) return null;

  // Pattern 1: in-place `sed -i` substitution targeting code files or piped from rg/grep/find
  const hasSedInPlace = /\bsed\b[^\n;|&]*(?:\s-i\b|\s-i['".]|\s--in-place\b)/.test(cmd);
  const hasSedSubst = /\bs\/[^/\s]+\/[^/\n]*\//.test(cmd) || /\bs\|[^|\s]+\|[^|\n]*\|/.test(cmd);
  if (hasSedInPlace && hasSedSubst) {
    const targetsMultiple =
      /\b(?:xargs|find|rg|grep|fd)\b/.test(cmd) || /\*\.?(?:ts|tsx|js|jsx|rs|py|go|c|cpp|swift|zig)\b/i.test(cmd);
    if (targetsMultiple || CODE_EXT_RE.test(cmd)) {
      return {
        kind: "shell_bulk_rename",
        reason: "in-place `sed -i` substitution on source code files",
      };
    }
  }

  // Pattern 2: `perl -pi` / `perl -i -pe` substitution on code files
  const hasPerlInPlace = /\bperl\b[^\n;|&]*(?:\s-[a-zA-Z]*i[a-zA-Z]*\b)/.test(cmd);
  if (hasPerlInPlace && /\bs\/[^/\s]+\//.test(cmd)) {
    const targetsMultiple = /\b(?:xargs|find|rg|grep|fd)\b/.test(cmd) || /\*/.test(cmd);
    if (targetsMultiple || CODE_EXT_RE.test(cmd)) {
      return {
        kind: "shell_bulk_rename",
        reason: "in-place `perl -pi` substitution on source code files",
      };
    }
  }

  return null;
}

const IDENTIFIER_TOKEN_RE = /^[A-Za-z_][A-Za-z0-9_]*(?:\(\)?|\b)$/;

export function detectEditReplaceAllRename(input) {
  if (!input || typeof input !== "object") return null;
  if (input.replaceAll !== true) return null;
  const filePath = input.path || input.filePath || input.file;
  if (!isCodeFilePath(filePath)) return null;

  const oldStr = typeof input.oldString === "string" ? input.oldString.trim() : "";
  const newStr = typeof input.newString === "string" ? input.newString.trim() : "";
  if (!oldStr || !newStr || oldStr === newStr) return null;
  if (oldStr.includes("\n") || newStr.includes("\n")) return null;
  if (oldStr.length < 3 || oldStr.length > 80) return null;

  if (IDENTIFIER_TOKEN_RE.test(oldStr) && IDENTIFIER_TOKEN_RE.test(newStr)) {
    return {
      kind: "edit_replace_all",
      reason: `\`edit(replaceAll: true)\` renaming identifier \`${oldStr}\` -> \`${newStr}\` in \`${path.basename(filePath)}\``,
    };
  }
  return null;
}

export function extractWorkspaceHandle(result) {
  if (!result) return null;
  if (typeof result === "object" && typeof result.workspace === "string" && result.workspace) {
    return result.workspace;
  }
  const candidates = [];
  if (typeof result === "string") {
    candidates.push(result);
  } else if (typeof result === "object") {
    if (typeof result.output === "string") candidates.push(result.output);
    else if (result.output && typeof result.output === "object" && typeof result.output.workspace === "string") {
      return result.output.workspace;
    }
    if (typeof result.content === "string") candidates.push(result.content);
    else if (Array.isArray(result.content)) {
      for (const item of result.content) {
        if (item && typeof item === "object" && typeof item.text === "string") {
          candidates.push(item.text);
        }
      }
    }
  }

  for (const text of candidates) {
    const trimmed = text.trim();
    if (!trimmed) continue;
    const firstLine = trimmed.split(/\r?\n/, 1)[0].trim();
    for (const slice of [trimmed, firstLine]) {
      if (slice.startsWith("{") && slice.endsWith("}")) {
        try {
          const parsed = JSON.parse(slice);
          if (parsed && typeof parsed.workspace === "string" && parsed.workspace) {
            return parsed.workspace;
          }
        } catch {
          // continue
        }
      }
    }
    const m = trimmed.match(/"workspace"\s*:\s*"([^"]+)"/);
    if (m && m[1]) return m[1];
  }
  return null;
}

export function extractToolText(result) {
  if (!result) return "";
  if (typeof result === "string") return result;
  if (typeof result === "object") {
    if (Array.isArray(result.content)) {
      const joined = result.content
        .filter((c) => c && typeof c === "object" && typeof c.text === "string")
        .map((c) => c.text)
        .join("\n")
        .trim();
      if (joined) return joined;
    }
    if (typeof result.content === "string" && result.content.trim()) {
      return result.content.trim();
    }
    if (typeof result.output === "string" && result.output.trim()) {
      return result.output.trim();
    }
    if (result.output !== undefined && result.output !== null) {
      try {
        return JSON.stringify(result.output);
      } catch {
        return String(result.output);
      }
    }
  }
  return "";
}

export function filterAndFormatDiagnostics(rawText, severity = "error") {
  if (typeof rawText !== "string") return null;
  const text = rawText.trim();
  if (!text) return null;

  const lines = text.split(/\r?\n/);
  const failure = /(?:unchecked|cannot start|failed to start|broken|blocked by|not installed|timed out|pending flycheck|no language server found|no built-in language server mapping|file not found|results may be incomplete|not checked by)/i;
  const hasExplicitFailure = lines.some((line) => failure.test(line));
  if (!hasExplicitFailure && /^[^\n]*:\s*no issues(?:\s*\([^)]*\))?\s*$/i.test(text)) {
    return null;
  }

  if (severity === "all") {
    return text;
  }

  const kept = [];
  for (const line of lines) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    const isWarning = /\[warning\]/i.test(trimmed);
    const isInfoOrHint = /\[(?:info|information|hint)\]/i.test(trimmed);

    if (severity === "error") {
      if (isWarning || isInfoOrHint) continue;
      kept.push(line);
    } else if (severity === "warning") {
      if (isInfoOrHint) continue;
      kept.push(line);
    }
  }

  // If filtering removed every diagnostic line and only left a header like "file.ts (0 errors, 2 warnings):", suppress it.
  const hasDiagnosticOrFailure = kept.some(
    (line) =>
      /\[(?:error|warning|info|information|hint)\]/i.test(line) ||
      failure.test(line),
  );
  if (!hasDiagnosticOrFailure) {
    return null;
  }

  return kept.join("\n").trim();
}

export function appendNoticeToToolResult(result, notice) {
  if (!result || typeof result !== "object" || !notice) return;
  if (typeof result.content === "string") {
    result.content = result.content ? `${result.content}\n\n${notice}` : notice;
  } else if (Array.isArray(result.content)) {
    result.content = [...result.content, { type: "text", text: `\n\n${notice}` }];
  }
  if (typeof result.output === "string") {
    result.output = result.output ? `${result.output}\n\n${notice}` : notice;
  }
}

export function parseSlashArgs(raw) {
  if (typeof raw !== "string") return [];
  const tokens = [];
  let current = "";
  let quote = null;
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i];
    if (quote) {
      if (ch === quote) {
        quote = null;
      } else if (ch === "\\" && i + 1 < raw.length) {
        i += 1;
        current += raw[i];
      } else {
        current += ch;
      }
    } else if (ch === '"' || ch === "'") {
      quote = ch;
    } else if (/\s/.test(ch)) {
      if (current.length > 0) {
        tokens.push(current);
        current = "";
      }
    } else {
      current += ch;
    }
  }
  if (current.length > 0) tokens.push(current);
  return tokens;
}

export function formatDoctorLspSummary(doctorJson) {
  if (!doctorJson || typeof doctorJson !== "object") return null;
  const parts = [];
  const ts = doctorJson.project_typescript_server;
  if (ts && ts.selected_server) {
    parts.push(`TypeScript/JS: ${ts.selected_server}`);
  }
  const seenLangs = new Set(parts.length > 0 ? ["TypeScript/JavaScript"] : []);
  const servers = Array.isArray(doctorJson.language_servers) ? doctorJson.language_servers : [];
  for (const s of servers) {
    if (!s || !s.healthy || !s.name || !s.language) continue;
    if (seenLangs.has(s.language)) continue;
    seenLangs.add(s.language);
    parts.push(`${s.language}: ${s.name}`);
  }
  if (parts.length === 0) return null;
  return parts.join("; ");
}
