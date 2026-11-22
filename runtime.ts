import { mkdtemp, rm, stat, realpath } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { isAbsolute, join } from 'node:path';
import { Settings } from '@oh-my-pi/pi-coding-agent/config/settings';
import { BUILTIN_TOOLS, type ToolSession, type Tool } from '@oh-my-pi/pi-coding-agent/tools';
import { disposeVmContextsByOwner } from '@oh-my-pi/pi-coding-agent/eval/js/context-manager';
import { disposeKernelSessionsByOwner } from '@oh-my-pi/pi-coding-agent/eval/py/executor';
import { wrapToolWithMetaNotice } from '@oh-my-pi/pi-coding-agent/tools/output-meta';
import { refactorTools } from './refactor';

const builtinNames = ['eval', 'lsp', 'ast_grep', 'read', 'edit'] as const;
export const toolNames = [...builtinNames, 'ast_edit', 'lsp_rename'] as const;
export type ToolName = typeof toolNames[number];
const fromCell = ['read', 'ast_grep', 'lsp'];
const settings = Settings.isolated({ 'edit.mode': 'hashline', 'eval.autoBackground.enabled': false });

// A workspace path isn't a conversation identity: two agents can use the same checkout.
export async function openScope(path: string) {
  if (!isAbsolute(path)) throw new Error('Use the absolute workspace directory.');
  const cwd = await realpath(path);
  if (!(await stat(cwd)).isDirectory()) throw new Error('Workspace is not a directory.');
  const id = crypto.randomUUID();
  const artifacts = await mkdtemp(join(tmpdir(), 'agy-devkit-'));
  let nextArtifact = 0;
  const tools = new Map<string, Tool>();
  const session: ToolSession = {
    cwd, settings, hasUI: false, hasEditTool: true, enableLsp: true, lspReadOnly: true,
    restrictToolNames: true, enableMCP: false, getSessionSpawns: () => null,
    getSessionFile: () => null, getSessionId: () => id,
    getEvalSessionId: () => id, getEvalKernelOwnerId: () => id,
    getArtifactsDir: () => artifacts,
    allocateOutputArtifact: async () => {
      const name = `${++nextArtifact}.log`;
      return { id: name.slice(0, -4), path: join(artifacts, name) };
    },
    toolRegistry: tools,
    getToolByName: name => tools.get(name),
    getToolForEvalBridge: name => fromCell.includes(name) ? tools.get(name) : undefined,
    getAdvertisedEvalToolNames: () => fromCell,
    isToolActive: name => tools.has(name),
  };
  try {
    for (const name of builtinNames) {
      const tool = await BUILTIN_TOOLS[name](session);
      if (!tool) throw new Error(`OMP did not construct ${name}`);
      tools.set(name, wrapToolWithMetaNotice(tool));
    }
    for (const tool of refactorTools(session)) tools.set(tool.name, tool);
  } catch (error) {
    await rm(artifacts, { recursive: true, force: true });
    throw error;
  }
  const stop = new AbortController();
  let tail = Promise.resolve();
  return {
    id, tools,
    call(name: string, args: Record<string, unknown>, signal: AbortSignal) {
      const combined = AbortSignal.any([stop.signal, signal]);
      const result = tail.then(async () => {
        combined.throwIfAborted();
        const tool = tools.get(name);
        if (!tool) throw new Error(`Unknown tool: ${name}`);
        return tool.execute(crypto.randomUUID(), tool.parameters.assert(args), combined);
      });
      tail = result.then(() => {}, () => {});
      return result;
    },
    async close() {
      stop.abort();
      await tail;
      try {
        await Promise.all([disposeVmContextsByOwner(id), disposeKernelSessionsByOwner(id)]);
      } finally {
        await rm(artifacts, { recursive: true, force: true });
      }
    },
  };
}
export type Scope = Awaited<ReturnType<typeof openScope>>;
