import { homedir } from 'node:os';
import { join } from 'node:path';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';

// This is a query client to the operator's index, not an indexer. Import the live
// argument schemas and opaque references instead of maintaining our own copies.
export const contextNames = new Set(['search_code', 'search_history', 'browse_history', 'read_history', 'list_sources', 'context_status']);
// Direct installs keep their existing local launcher. The packaged plugin sets
// this to empty unless its recipient explicitly chooses a context service.
const contextCommand = process.env.AGY_DEVKIT_CONTEXT_COMMAND ?? join(homedir(), '.local/bin/agent-context');
let current: Promise<Client> | undefined;
function upstream(): Promise<Client> {
  if (!contextCommand) return Promise.reject(new Error('Optional agent-context connector is not configured.'));
  if (current) return current;
  const client = new Client({ name: 'agy-devkit', version: '0.1.0' });
  const transport = new StdioClientTransport({
    command: contextCommand, args: ['mcp'], cwd: homedir(),
  });
  const connected = client.connect(transport, { timeout: 5_000 }).then(() => client);
  current = connected;
  const forget = () => { if (current === connected) current = undefined; };
  client.onclose = forget;
  void connected.catch(forget);
  return connected;
}

export async function contextCatalog() {
  if (!contextCommand) return [];
  try {
    const { tools } = await (await upstream()).listTools(undefined, { timeout: 5_000 });
    return tools.filter(t => contextNames.has(t.name));
  } catch (error) {
    // A missing local index must not disable editing or the REPL.
    console.error('agy-devkit: context tools unavailable:', error instanceof Error ? error.message : error);
    return [];
  }
}

export async function callContext(name: string, args: Record<string, unknown>, signal: AbortSignal) {
  if (!contextNames.has(name)) throw new Error(`Not a context query: ${name}`);
  const result = await (await upstream()).callTool({ name, arguments: args }, undefined, { signal });
  if (name !== 'search_code' || result.isError || !result.structuredContent || typeof result.structuredContent !== 'object') return result;
  // agent-context sends the same payload as JSON text and structuredContent.
  // Keep both views consistent; index-wide ingestion data belongs in context_status.
  const { jobs, publications, ...search } = result.structuredContent as Record<string, unknown>;
  return { ...result, structuredContent: search, content: [{ type: 'text' as const, text: JSON.stringify(search) }] };
}

export async function closeContext() {
  await (await current?.catch(() => undefined))?.close();
}
