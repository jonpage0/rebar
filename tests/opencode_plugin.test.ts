import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import {
  detectEditReplaceAllRename,
  detectShellBulkRename,
  extractEditedFiles,
  extractWorkspaceHandle,
  filterAndFormatDiagnostics,
  formatDoctorLspSummary,
  loadEffectiveConfig,
  parseSlashArgs,
} from "../packaging/opencode/shared.js";
import serverPlugin from "../packaging/opencode/server.js";
import tuiPlugin from "../packaging/opencode/tui.js";

function createMockServerContext(workspaceDir: string, options: { lspResponse?: string } = {}) {
  const toolHooks: Record<string, Array<(event: any) => Promise<void> | void>> = {
    "execute.before": [],
    "execute.after": [],
  };
  const sessionHooks: Record<string, Array<(event: any) => Promise<void> | void>> = {
    context: [],
    compaction: [],
  };
  const commands = new Map<string, any>();
  const storage = new Map<string, any>();
  const synthetics: Array<any> = [];
  let toolReloadCount = 0;
  let openCalls = 0;
  let lspCalls: Array<any> = [];
  let failFirstLspWithUnknownWorkspace = false;

  const tools = new Map<string, any>([
    [
      "rebar_open_workspace",
      {
        id: "rebar_open_workspace",
        name: "open_workspace",
        options: { namespace: "rebar", codemode: true },
        execute: async (input: any) => {
          openCalls += 1;
          return {
            output: JSON.stringify({ workspace: `ws_${openCalls}`, root: input.path }),
          };
        },
      },
    ],
    [
      "rebar_lsp",
      {
        id: "rebar_lsp",
        name: "lsp",
        options: { namespace: "rebar", codemode: true },
        execute: async (input: any) => {
          lspCalls.push(input);
          if (failFirstLspWithUnknownWorkspace) {
            failFirstLspWithUnknownWorkspace = false;
            throw new Error("Unknown workspace handle");
          }
          return {
            output:
              options.lspResponse ??
              "src/app.ts (1 error, 1 warning):\n  src/app.ts:4:7 [error] [ts] Cannot find name 'foo'\n  src/app.ts:8:1 [warning] [ts] Unused local 'bar'",
          };
        },
      },
    ],
    [
      "rebar_lsp_rename",
      {
        id: "rebar_lsp_rename",
        name: "lsp_rename",
        options: { namespace: "rebar", codemode: true },
        execute: async () => ({ output: "ok" }),
      },
    ],
    [
      "rebar_eval",
      {
        id: "rebar_eval",
        name: "eval",
        options: { namespace: "rebar", codemode: false },
        execute: async () => ({ output: "ok" }),
      },
    ],
  ]);

  const context: any = {
    location: { directory: workspaceDir },
    storage: {
      get: async (k: string) => storage.get(k),
      set: async (k: string, v: any) => {
        storage.set(k, v);
      },
      remove: async (k: string) => {
        storage.delete(k);
      },
    },
    tool: {
      list: async () => Array.from(tools.values()),
      reload: async () => {
        toolReloadCount += 1;
      },
      transform: async (cb: (editor: any) => void) => {
        cb({
          list: () => Array.from(tools.values()),
          get: (id: string) => tools.get(id),
          update: (id: string, fn: (t: any) => void) => {
            const t = tools.get(id);
            if (t) fn(t);
          },
        });
      },
      hook: async (name: string, fn: any) => {
        toolHooks[name].push(fn);
      },
    },
    session: {
      hook: async (name: string, fn: any) => {
        sessionHooks[name].push(fn);
      },
      synthetic: async (payload: any) => {
        synthetics.push(payload);
      },
    },
    command: {
      transform: async (cb: (editor: any) => void) => {
        cb({
          add: (cmd: any) => commands.set(cmd.name, cmd),
        });
      },
    },
  };

  return {
    context,
    tools,
    toolHooks,
    sessionHooks,
    commands,
    synthetics,
    getToolReloadCount: () => toolReloadCount,
    getOpenCalls: () => openCalls,
    getLspCalls: () => lspCalls,
    setFailFirstLsp: (flag: boolean) => {
      failFirstLspWithUnknownWorkspace = flag;
    },
  };
}

