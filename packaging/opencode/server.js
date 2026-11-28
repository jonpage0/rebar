// Rebar OpenCode v2 Server Plugin (zero external dependencies).
// Features (all configurable via `rebar config` or `/rebar-config`):
// - Auto-inject Rebar LSP diagnostics after native edit/write/patch via warm `rebar` MCP server
// - Pre-tool guardrails (warn or block) for bulk shell renames and edit replaceAll identifier renames
// - Session context & compaction preservation (active Rebar workspace handle + healthy workspace LSPs)
// - Code Mode tool pinning for high-frequency Rebar tools
// - Slash commands: /rebar, /rebar-config, /rebar-doctor, /rebar-undo, /rebar-stats

import fs from "node:fs";
import {
  appendNoticeToToolResult,
  detectEditReplaceAllRename,
  detectShellBulkRename,
  extractEditedFiles,
  extractToolText,
  extractWorkspaceHandle,
  filterAndFormatDiagnostics,
  formatDoctorLspSummary,
  loadEffectiveConfig,
  parseSlashArgs,
  runRebarCli,
} from "./shared.js";

const REBAR_DIAGNOSTICS_TIMEOUT_MS = 12_000;

function statMtimeMs(filePath) {
  if (!filePath) return -1;
  try {
    return fs.statSync(filePath).mtimeMs;
  } catch {
    return -1;
  }
}

