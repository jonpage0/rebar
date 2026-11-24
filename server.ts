import { delimiter, join } from 'node:path';
import { Server } from '@modelcontextprotocol/sdk/server/index.js';
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import { CallToolRequestSchema, ListToolsRequestSchema, type Tool } from '@modelcontextprotocol/sdk/types.js';
import { shutdownAll as shutdownLsp } from '@oh-my-pi/pi-coding-agent/lsp/client';
import { LSP_READONLY_ACTIONS } from '@oh-my-pi/pi-coding-agent/lsp/servers';
import { renderError } from '@oh-my-pi/pi-coding-agent/tools/tool-errors';
import { openScope, toolNames, type ToolName, type Scope } from './runtime';
import { callContext, closeContext, contextCatalog, contextNames } from './context';

// OMP still checks project-local binaries first. Prefer the bundled LSP-capable tsc to older PATH-only tsc.
process.env.PATH = [join(import.meta.dir, 'node_modules/.bin'), process.env.PATH].filter(Boolean).join(delimiter);

const handle = { type: 'string', description: 'Handle returned by the first read or open_workspace in this conversation.' };
const descriptions: Partial<Record<ToolName, string>> = {
  eval: 'Execute one persistent Python or Bun/JS cell. Variables survive calls on this handle. Reset affects only the chosen language. Print results with print or console.log. From either language, await tool.lsp, tool.ast_grep or tool.read with the native tool arguments (no workspace handle inside a cell).',
  lsp: 'Navigate project language servers: definitions, references, hover, symbols, and diagnostics. For action: "symbols", pass file: "<path>" to list file symbols, or file: "*" and a nonempty query to search the workspace. For position lookups use file, 1-based line, and symbol text.',
  read: 'Read a file by path. On the first read, pass root (absolute project directory) and path; this returns the workspace handle and file contents together. After that pass workspace and path, not root. Use `path:START-END:raw` for verbatim inspection, or `path:START-END` for numbered lines and the snapshot tag needed by `edit`.',
  ast_grep: 'Search code by syntax, not text. E.g. lang: typescript, pat: console.log($X). Returns matching locations.',
};
// Derive schemas from the exact tool factories, independently of any client workspace.
const schemaScope = await openScope(import.meta.dir);
const catalog: Tool[] = [
  { name: 'open_workspace', description: 'Open a workspace for code tools when you do not need a file read yet. If reading first, use read with root instead. Reuse the returned workspace field across turns.', inputSchema: { type: 'object', properties: { path: { type: 'string' } }, required: ['path'], additionalProperties: false } },
  ...toolNames.map(name => {
    const tool = schemaScope.tools.get(name)!;
    const schema = tool.parameters.toJsonSchema();
    const properties = { workspace: handle, ...schema.properties };
    if (name === 'read') properties.root = { type: 'string', description: 'Absolute project directory, only when no workspace handle exists yet. Supply root or workspace, never both.' };
    if (name === 'lsp') {
      properties.action = { type: 'string', enum: [...LSP_READONLY_ACTIONS] };
      for (const key of ['new_name', 'apply', 'payload']) delete properties[key];
    }
    const required = name === 'read' ? schema.required : ['workspace', ...schema.required];
    const description = name === 'edit'
      ? tool.description.replace('new files: `write`', 'create new files with native `write_file`')
      : descriptions[name] ?? tool.description;
    return { name, description, inputSchema: { type: 'object' as const, properties, required, additionalProperties: false } };
  }),
  { name: 'close_workspace', description: 'Release this handle, its kernels, snapshots, and temporary output. Only call when finished with them.', inputSchema: { type: 'object', properties: { workspace: handle }, required: ['workspace'], additionalProperties: false } },
];
await schemaScope.close();
const server = new Server({ name: 'agy-devkit', version: '0.1.0' }, { capabilities: { tools: {} }, instructions: 'Context queries need no workspace. To start an edit, call read with root and path, then edit with the returned workspace and tag. For other first operations use open_workspace. Reuse your handle across turns, never across conversations.' });
const scopes = new Map<string, Scope>();
let stopping = false;
const text = (value: string) => ({ content: [{ type: 'text' as const, text: value }] });
server.setRequestHandler(ListToolsRequestSchema, async () => ({ tools: [...catalog, ...await contextCatalog()] }));
server.setRequestHandler(CallToolRequestSchema, async ({ params }, { signal }) => {
  try {
    if (contextNames.has(params.name)) return await callContext(params.name, params.arguments ?? {}, signal);
    const { workspace, root, ...args } = params.arguments ?? {};
    const firstRead = params.name === 'read' && root !== undefined;
    if (root !== undefined && (!firstRead || workspace !== undefined)) throw new Error('Use root only for an initial read, instead of workspace.');
    if (params.name === 'open_workspace' || firstRead) {
      const directory = firstRead ? root : args.path;
      if (typeof directory !== 'string') throw new Error('Missing workspace directory.');
      const scope = await openScope(directory);
      try {
        const read = firstRead ? await scope.call('read', args, signal) : undefined;
        if (read?.isError) return { content: read.content, isError: true };
        if (stopping || signal.aborted) throw new Error('Open cancelled.');
        scopes.set(scope.id, scope);
        const result = { workspace: scope.id };
        return { content: [...text(JSON.stringify(result)).content, ...(read?.content ?? [])], structuredContent: result };
      } finally {
        if (!scopes.has(scope.id)) await scope.close();
      }
    }
    if (typeof workspace !== 'string') throw new Error('Pass your existing workspace handle, or start with read(root, path) or open_workspace(path).');
    const scope = scopes.get(workspace);
    if (!scope) throw new Error('Unknown workspace handle. Use open_workspace; previous kernel state is not available on a new handle.');
    if (params.name === 'close_workspace') {
      scopes.delete(scope.id);
      await scope.close();
      return text('Closed.');
    }
    const result = await scope.call(params.name, args, signal);
    return { content: result.content, isError: result.isError === true };
  } catch (error) {
    return { ...text(renderError(error)), isError: true };
  }
});
async function stop() {
  if (stopping) return;
  stopping = true;
  await Promise.allSettled([closeContext(), ...[...scopes.values()].map(s => s.close())]);
  await shutdownLsp();
  process.exit(0);
}
process.stdin.once('end', stop);
process.once('SIGTERM', stop);
process.once('SIGINT', stop);
server.onclose = stop;
await server.connect(new StdioServerTransport());