describe("OpenCode plugin shared helpers", () => {
  test("detects risky shell bulk renames without false positives", () => {
    expect(detectShellBulkRename("sed -i '' 's/oldName/newName/g' src/app.ts")).not.toBeNull();
    expect(detectShellBulkRename("rg -l oldName | xargs sed -i 's/oldName/newName/g'")).not.toBeNull();
    expect(detectShellBulkRename("perl -pi -e 's/foo/bar/g' src/main.rs")).not.toBeNull();

    // Safe commands must NOT trigger.
    expect(detectShellBulkRename("git status")).toBeNull();
    expect(detectShellBulkRename("sed -n '1,20p' src/app.ts")).toBeNull();
    expect(detectShellBulkRename("sed -i '' 's/foo/bar/g' README.md")).toBeNull();
    expect(detectShellBulkRename("cargo test")).toBeNull();
  });

  test("detects edit(replaceAll: true) identifier renames without false positives", () => {
    expect(
      detectEditReplaceAllRename({
        path: "src/app.ts",
        oldString: "oldSymbol",
        newString: "newSymbol",
        replaceAll: true,
      }),
    ).not.toBeNull();

    expect(
      detectEditReplaceAllRename({
        path: "src/app.ts",
        oldString: "oldSymbol",
        newString: "newSymbol",
        replaceAll: false,
      }),
    ).toBeNull();
    expect(
      detectEditReplaceAllRename({
        path: "README.md",
        oldString: "oldSymbol",
        newString: "newSymbol",
        replaceAll: true,
      }),
    ).toBeNull();
    expect(
      detectEditReplaceAllRename({
        path: "src/app.ts",
        oldString: "const a = 1;\nconst b = 2;",
        newString: "const a = 3;\nconst b = 4;",
        replaceAll: true,
      }),
    ).toBeNull();
  });

  test("extracts edited code files from edit, write, and patch with cap", () => {
    const root = "/tmp/repo";
    expect(extractEditedFiles("edit", { path: "src/a.ts" }, root, 4)).toEqual(["/tmp/repo/src/a.ts"]);
    expect(extractEditedFiles("write", { path: "README.md" }, root, 4)).toEqual([]);
    const patchText = [
      "*** Begin Patch",
      "*** Update File: src/a.rs",
      "*** Add File: src/b.ts",
      "*** Update File: docs/notes.md",
      "*** Delete File: src/deleted.rs",
      "*** Update File: src/c.py",
      "*** End Patch",
    ].join("\n");
    expect(extractEditedFiles("patch", { patchText }, root, 2)).toEqual([
      "/tmp/repo/src/a.rs",
      "/tmp/repo/src/b.ts",
    ]);
  });

  test("filters diagnostics by severity and never hides broken server warnings", () => {
    expect(filterAndFormatDiagnostics("src/a.ts: no issues (via tsrs)", "error")).toBeNull();

    const mixed = [
      "src/a.ts (1 error, 1 warning):",
      "  src/a.ts:3:5 [error] [ts] Type 'number' is not assignable to type 'string'",
      "  src/a.ts:9:1 [warning] [ts] Unused variable",
    ].join("\n");
    const errOnly = filterAndFormatDiagnostics(mixed, "error")!;
    expect(errOnly).toContain("[error]");
    expect(errOnly).not.toContain("[warning]");

    const warnOnlyInput = [
      "src/a.ts (0 errors, 1 warning):",
      "  src/a.ts:9:1 [warning] [ts] Unused variable",
    ].join("\n");
    expect(filterAndFormatDiagnostics(warnOnlyInput, "error")).toBeNull();
    expect(filterAndFormatDiagnostics(warnOnlyInput, "warning")).toContain("[warning]");

    const broken = "src/lib.rs: rust-analyzer failed to start (unchecked)";
    expect(filterAndFormatDiagnostics(broken, "error")).toContain("failed to start");
  });

  test("extracts workspace handles, parses slash args, and formats doctor LSP summary", () => {
    expect(extractWorkspaceHandle({ output: '{"workspace":"ws_123"}\n[src/a.rs#ABCD]' })).toBe("ws_123");
    expect(parseSlashArgs('set pin-tools "lsp, lsp_rename" --project')).toEqual([
      "set",
      "pin-tools",
      "lsp, lsp_rename",
      "--project",
    ]);
    expect(
      formatDoctorLspSummary({
        project_typescript_server: { selected_server: "effect-tsgo-tsrs" },
        language_servers: [
          { name: "tsrs", language: "TypeScript/JavaScript", healthy: true },
          { name: "rust-analyzer", language: "Rust", healthy: true },
          { name: "gopls", language: "Go", healthy: false },
        ],
      }),
    ).toBe("TypeScript/JS: effect-tsgo-tsrs; Rust: rust-analyzer");
  });
});