export default {
  id: "rebar",
  async setup(context) {
    const workspaceDir = context.location?.directory || process.cwd();

    // Hot-reloaded effective config (re-reads automatically whenever global or project config changes on disk).
    let cachedConfigState = null;
    const getConfig = (force = false) => {
      if (!force && cachedConfigState) {
        const gMtime = statMtimeMs(cachedConfigState.globalPath);
        const pMtime = statMtimeMs(cachedConfigState.projectPath);
        if (gMtime === cachedConfigState.gMtime && pMtime === cachedConfigState.pMtime) {
          return cachedConfigState;
        }
      }
      const prev = cachedConfigState;
      const loaded = loadEffectiveConfig(workspaceDir);
      cachedConfigState = {
        ...loaded,
        gMtime: statMtimeMs(loaded.globalPath),
        pMtime: statMtimeMs(loaded.projectPath),
      };
      if (prev) {
        const prevSig = JSON.stringify([
          prev.config.opencode.plugin_enabled,
          prev.config.opencode.codemode?.pin_tools,
        ]);
        const nextSig = JSON.stringify([
          loaded.config.opencode.plugin_enabled,
          loaded.config.opencode.codemode?.pin_tools,
        ]);
        if (prevSig !== nextSig && typeof context.tool?.reload === "function") {
          void context.tool.reload().catch(() => {});
        }
      }
      return cachedConfigState;
    };

    // Per-session workspace handle cache (backed by context.storage so handles survive reloads & compaction).
    const sessionWorkspaces = new Map();
    const pendingGuardrailWarnings = new Map();
    let cachedLspSummary = undefined; // undefined = not probed yet, null = probed & none, string = summary
    let lspProbePromise = null;

    const getSessionWorkspace = async (sessionID) => {
      if (!sessionID) return null;
      if (sessionWorkspaces.has(sessionID)) return sessionWorkspaces.get(sessionID);
      try {
        const stored = await context.storage.get(`ws:${sessionID}`);
        if (stored && typeof stored === "object" && typeof stored.workspace === "string") {
          sessionWorkspaces.set(sessionID, stored);
          return stored;
        }
      } catch {
        // ignore storage errors
      }
      return null;
    };

    const setSessionWorkspace = async (sessionID, workspace, root = workspaceDir) => {
      if (!sessionID || !workspace) return;
      const record = { workspace, root, updatedAt: Date.now() };
      sessionWorkspaces.set(sessionID, record);
      try {
        await context.storage.set(`ws:${sessionID}`, record);
      } catch {
        // ignore storage errors
      }
    };

    const clearSessionWorkspace = async (sessionID) => {
      if (!sessionID) return;
      sessionWorkspaces.delete(sessionID);
      try {
        await context.storage.remove(`ws:${sessionID}`);
      } catch {
        // ignore storage errors
      }
    };

    const getLspSummary = async (forceRefresh = false) => {
      if (!forceRefresh && cachedLspSummary !== undefined) return cachedLspSummary;
      if (lspProbePromise) return lspProbePromise;
      lspProbePromise = Promise.resolve().then(() => {
        const res = runRebarCli(["doctor", "--workspace", workspaceDir, "--json"], workspaceDir, 10_000);
        if (!res.ok || !res.stdout) {
          cachedLspSummary = null;
          return null;
        }
        try {
          const parsed = JSON.parse(res.stdout);
          cachedLspSummary = formatDoctorLspSummary(parsed);
        } catch {
          cachedLspSummary = null;
        }
        return cachedLspSummary;
      }).finally(() => {
        lspProbePromise = null;
      });
      return lspProbePromise;
    };

    const findRebarTool = async (shortName) => {
      const tools = await context.tool.list();
      return tools.find(
        (t) =>
          (t.options?.namespace === "rebar" && t.name === shortName) ||
          t.id === `rebar_${shortName}`,
      );
    };

    const makeToolExecContext = (event, suffix) => {
      const controller = new AbortController();
      const timer = setTimeout(() => controller.abort(), REBAR_DIAGNOSTICS_TIMEOUT_MS);
      return {
        execCtx: {
          sessionID: event.sessionID,
          agent: event.agent,
          messageID: event.messageID,
          id: `${event.id}_rebar_${suffix}`,
          signal: controller.signal,
          progress: async () => {},
        },
        cleanup: () => clearTimeout(timer),
      };
    };

    const ensureWarmWorkspaceHandle = async (event, forceNew = false) => {
      if (!forceNew) {
        const existing = await getSessionWorkspace(event.sessionID);
        if (existing?.workspace) return existing.workspace;
      }
      const openTool = await findRebarTool("open_workspace");
      if (!openTool) return null;
      const { execCtx, cleanup } = makeToolExecContext(event, "open");
      try {
        const res = await openTool.execute({ path: workspaceDir }, execCtx);
        const handle = extractWorkspaceHandle(res);
        if (handle) {
          await setSessionWorkspace(event.sessionID, handle, workspaceDir);
          return handle;
        }
        return null;
      } catch {
        return null;
      } finally {
        cleanup();
      }
    };

    const runWarmLspDiagnostics = async (event, files, severity) => {
      const lspTool = await findRebarTool("lsp");
      if (!lspTool) return null;

      let handle = await ensureWarmWorkspaceHandle(event, false);
      if (!handle) return null;

      const blocks = [];
      for (let i = 0; i < files.length; i += 1) {
        const file = files[i];
        const callOnce = async (wsHandle) => {
          const { execCtx, cleanup } = makeToolExecContext(event, `diag_${i}`);
          try {
            return await lspTool.execute(
              { workspace: wsHandle, action: "diagnostics", file },
              execCtx,
            );
          } finally {
            cleanup();
          }
        };

        let rawText = "";
        try {
          const res = await callOnce(handle);
          rawText = extractToolText(res);
        } catch (err) {
          const msg = err instanceof Error ? err.message : String(err);
          // If the workspace handle expired after a server restart, open a fresh handle and retry once.
          if (/unknown workspace|workspace.*not found/i.test(msg)) {
            const refreshed = await ensureWarmWorkspaceHandle(event, true);
            if (!refreshed) break;
            handle = refreshed;
            try {
              const retryRes = await callOnce(handle);
              rawText = extractToolText(retryRes);
            } catch {
              continue;
            }
          } else {
            continue;
          }
        }

        const filtered = filterAndFormatDiagnostics(rawText, severity);
        if (filtered) {
          blocks.push(filtered);
        }
      }

      if (blocks.length === 0) return null;
      return [
        `<rebar-diagnostics severity="${severity}">`,
        ...blocks,
        "</rebar-diagnostics>",
      ].join("\n");
    };

    // 1. Code Mode tool pinning (`context.tool.transform`).
    await context.tool.transform((editor) => {
      const { config } = getConfig();
      const oc = config.opencode;
      if (!oc.plugin_enabled) return;
      const pinSet = new Set(Array.isArray(oc.codemode?.pin_tools) ? oc.codemode.pin_tools : []);
      if (pinSet.size === 0) return;

      for (const tool of editor.list()) {
        if (tool.options?.namespace !== "rebar") continue;
        if (!pinSet.has(tool.name)) continue;
        if (tool.options?.codemode === false) continue;
        editor.update(tool.id, (mutable) => {
          const prevCm =
            mutable.options?.codemode && typeof mutable.options.codemode === "object"
              ? mutable.options.codemode
              : {};
          mutable.options = {
            ...mutable.options,
            codemode: { ...prevCm, pinned: true },
          };
        });
      }
    });

    // 2. Pre-tool guardrails (`context.tool.hook("execute.before")`).
    await context.tool.hook("execute.before", async (event) => {
      const { config } = getConfig();
      const oc = config.opencode;
      if (!oc.plugin_enabled || !oc.guardrails?.enabled) return;

      let finding = null;
      if (
        (event.tool === "shell" || event.tool === "bash") &&
        oc.guardrails.shell_bulk_rename
      ) {
        const command =
          event.input && typeof event.input === "object" ? event.input.command : undefined;
        finding = detectShellBulkRename(command);
      } else if (event.tool === "edit" && oc.guardrails.edit_replace_all) {
        finding = detectEditReplaceAllRename(event.input);
      }

      if (!finding) return;

      const guidance =
        `[rebar guardrail] Detected ${finding.reason}. ` +
        `Prefer \`tools.rebar.lsp_rename\` for symbol renames (semantic + coverage-guarded) ` +
        `or \`tools.rebar.ast_edit\` for structural rewrites. ` +
        `(Configure via \`/rebar-config set guardrails-mode warn\` or \`/rebar-config toggle guardrails\`.)`;

      if (oc.guardrails.mode === "block") {
        throw new Error(guidance);
      }

      pendingGuardrailWarnings.set(event.id, `<rebar-guardrail>\n${guidance}\n</rebar-guardrail>`);
    });

    // 3. Post-tool hook: workspace tracking, guardrail warnings, and auto LSP diagnostics.
    await context.tool.hook("execute.after", async (event) => {
      // Deliver & clean up any pending warn-mode guardrail notice.
      const pendingWarn = pendingGuardrailWarnings.get(event.id);
      if (pendingWarn) {
        pendingGuardrailWarnings.delete(event.id);
        if (event.status === "completed" && event.result) {
          appendNoticeToToolResult(event.result, pendingWarn);
        }
      }

      if (event.status !== "completed") return;

      // Track active Rebar workspace handle lifecycle (even when auto_diagnostics is off, so compaction keeps it).
      if (event.tool === "rebar_open_workspace" || event.tool === "rebar_snapshot_read") {
        const handle = extractWorkspaceHandle(event.result);
        if (handle) {
          const root =
            event.input && typeof event.input === "object" && typeof event.input.path === "string"
              ? event.input.path
              : event.input && typeof event.input === "object" && typeof event.input.root === "string"
                ? event.input.root
                : workspaceDir;
          await setSessionWorkspace(event.sessionID, handle, root);
        }
        return;
      }
      if (event.tool === "rebar_close_workspace") {
        await clearSessionWorkspace(event.sessionID);
        return;
      }

      // Auto-inject Rebar LSP diagnostics after native edit / write / patch.
      if (event.tool !== "edit" && event.tool !== "write" && event.tool !== "patch") {
        return;
      }
      const { config } = getConfig();
      const oc = config.opencode;
      if (!oc.plugin_enabled || !oc.auto_diagnostics) return;

      const files = extractEditedFiles(
        event.tool,
        event.input,
        workspaceDir,
        oc.auto_diagnostics_max_files,
      );
      if (files.length === 0) return;

      const diagNotice = await runWarmLspDiagnostics(
        event,
        files,
        oc.auto_diagnostics_severity || "error",
      );
      if (diagNotice && event.result) {
        appendNoticeToToolResult(event.result, diagNotice);
      }
    });

    // 4. Session context & compaction hooks (preserve workspace handle + healthy LSP summary).
    const injectSessionContext = async (event) => {
      const { config } = getConfig();
      const oc = config.opencode;
      if (!oc.plugin_enabled || !oc.session_context?.enabled) return;

      const lines = [];
      if (oc.session_context.preserve_workspace_handle) {
        const ws = await getSessionWorkspace(event.sessionID);
        if (ws?.workspace) {
          lines.push(
            `Active rebar workspace handle for this session: "${ws.workspace}" (root: ${ws.root}). Reuse this handle in \`tools["rebar"]\` instead of opening a duplicate workspace.`,
          );
        }
      }
      if (oc.session_context.inject_lsp_status) {
        const summary = await getLspSummary(false);
        if (summary) {
          lines.push(`Healthy rebar LSP servers for ${workspaceDir}: ${summary}.`);
        }
      }

      if (lines.length > 0 && Array.isArray(event.system)) {
        event.system.push({
          type: "text",
          text: `<rebar-session-context>\n${lines.join("\n")}\n</rebar-session-context>`,
        });
      }
    };

    await context.session.hook("context", injectSessionContext);
    await context.session.hook("compaction", injectSessionContext);

    // 5. Custom slash commands for inspecting & configuring Rebar right inside OpenCode.
    const emitNotice = async (sessionID, text) => {
      await context.session.synthetic({
        sessionID,
        text,
        metadata: { source: "rebar" },
        resume: false,
      });
    };

    const handleConfigCommand = async (sessionID, tokens) => {
      const hasProjectFlag = tokens.includes("--project");
      const cleanTokens = tokens.filter((t) => t !== "--project");
      const sub = (cleanTokens[0] || "show").toLowerCase();
      const projectArgs = hasProjectFlag ? ["--project", workspaceDir] : [];

      if (sub === "show" || sub === "list") {
        const res = runRebarCli(["config", "show", "--project", workspaceDir], workspaceDir);
        const body = res.ok ? res.stdout : `Error: ${res.message}`;
        await emitNotice(sessionID, `${body}\n\nOpenCode slash shortcuts:\n  /rebar-config toggle diagnostics\n  /rebar-config toggle guardrails\n  /rebar-config set guardrails-mode block\n  /rebar-config toggle context\n  /rebar-config set pin-tools none\n  /rebar-config reset [--project]`);
        return;
      }

      if (sub === "get") {
        const key = cleanTokens[1];
        if (!key) {
          await emitNotice(sessionID, "Usage: /rebar-config get <key>");
          return;
        }
        const res = runRebarCli(["config", "get", key, "--project", workspaceDir], workspaceDir);
        await emitNotice(sessionID, res.ok ? res.stdout : `Error: ${res.message}`);
        return;
      }

      if (sub === "set") {
        const key = cleanTokens[1];
        const value = cleanTokens.slice(2).join(" ");
        if (!key || !value) {
          await emitNotice(sessionID, "Usage: /rebar-config set <key> <value> [--project]");
          return;
        }
        const res = runRebarCli(["config", "set", key, value, ...projectArgs], workspaceDir);
        if (res.ok) {
          getConfig(true);
          if (/pin|enabled|plugin/i.test(key)) {
            await context.tool.reload();
          }
        }
        await emitNotice(sessionID, res.ok ? `${res.stdout} (active immediately)` : `Error: ${res.message}`);
        return;
      }

      if (sub === "toggle") {
        const key = cleanTokens[1];
        if (!key) {
          await emitNotice(sessionID, "Usage: /rebar-config toggle <bool-key> [--project]\nExamples: diagnostics, guardrails, context, enabled");
          return;
        }
        const res = runRebarCli(["config", "toggle", key, ...projectArgs], workspaceDir);
        if (res.ok) {
          getConfig(true);
          if (/enabled|plugin/i.test(key)) {
            await context.tool.reload();
          }
        }
        await emitNotice(sessionID, res.ok ? `${res.stdout} (active immediately)` : `Error: ${res.message}`);
        return;
      }

      if (sub === "reset") {
        const res = runRebarCli(["config", "reset", ...projectArgs], workspaceDir);
        if (res.ok) {
          getConfig(true);
          await context.tool.reload();
        }
        await emitNotice(sessionID, res.ok ? `${res.stdout} (active immediately)` : `Error: ${res.message}`);
        return;
      }

      await emitNotice(
        sessionID,
        `Unknown /rebar-config subcommand '${sub}'.\nUsage: /rebar-config [show | get <key> | set <key> <value> | toggle <key> | reset] [--project]`,
      );
    };

    const handleStatusCommand = async (sessionID) => {
      const { config, globalPath, projectPath } = getConfig(true);
      const oc = config.opencode;
      const ws = await getSessionWorkspace(sessionID);
      const lspSummary = await getLspSummary(false);
      const lines = [
        "Rebar OpenCode plugin status",
        `  workspace dir:     ${workspaceDir}`,
        `  active ws handle:  ${ws?.workspace || "(none yet)"}`,
        `  healthy LSPs:      ${lspSummary || "(none detected)"}`,
        `  global config:     ${globalPath}`,
        `  project config:    ${projectPath || "(none)"}`,
        "",
        "Active hook settings:",
        `  plugin_enabled:            ${oc.plugin_enabled}`,
        `  auto_diagnostics:          ${oc.auto_diagnostics} (severity: ${oc.auto_diagnostics_severity}, max_files: ${oc.auto_diagnostics_max_files})`,
        `  guardrails:                ${oc.guardrails.enabled} (mode: ${oc.guardrails.mode}, shell_bulk_rename: ${oc.guardrails.shell_bulk_rename}, edit_replace_all: ${oc.guardrails.edit_replace_all})`,
        `  session_context:           ${oc.session_context.enabled} (preserve_handle: ${oc.session_context.preserve_workspace_handle}, lsp_status: ${oc.session_context.inject_lsp_status})`,
        `  codemode.pin_tools:        ${oc.codemode.pin_tools.length > 0 ? oc.codemode.pin_tools.join(", ") : "(none)"}`,
        "",
        "Commands: /rebar-config, /rebar-doctor, /rebar-undo, /rebar-stats (or /rebar-ui in TUI)",
      ];
      await emitNotice(sessionID, lines.join("\n"));
    };

    const handleDoctorCommand = async (sessionID) => {
      const res = runRebarCli(["doctor", "--workspace", workspaceDir], workspaceDir, 20_000);
      await getLspSummary(true);
      await emitNotice(sessionID, res.ok ? res.stdout : `Error running rebar doctor: ${res.message}`);
    };

    const handleUndoCommand = async (sessionID, tokens) => {
      const args = ["undo", "--workspace", workspaceDir];
      if (tokens.length === 0 || tokens[0] === "list") {
        args.push("--list");
      } else {
        for (const tok of tokens) {
          if (tok === "dry-run" || tok === "--dry-run") args.push("--dry-run");
          else if (tok === "force" || tok === "--force") args.push("--force");
          else if (tok === "list" || tok === "--list") args.push("--list");
          else if (/^tx_\d+$/.test(tok)) args.push("--tx-id", tok);
          else args.push(tok);
        }
      }
      const res = runRebarCli(args, workspaceDir);
      await emitNotice(sessionID, res.ok ? res.stdout : `Error running rebar undo: ${res.message}`);
    };

    const handleStatsCommand = async (sessionID, tokens) => {
      const args = ["stats", "--by-client"];
      if (tokens[0] && !tokens[0].startsWith("-")) {
        args.push("--since", tokens[0]);
      } else {
        args.push(...tokens);
      }
      const res = runRebarCli(args, workspaceDir);
      await emitNotice(sessionID, res.ok ? res.stdout : `Error running rebar stats: ${res.message}`);
    };

    await context.command.transform((editor) => {
      editor.add({
        name: "rebar",
        description: "Rebar status, config, doctor, undo, and stats (/rebar [status|config|toggle|doctor|undo|stats])",
        execute: async (invocation) => {
          const tokens = parseSlashArgs(invocation.prompt?.text || "");
          const sub = (tokens[0] || "status").toLowerCase();
          const rest = tokens.slice(1);
          if (sub === "status") return handleStatusCommand(invocation.sessionID);
          if (sub === "config") return handleConfigCommand(invocation.sessionID, rest);
          if (sub === "toggle" || sub === "set" || sub === "get" || sub === "reset") {
            return handleConfigCommand(invocation.sessionID, [sub, ...rest]);
          }
          if (sub === "doctor") return handleDoctorCommand(invocation.sessionID);
          if (sub === "undo") return handleUndoCommand(invocation.sessionID, rest);
          if (sub === "stats") return handleStatsCommand(invocation.sessionID, rest);
          await emitNotice(
            invocation.sessionID,
            [
              "Usage: /rebar <subcommand>",
              "  /rebar status",
              "  /rebar config [show|get|set|toggle|reset] [--project]",
              "  /rebar toggle <diagnostics|guardrails|context|enabled> [--project]",
              "  /rebar doctor",
              "  /rebar undo [list|dry-run|<tx_N>]",
              "  /rebar stats [7d|30d|all]",
            ].join("\n"),
          );
        },
      });

      editor.add({
        name: "rebar-config",
        description: "Configure Rebar OpenCode plugin settings ([show|get|set|toggle|reset] [--project])",
        execute: async (invocation) => {
          const tokens = parseSlashArgs(invocation.prompt?.text || "");
          await handleConfigCommand(invocation.sessionID, tokens);
        },
      });

      editor.add({
        name: "rebar-doctor",
        description: "Run rebar doctor for the current workspace (LSPs, eval runtimes, profiles)",
        execute: async (invocation) => {
          await handleDoctorCommand(invocation.sessionID);
        },
      });

      editor.add({
        name: "rebar-undo",
        description: "List, dry-run, or revert persisted Rebar edit transactions ([list|dry-run|<tx_N>])",
        execute: async (invocation) => {
          const tokens = parseSlashArgs(invocation.prompt?.text || "");
          await handleUndoCommand(invocation.sessionID, tokens);
        },
      });

      editor.add({
        name: "rebar-stats",
        description: "Show local Rebar usage statistics ([7d|30d|all])",
        execute: async (invocation) => {
          const tokens = parseSlashArgs(invocation.prompt?.text || "");
          await handleStatsCommand(invocation.sessionID, tokens);
        },
      });
    });

    return () => {
      pendingGuardrailWarnings.clear();
      sessionWorkspaces.clear();
    };
  },
};
