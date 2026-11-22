import { expect, test } from 'bun:test';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { CallToolResultSchema } from '@modelcontextprotocol/sdk/types.js';

async function withServer(run: (call: ReturnType<typeof caller>, cwd: string) => Promise<void>) {
  const cwd = await mkdtemp(join(tmpdir(), 'agy-devkit-test-'));
  const client = new Client({ name: 'toolkit-test', version: '1' });
  try {
    await client.connect(new StdioClientTransport({
      command: process.execPath,
      args: [join(import.meta.dir, 'server.ts')],
    }));
    await run(caller(client), cwd);
  } finally {
    await client.close();
    await rm(cwd, { recursive: true, force: true });
  }
}

function caller(client: Client) {
  return async (name: string, args: Record<string, unknown>, fails = false) => {
    const result = CallToolResultSchema.parse(await client.callTool({ name, arguments: args }));
    const text = result.content.flatMap(part => part.type === 'text' ? [part.text] : []).join('\n');
    if (Boolean(result.isError) !== fails) throw new Error(`${name}: ${text}`);
    return text;
  };
}

async function open(call: ReturnType<typeof caller>, path: string): Promise<string> {
  return JSON.parse(await call('open_workspace', { path })).workspace;
}

test('Python and JS retain separate state per workspace handle, including across reset', async () => {
  await withServer(async (call, path) => {
    const workspace = await open(call, path);
    const other = await open(call, path);
    const evalCell = (language: 'py' | 'js', code: string, options = {}) => call('eval', { workspace, language, code, ...options });
    await evalCell('py', 'probe_py = 831');
    await evalCell('js', 'let probeJs = { count: 51 };');
    expect(await evalCell('py', 'print(probe_py + 1)')).toBe('832');
    expect(await evalCell('js', 'print(++probeJs.count)')).toBe('52');
    expect(await evalCell('py', `print('probe_py' in globals())`, { workspace: other })).toBe('False');
    expect(await evalCell('js', 'print(typeof probeJs)', { workspace: other })).toBe('undefined');
    expect(await evalCell('py', `print('probe_py' in globals())`, { reset: true })).toBe('False');
    expect(await evalCell('js', 'print(probeJs.count)')).toBe('52');
    await call('close_workspace', { workspace });
    expect(await call('eval', { workspace, language: 'js', code: 'print(probeJs)' }, true)).toContain('Unknown workspace handle');
  });
}, 30_000);

test('LSP resolves cross-file references, AST distinguishes syntax, and hashline refuses a stale edit', async () => {
  await withServer(async (call, cwd) => {
    const source = join(cwd, 'source.ts');
    await Promise.all([
      writeFile(join(cwd, 'tsconfig.json'), '{"compilerOptions":{"strict":true}}\n'),
      writeFile(source, 'export function count(n: number) { return n + 1; }\n'),
      writeFile(join(cwd, 'usage.ts'), 'import { count } from "./source";\nconst answer: string = count(41);\nconst notACall = "count(123)";\n'),
    ]);
    const workspace = await open(call, cwd);
    const references = { action: 'references', file: 'source.ts', line: 1, symbol: 'count' };
    const refs = await call('lsp', { workspace, ...references });
    expect(refs).toContain('usage.ts');
    expect(await call('lsp', { workspace, action: 'diagnostics', file: 'usage.ts' })).toContain('not assignable');
    const bridged = await call('eval', { workspace, language: 'js', code: `print((await tool.lsp(${JSON.stringify(references)})).text.includes('usage.ts'))` });
    expect(bridged).toBe('true');
    const matches = await call('ast_grep', { workspace, lang: 'typescript', pat: 'count($ARG)', path: 'usage.ts' });
    expect(matches).toContain('count(41)');
    expect(matches).not.toContain('count(123)');

    const read = async () => (await call('read', { workspace, path: 'source.ts:1' })).match(/\[source\.ts#[A-F0-9]{4}\]/i)![0];
    const patch = (tag: string, delta: number) => `${tag}\nPUT 1.=1:\n+export function count(n: number) { return n + ${delta}; }`;
    await call('edit', { workspace, input: patch(await read(), 2) });
    expect(await readFile(source, 'utf8')).toContain('return n + 2;');
    const stale = await read();
    const external = 'export function count(n: number) { return n + 8; }\n';
    await writeFile(source, external);
    expect(await call('edit', { workspace, input: patch(stale, 3) }, true)).toMatch(/changed|stale|re.?read/i);
    expect(await readFile(source, 'utf8')).toBe(external);
  });
}, 45_000);

test('refactor previews do not write; apply respects syntax and symbol identity', async () => {
  await withServer(async (call, cwd) => {
    const definition = join(cwd, 'math.ts');
    const consumer = join(cwd, 'main.ts');
    const original = 'import { sum } from "./math";\nconst value = sum(1, 2);\nfunction shadow(sum: number) { return sum; }\nconst example = "sum(1, 2)";\n';
    await Promise.all([
      writeFile(join(cwd, 'tsconfig.json'), '{}'),
      writeFile(definition, 'export function sum(a: number, b: number) { return a + b; }\n'),
      writeFile(consumer, original),
    ]);
    const workspace = await open(call, cwd);
    const pattern = { workspace, path: '.', glob: 'main.ts', pat: 'sum($A, $B)', out: 'sum($B, $A)' };
    expect(await call('ast_edit', pattern)).toContain('sum(2, 1)');
    expect(await readFile(consumer, 'utf8')).toBe(original);
    await call('ast_edit', { ...pattern, apply: true });
    const swapped = original.replace('value = sum(1, 2)', 'value = sum(2, 1)');
    expect(await readFile(consumer, 'utf8')).toBe(swapped);

    const target = { workspace, file: 'math.ts', line: 1, symbol: 'sum', new_name: 'add' };
    const preview = await call('lsp_rename', target);
    expect(preview).toMatch(/main\.ts:1:\d+[^\n]*import \{ sum \}[^\n]*→[^\n]*import \{ add \}/);
    expect(preview).toMatch(/main\.ts:2:\d+[^\n]*sum\(2, 1\)[^\n]*→[^\n]*add\(2, 1\)/);
    expect(preview).not.toMatch(/main\.ts:[34]:/);
    expect(await readFile(consumer, 'utf8')).toBe(swapped);
    expect(await readFile(definition, 'utf8')).toContain('function sum(');
    expect(await call('lsp', { ...target, action: 'rename', apply: true }, true)).toMatch(/read-only/);
    await call('lsp_rename', { ...target, apply: true });
    expect(await readFile(consumer, 'utf8')).toBe(swapped.replace('{ sum }', '{ add }').replace('value = sum', 'value = add'));
    expect(await readFile(definition, 'utf8')).toContain('function add(');
  });
}, 45_000);

test('cold read returns a private snapshot usable by edit without a setup call', async () => {
  await withServer(async (call, root) => {
    const file = join(root, 'lines.txt');
    await writeFile(file, 'alpha\nbeta\ngamma\n');
    const first = await call('read', { root, path: 'lines.txt:1-3' });
    const { workspace } = JSON.parse(first.slice(0, first.indexOf('\n')));
    const tag = first.match(/\[lines\.txt#[A-F0-9]{4}\]/i)![0];
    await call('edit', { workspace, input: `${tag}\nPUT 2.=2:\n+bravo` });
    expect(await readFile(file, 'utf8')).toBe('alpha\nbravo\ngamma\n');
    expect(await call('read', { root, workspace, path: 'lines.txt' }, true)).toContain('instead of workspace');
  });
});