describe("OpenCode server & TUI plugins end-to-end", () => {
  let tmpDir: string;
  let prevConfigPath: string | undefined;
  let prevRebarBin: string | undefined;

  beforeEach(() => {
    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "rebar-opencode-plugin-"));
    prevConfigPath = process.env.REBAR_CONFIG_PATH;
    prevRebarBin = process.env.REBAR_BIN;
    process.env.REBAR_CONFIG_PATH = path.join(tmpDir, "global-config.json");
    // Use built binary if available so slash command tests exercise real `rebar config`.
    const releaseBin = path.resolve(process.cwd(), "target/release/rebar");
    const debugBin = path.resolve(process.cwd(), "target/debug/rebar");
    if (fs.existsSync(releaseBin)) process.env.REBAR_BIN = releaseBin;
    else if (fs.existsSync(debugBin)) process.env.REBAR_BIN = debugBin;
  });

  afterEach(() => {
    if (prevConfigPath === undefined) delete process.env.REBAR_CONFIG_PATH;
    else process.env.REBAR_CONFIG_PATH = prevConfigPath;
    if (prevRebarBin === undefined) delete process.env.REBAR_BIN;
    else process.env.REBAR_BIN = prevRebarBin;
    fs.rmSync(tmpDir, { recursive: true, force: true });
  });

  test("pins all 11 lean Code Mode tools by default without overriding explicit codemode: false, and allows unpinning", async () => {
    // 1. Default config pins all 11 Rebar tools while respecting explicit codemode: false.
    const defaultMock = createMockServerContext(tmpDir);
    await serverPlugin.setup(defaultMock.context);
    expect(defaultMock.tools.get("rebar_lsp").options.codemode).toEqual({ pinned: true });
    expect(defaultMock.tools.get("rebar_lsp_rename").options.codemode).toEqual({ pinned: true });
    expect(defaultMock.tools.get("rebar_eval").options.codemode).toBe(false);

    // 2. Explicit empty pin_tools leaves Rebar tools unpinned (lazy).
    fs.writeFileSync(
      process.env.REBAR_CONFIG_PATH!,
      JSON.stringify({ opencode: { codemode: { pin_tools: [] } } }),
    );
    const unpinnedMock = createMockServerContext(tmpDir);
    await serverPlugin.setup(unpinnedMock.context);

    expect(unpinnedMock.tools.get("rebar_lsp").options.codemode).toBe(true);
    expect(unpinnedMock.tools.get("rebar_lsp_rename").options.codemode).toBe(true);
    expect(unpinnedMock.tools.get("rebar_eval").options.codemode).toBe(false);
  });

  test("batches Swift edits, discloses capped paths, and surfaces unavailable tools", async () => {
    const mock = createMockServerContext(tmpDir, { lspResponse: "File not found: missing.swift" });
    await serverPlugin.setup(mock.context);
    const result = { output: "Patched" };
    const patchText = ["A", "B", "C", "D", "E"].map((n) => "*** Update File: " + n + ".swift").join("\n");
    for (const hook of mock.toolHooks["execute.after"]) {
      await hook({ tool: "patch", id: "patch1", sessionID: "s1", status: "completed", input: { patchText }, result });
    }
    expect(mock.getLspCalls()).toHaveLength(1);
    expect(mock.getLspCalls()[0].files).toHaveLength(4);
    expect(result.output).toContain("File not found");
    expect(result.output).toContain("1 file(s) over");
    mock.tools.get("rebar_lsp").execute = async () => { throw new Error("transport unavailable"); };
    for (const hook of mock.toolHooks["execute.after"]) {
      await hook({ tool: "edit", id: "edit2", sessionID: "s1", status: "completed", input: { path: "x.swift" }, result });
    }
    expect(result.output).toContain("transport unavailable");
    expect(filterAndFormatDiagnostics("No language server found for Python.", "error")).toContain("Python");
  });

  test("auto-injects LSP diagnostics after edit/write/patch, retries stale workspace, and respects config toggle", async () => {
    const mock = createMockServerContext(tmpDir);
    await serverPlugin.setup(mock.context);

    // 1. Native edit triggers warm open_workspace + lsp diagnostics and appends error only (default severity=error).
    const editResult = { output: "Edited src/app.ts (1 replacement)" };
    for (const hook of mock.toolHooks["execute.after"]) {
      await hook({
        tool: "edit",
        sessionID: "ses_1",
        agent: "build",
        messageID: "msg_1",
        id: "call_1",
        input: { path: "src/app.ts", oldString: "a", newString: "b" },
        status: "completed",
        result: editResult,
      });
    }
    expect(mock.getOpenCalls()).toBe(1);
    expect(mock.getLspCalls().length).toBe(1);
    expect(editResult.output).toContain("<rebar-diagnostics severity=\"error\">");
    expect(editResult.output).toContain("Cannot find name 'foo'");
    expect(editResult.output).not.toContain("Unused local 'bar'");

    // 2. Stale workspace handle triggers one transparent re-open and retry.
    mock.setFailFirstLsp(true);
    const patchResult = { output: {}, content: "Success. Updated the following files:\nM src/app.ts" };
    for (const hook of mock.toolHooks["execute.after"]) {
      await hook({
        tool: "patch",
        sessionID: "ses_1",
        agent: "build",
        messageID: "msg_2",
        id: "call_2",
        input: { patchText: "*** Begin Patch\n*** Update File: src/app.ts\n*** End Patch" },
        status: "completed",
        result: patchResult,
      });
    }
    expect(mock.getOpenCalls()).toBe(2);
    expect(patchResult.content).toContain("<rebar-diagnostics");

    // 3. Disabling auto_diagnostics in config file hot-reloads and skips diagnostics immediately.
    fs.writeFileSync(
      process.env.REBAR_CONFIG_PATH!,
      JSON.stringify({ opencode: { auto_diagnostics: false } }),
    );
    const quietResult = { output: "Edited src/app.ts (1 replacement)" };
    const beforeCalls = mock.getLspCalls().length;
    for (const hook of mock.toolHooks["execute.after"]) {
      await hook({
        tool: "edit",
        sessionID: "ses_1",
        agent: "build",
        messageID: "msg_3",
        id: "call_3",
        input: { path: "src/app.ts", oldString: "a", newString: "b" },
        status: "completed",
        result: quietResult,
      });
    }
    expect(mock.getLspCalls().length).toBe(beforeCalls);
    expect(quietResult.output).not.toContain("<rebar-diagnostics");
  });

  test("enforces guardrails in warn mode and block mode, and disables cleanly via config", async () => {
    const mock = createMockServerContext(tmpDir);
    await serverPlugin.setup(mock.context);

    // Default mode is warn: execute.before does not throw, execute.after appends <rebar-guardrail>.
    const warnEvent: any = {
      tool: "shell",
      sessionID: "ses_2",
      agent: "build",
      messageID: "msg_1",
      id: "call_warn",
      input: { command: "sed -i '' 's/foo/bar/g' src/app.ts" },
    };
    for (const hook of mock.toolHooks["execute.before"]) await hook(warnEvent);
    const shellRes = { output: "" };
    for (const hook of mock.toolHooks["execute.after"]) {
      await hook({ ...warnEvent, status: "completed", result: shellRes });
    }
    expect(shellRes.output).toContain("<rebar-guardrail>");
    expect(shellRes.output).toContain("lsp_rename");

    // Block mode rejects the tool call in execute.before.
    fs.writeFileSync(
      process.env.REBAR_CONFIG_PATH!,
      JSON.stringify({ opencode: { guardrails: { enabled: true, mode: "block" } } }),
    );
    const blockEvent = {
      tool: "edit",
      sessionID: "ses_2",
      agent: "build",
      messageID: "msg_2",
      id: "call_block",
      input: { path: "src/app.ts", oldString: "fooBar", newString: "bazQux", replaceAll: true },
    };
    let blockedErr: Error | null = null;
    try {
      for (const hook of mock.toolHooks["execute.before"]) await hook(blockEvent);
    } catch (err) {
      blockedErr = err as Error;
    }
    expect(blockedErr).not.toBeNull();
    expect(blockedErr!.message).toContain("rebar guardrail");

    // Disabling guardrails allows the exact same call cleanly.
    fs.writeFileSync(
      process.env.REBAR_CONFIG_PATH!,
      JSON.stringify({ opencode: { guardrails: { enabled: false, mode: "block" } } }),
    );
    for (const hook of mock.toolHooks["execute.before"]) await hook(blockEvent);
  });

  test("never registers a per-turn context hook, and preserves active Rebar workspace handle across compaction only when opted in", async () => {
    // Default config does not inject on context or compaction.
    const defaultMock = createMockServerContext(tmpDir);
    await serverPlugin.setup(defaultMock.context);
    expect(defaultMock.sessionHooks.context.length).toBe(0);
    const defaultCompactionEvent = { sessionID: "ses_default", system: [] as Array<any> };
    for (const hook of defaultMock.sessionHooks.compaction) await hook(defaultCompactionEvent);
    expect(defaultCompactionEvent.system.length).toBe(0);

    fs.writeFileSync(
      process.env.REBAR_CONFIG_PATH!,
      JSON.stringify({ opencode: { session_context: { enabled: true, preserve_workspace_handle: true, inject_lsp_status: false } } }),
    );
    const mock = createMockServerContext(tmpDir);
    await serverPlugin.setup(mock.context);
    expect(mock.sessionHooks.context.length).toBe(0);

    for (const hook of mock.toolHooks["execute.after"]) {
      await hook({
        tool: "rebar_open_workspace",
        sessionID: "ses_ctx",
        agent: "build",
        messageID: "m1",
        id: "c1",
        input: { path: tmpDir },
        status: "completed",
        result: { output: JSON.stringify({ workspace: "ws_sticky_42" }) },
      });
    }

    const ctxEvent = { sessionID: "ses_ctx", system: [] as Array<any> };
    for (const hook of mock.sessionHooks.compaction) await hook(ctxEvent);
    expect(ctxEvent.system.length).toBe(1);
    expect(ctxEvent.system[0].type).toBe("text");
    expect(ctxEvent.system[0].text).toContain("ws_sticky_42");
  });

  test("registers custom slash commands and TUI interactive config dialog", async () => {
    const mock = createMockServerContext(tmpDir);
    await serverPlugin.setup(mock.context);

    expect(mock.commands.has("rebar")).toBe(true);
    expect(mock.commands.has("rebar-config")).toBe(true);
    expect(mock.commands.has("rebar-doctor")).toBe(true);
    expect(mock.commands.has("rebar-undo")).toBe(true);
    expect(mock.commands.has("rebar-stats")).toBe(true);

    // Run `/rebar status` (never calls LLM: resume: false).
    await mock.commands.get("rebar").execute({
      sessionID: "ses_cmd",
      prompt: { text: "status" },
    });
    expect(mock.synthetics.length).toBe(1);
    expect(mock.synthetics[0].resume).toBe(false);
    expect(mock.synthetics[0].text).toContain("Rebar OpenCode plugin status");

    // Verify `/rebar-config toggle diagnostics` works end-to-end when `rebar` binary is present.
    if (process.env.REBAR_BIN && fs.existsSync(process.env.REBAR_BIN)) {
      await mock.commands.get("rebar-config").execute({
        sessionID: "ses_cmd",
        prompt: { text: "toggle diagnostics" },
      });
      const last = mock.synthetics[mock.synthetics.length - 1];
      expect(last.text).toContain("opencode.auto_diagnostics");
      expect(loadEffectiveConfig(tmpDir).config.opencode.auto_diagnostics).toBe(false);
    }

    // Verify TUI plugin registers palette commands & /rebar-ui cleanly without dependencies.
    let registeredLayer: any = null;
    const toasts: Array<any> = [];
    let selectCalls = 0;
    tuiPlugin.setup({
      location: { directory: tmpDir },
      keymap: {
        layer: (factory: () => any) => {
          registeredLayer = factory();
        },
      },
      ui: {
        toast: { show: (t: any) => toasts.push(t) },
        dialog: {
          alert: async () => {},
          select: async (opts: any) => {
            selectCalls += 1;
            if (selectCalls === 1) return opts.options[1].value; // Toggle Auto-Inject LSP Diagnostics
            return undefined; // Close dialog
          },
        },
      },
    });
    expect(registeredLayer).not.toBeNull();
    const cfgCmd = registeredLayer.commands.find((c: any) => c.id === "rebar.configure");
    expect(cfgCmd.slash.name).toBe("rebar-ui");
    if (process.env.REBAR_BIN && fs.existsSync(process.env.REBAR_BIN)) {
      await cfgCmd.run();
      expect(toasts.length).toBe(1);
      expect(toasts[0].variant).toBe("success");
    }
  });
});
