// Rebar OpenCode v2 TUI Plugin (zero external dependencies).
// Adds interactive Command Palette & `/rebar-ui` configuration dialog + doctor/stats/undo modals.

import { loadEffectiveConfig, runRebarCli } from "./shared.js";

function badge(val) {
  if (val === true) return "[ON]";
  if (val === false) return "[OFF]";
  return `[${val}]`;
}

export default {
  id: "rebar",
  setup(context) {
    const getCwd = () => {
      try {
        return context.location?.directory || process.cwd();
      } catch {
        return process.cwd();
      }
    };

    const openConfigDialog = async () => {
      const cwd = getCwd();
      for (;;) {
        const { config } = loadEffectiveConfig(cwd);
        const oc = config.opencode;
        const nextMode = oc.guardrails.mode === "warn" ? "block" : "warn";
        const nextSeverity =
          oc.auto_diagnostics_severity === "error"
            ? "warning"
            : oc.auto_diagnostics_severity === "warning"
              ? "all"
              : "error";
        const hasPins = Array.isArray(oc.codemode.pin_tools) && oc.codemode.pin_tools.length > 0;

        const choice = await context.ui.dialog.select({
          title: "Rebar Settings (Global)",
          placeholder: "Select a setting to toggle or cycle (Esc to close)...",
          options: [
            {
              title: `${badge(oc.plugin_enabled)} Plugin Hooks Enabled`,
              description: "Master switch for all Rebar OpenCode hooks (opencode.plugin_enabled)",
              category: "General",
              value: { action: "toggle", key: "opencode.plugin_enabled" },
            },
            {
              title: `${badge(oc.auto_diagnostics)} Auto-Inject LSP Diagnostics`,
              description: "Run Rebar LSP diagnostics after native edit/write/patch",
              category: "Diagnostics",
              value: { action: "toggle", key: "opencode.auto_diagnostics" },
            },
            {
              title: `${badge(oc.auto_diagnostics_severity)} Diagnostics Severity -> ${nextSeverity}`,
              description: "Cycle minimum severity: error -> warning -> all",
              category: "Diagnostics",
              value: { action: "set", key: "opencode.auto_diagnostics_severity", val: nextSeverity },
            },
            {
              title: `${badge(oc.guardrails.enabled)} Pre-Tool Guardrails`,
              description: "Catch bulk shell renames and edit(replaceAll: true) identifier renames",
              category: "Guardrails",
              value: { action: "toggle", key: "opencode.guardrails.enabled" },
            },
            {
              title: `${badge(oc.guardrails.mode)} Guardrails Mode -> ${nextMode}`,
              description: "Switch between warn (append reminder) and block (reject risky call)",
              category: "Guardrails",
              value: { action: "set", key: "opencode.guardrails.mode", val: nextMode },
            },
            {
              title: `${badge(oc.guardrails.shell_bulk_rename)} Shell Bulk Rename Guard`,
              description: "Guard against sed -i / perl -pi bulk code renames",
              category: "Guardrails",
              value: { action: "toggle", key: "opencode.guardrails.shell_bulk_rename" },
            },
            {
              title: `${badge(oc.guardrails.edit_replace_all)} Edit replaceAll Guard`,
              description: "Guard against edit(replaceAll: true) identifier renames",
              category: "Guardrails",
              value: { action: "toggle", key: "opencode.guardrails.edit_replace_all" },
            },
            {
              title: `${badge(oc.session_context.enabled)} Compaction Context Injection`,
              description: "Opt-in compaction hook (off by default; no per-turn injection)",
              category: "Session",
              value: { action: "toggle", key: "opencode.session_context.enabled" },
            },
            {
              title: `${badge(oc.session_context.preserve_workspace_handle)} Preserve Workspace Handle`,
              description: "Keep active Rebar workspace handle across compaction when enabled",
              category: "Session",
              value: {
                action: "toggle",
                key: "opencode.session_context.preserve_workspace_handle",
              },
            },
            {
              title: `${badge(oc.session_context.inject_lsp_status)} Inject Healthy LSP Summary`,
              description: "Include healthy LSP summary on compaction when enabled",
              category: "Session",
              value: { action: "toggle", key: "opencode.session_context.inject_lsp_status" },
            },
            {
              title: `${badge(hasPins ? `${oc.codemode.pin_tools.length} pinned` : "lazy")} Code Mode Tool Pinning`,
              description: hasPins
                ? "Unpin Rebar tools (switch to lazy/on-demand Code Mode)"
                : "Pin all 10 lean Rebar tools into Code Mode",
              category: "Code Mode",
              value: {
                action: "set",
                key: "opencode.codemode.pin_tools",
                val: hasPins ? "none" : "default",
              },
            },
            {
              title: "Reset All Settings to Defaults",
              description: "Restore ~/.config/rebar/config.json to default values",
              category: "Maintenance",
              value: { action: "reset" },
            },
          ],
        });

        if (!choice) return;

        let res;
        if (choice.action === "toggle") {
          res = runRebarCli(["config", "toggle", choice.key], cwd);
        } else if (choice.action === "set") {
          res = runRebarCli(["config", "set", choice.key, choice.val], cwd);
        } else if (choice.action === "reset") {
          res = runRebarCli(["config", "reset"], cwd);
        }

        context.ui.toast.show({
          title: "Rebar Config",
          message: res?.ok ? res.stdout : res?.message || "Failed to update config",
          variant: res?.ok ? "success" : "error",
          duration: 3000,
        });
      }
    };

    const showCliAlert = async (title, args) => {
      const cwd = getCwd();
      const res = runRebarCli(args, cwd, 20_000);
      await context.ui.dialog.alert({
        title,
        message: res.ok ? res.stdout || "(no output)" : res.message || "Command failed",
      });
    };

    context.keymap.layer(() => ({
      mode: "global",
      commands: [
        {
          id: "rebar.configure",
          title: "Rebar: Configure Settings",
          description: "Toggle Rebar OpenCode diagnostics, guardrails, session context, and Code Mode pinning",
          group: "Rebar",
          palette: true,
          slash: { name: "rebar-ui" },
          run: () => openConfigDialog(),
        },
        {
          id: "rebar.doctor",
          title: "Rebar: Doctor",
          description: "Inspect healthy language servers, eval runtimes, and installed profiles",
          group: "Rebar",
          palette: true,
          run: () => showCliAlert("Rebar Doctor", ["doctor", "--workspace", getCwd()]),
        },
        {
          id: "rebar.stats",
          title: "Rebar: Usage Stats",
          description: "Show local Rebar tool usage statistics",
          group: "Rebar",
          palette: true,
          run: () => showCliAlert("Rebar Usage Stats", ["stats", "--by-client"]),
        },
        {
          id: "rebar.undo",
          title: "Rebar: Edit History (Undo)",
          description: "List persisted Rebar edit transactions for this workspace",
          group: "Rebar",
          palette: true,
          run: () => showCliAlert("Rebar Edit History", ["undo", "--list", "--workspace", getCwd()]),
        },
      ],
    }));
  },
};
