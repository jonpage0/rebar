import { expect, test } from 'bun:test';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { CallToolResultSchema } from '@modelcontextprotocol/sdk/types.js';

const REPO_ROOT = join(import.meta.dir, '..');
const BIN = process.env.AGY_DEVKIT_BIN ?? join(REPO_ROOT, 'target/debug/agy-devkit');

type CallToolResult = ReturnType<typeof CallToolResultSchema.parse>;

type RawCaller = (name: string, args: Record<string, unknown>) => Promise<CallToolResult>;
type TextCaller = (name: string, args: Record<string, unknown>, fails?: boolean) => Promise<string>;

interface Harness {
  client: Client;
  call: TextCaller;
  callRaw: RawCaller;
  cwd: string;
}

function extractText(result: CallToolResult): string {
  return result.content.flatMap(part => (part.type === 'text' ? [part.text] : [])).join('\n');
}

async function withServer(run: (ctx: Harness) => Promise<void>) {
  const cwd = await mkdtemp(join(tmpdir(), 'agy-devkit-e2e-'));
  const client = new Client({ name: 'agy-devkit-e2e', version: '1' });
  try {
    // Do not inject node_modules/.bin into PATH: verifies the Rust binary discovers
    // the repo's TypeScript 7 `tsc --lsp` automatically via bundled node_modules lookup.
    await client.connect(
      new StdioClientTransport({
        command: BIN,
        args: [],
        cwd: REPO_ROOT,
      }),
    );
    const callRaw: RawCaller = async (name, args) =>
      CallToolResultSchema.parse(await client.callTool({ name, arguments: args }));
    const call: TextCaller = async (name, args, fails = false) => {
      const result = await callRaw(name, args);
      const text = extractText(result);
      if (Boolean(result.isError) !== fails) {
        throw new Error(`${name} (expected isError=${fails}, got ${Boolean(result.isError)}): ${text}`);
      }
      return text;
    };
    await run({ client, call, callRaw, cwd });
  } finally {
    await client.close();
    await rm(cwd, { recursive: true, force: true });
  }
}

async function openWorkspace(callRaw: RawCaller, path: string): Promise<string> {
  const result = await callRaw('open_workspace', { path });
  expect(Boolean(result.isError)).toBe(false);
  const textPayload = JSON.parse(extractText(result)) as { workspace: string };
  const structured = result.structuredContent as { workspace?: string } | undefined;
  expect(typeof textPayload.workspace).toBe('string');
  expect(structured?.workspace).toBe(textPayload.workspace);
  return textPayload.workspace;
}

test('listTools exposes exactly the 9 complementary tools with no legacy or context tools', async () => {
  await withServer(async ({ client, callRaw, call, cwd }) => {
    const { tools } = await client.listTools();
    const names = tools.map(t => t.name).sort();
    expect(names).toEqual([
      'ast_edit',
      'ast_grep',
      'block_edit',
      'close_workspace',
      'eval',
      'lsp',
      'lsp_rename',
      'open_workspace',
      'snapshot_read',
    ]);

    for (const forbidden of [
      'read',
      'edit',
      'search_code',
      'search_history',
      'browse_history',
      'read_history',
      'list_sources',
      'context_status',
    ]) {
      expect(names).not.toContain(forbidden);
    }

    const lspTool = tools.find(t => t.name === 'lsp')!;
    const lspProps = lspTool.inputSchema.properties as Record<string, { enum?: string[] }>;
    expect(lspProps.action?.enum).toContain('references');
    expect(lspProps.action?.enum).toContain('diagnostics');
    expect(lspProps.action?.enum).toContain('hover');
    expect(lspProps.action?.enum).toContain('symbols');
    expect(lspProps.action?.enum).not.toContain('rename');
    expect(lspProps.new_name).toBeUndefined();

    const snapshotReadTool = tools.find(t => t.name === 'snapshot_read')!;
    const readProps = snapshotReadTool.inputSchema.properties as Record<string, unknown>;
    expect(readProps.root).toBeDefined();
    expect(readProps.workspace).toBeDefined();

    const workspace = await openWorkspace(callRaw, cwd);
    expect(await call('close_workspace', { workspace })).toBe('Closed.');
  });
}, 15_000);

test('Python and JS eval retain separate state per workspace handle, including across reset', async () => {
  await withServer(async ({ call, callRaw, cwd }) => {
    const workspace = await openWorkspace(callRaw, cwd);
    const other = await openWorkspace(callRaw, cwd);
    const evalCell = (language: 'py' | 'js', code: string, options: Record<string, unknown> = {}) =>
      call('eval', { workspace, language, code, ...options });

    await evalCell('py', 'probe_py = 831');
    await evalCell('js', 'let probeJs = { count: 51 };');
    expect(await evalCell('py', 'print(probe_py + 1)')).toBe('832');
    expect(await evalCell('js', 'print(++probeJs.count)')).toBe('52');

    // Separate workspace handle on the same directory has isolated kernels.
    expect(await evalCell('py', `print('probe_py' in globals())`, { workspace: other })).toBe('False');
    expect(await evalCell('js', 'print(typeof probeJs)', { workspace: other })).toBe('undefined');

    // Resetting Python leaves JS state intact.
    expect(await evalCell('py', `print('probe_py' in globals())`, { reset: true })).toBe('False');
    expect(await evalCell('js', 'print(probeJs.count)')).toBe('52');

    // Closing the handle invalidates it cleanly.
    expect(await call('close_workspace', { workspace })).toBe('Closed.');
    expect(await call('eval', { workspace, language: 'js', code: 'print(probeJs)' }, true)).toContain(
      'Unknown workspace handle',
    );
    expect(await call('close_workspace', { workspace: other })).toBe('Closed.');
  });
}, 30_000);

test('Live TypeScript LSP, AST grep, and eval tool bridges (lsp, ast_grep, snapshot_read, read)', async () => {
  await withServer(async ({ call, callRaw, cwd }) => {
    const source = join(cwd, 'source.ts');
    await Promise.all([
      writeFile(join(cwd, 'tsconfig.json'), '{"compilerOptions":{"strict":true}}\n'),
      writeFile(source, 'export function count(n: number) { return n + 1; }\n'),
      writeFile(
        join(cwd, 'usage.ts'),
        'import { count } from "./source";\nconst answer: string = count(41);\nconst notACall = "count(123)";\n',
      ),
    ]);

    const workspace = await openWorkspace(callRaw, cwd);
    const references = { action: 'references', file: 'source.ts', line: 1, symbol: 'count' };

    // Live TypeScript LSP navigation, diagnostics, hover, symbols, and read-only guard.
    const refs = await call('lsp', { workspace, ...references });
    expect(refs).toContain('usage.ts');

    const diags = await call('lsp', { workspace, action: 'diagnostics', file: 'usage.ts' });
    expect(diags).toContain('not assignable');

    const hover = await call('lsp', { workspace, action: 'hover', file: 'source.ts', line: 1, symbol: 'count' });
    expect(hover).toContain('count');
    expect(hover).toContain('number');

    const fileSymbols = await call('lsp', { workspace, action: 'symbols', file: 'source.ts' });
    expect(fileSymbols).toContain('count');

    expect(
      await call(
        'lsp',
        {
          workspace,
          action: 'rename',
          file: 'source.ts',
          line: 1,
          symbol: 'count',
          new_name: 'tally',
          apply: true,
        },
        true,
      ),
    ).toMatch(/read-only/);

    // AST grep matches syntax calls while ignoring string literals.
    const matches = await call('ast_grep', {
      workspace,
      lang: 'typescript',
      pat: 'count($ARG)',
      path: 'usage.ts',
    });
    expect(matches).toContain('count(41)');
    expect(matches).not.toContain('count(123)');

    // JS eval bridge: tool.lsp, tool.ast_grep, tool.snapshot_read, and tool.read alias.
    const jsBridged = await call('eval', {
      workspace,
      language: 'js',
      code: [
        `const refsRes = await tool.lsp(${JSON.stringify(references)});`,
        `const astRes = await tool.ast_grep({ lang: 'typescript', pat: 'count($ARG)', path: 'usage.ts' });`,
        `const snapRes = await tool.snapshot_read({ path: 'source.ts:1' });`,
        `const aliasRes = await tool.read({ path: 'source.ts:1' });`,
        `const ok = refsRes.text.includes('usage.ts')`,
        `  && astRes.text.includes('count(41)')`,
        `  && !astRes.text.includes('count(123)')`,
        `  && /\\[source\\.ts#[A-F0-9]{4}\\]/i.test(snapRes.text)`,
        `  && /\\[source\\.ts#[A-F0-9]{4}\\]/i.test(aliasRes.text);`,
        `print(ok);`,
      ].join('\n'),
    });
    expect(jsBridged).toBe('true');

    // Python eval bridge: tool.lsp, tool.ast_grep, tool.snapshot_read, and tool.read alias.
    const pyBridged = await call('eval', {
      workspace,
      language: 'py',
      code: [
        `import re`,
        `refs_res = await tool.lsp(${JSON.stringify(references)})`,
        `ast_res = await tool.ast_grep(lang='typescript', pat='count($ARG)', path='usage.ts')`,
        `snap_res = await tool.snapshot_read(path='source.ts:1')`,
        `alias_res = await tool.read(path='source.ts:1')`,
        `ok = (`,
        `    'usage.ts' in refs_res.text`,
        `    and 'count(41)' in ast_res.text`,
        `    and 'count(123)' not in ast_res.text`,
        `    and bool(re.search(r'\\[source\\.ts#[A-F0-9]{4}\\]', snap_res.text, re.I))`,
        `    and bool(re.search(r'\\[source\\.ts#[A-F0-9]{4}\\]', alias_res.text, re.I))`,
        `)`,
        `print(ok)`,
      ].join('\n'),
    });
    expect(pyBridged).toBe('True');
  });
}, 45_000);

test('ast_edit and lsp_rename preview without writing; apply respects syntax and symbol identity', async () => {
  await withServer(async ({ call, callRaw, cwd }) => {
    const definition = join(cwd, 'math.ts');
    const consumer = join(cwd, 'main.ts');
    const original =
      'import { sum } from "./math";\nconst value = sum(1, 2);\nfunction shadow(sum: number) { return sum; }\nconst example = "sum(1, 2)";\n';
    await Promise.all([
      writeFile(join(cwd, 'tsconfig.json'), '{}'),
      writeFile(definition, 'export function sum(a: number, b: number) { return a + b; }\n'),
      writeFile(consumer, original),
    ]);

    const workspace = await openWorkspace(callRaw, cwd);

    // ast_edit preview leaves disk untouched; apply rewrites call expression only.
    const pattern = { workspace, path: '.', glob: 'main.ts', pat: 'sum($A, $B)', out: 'sum($B, $A)' };
    const astPreview = await call('ast_edit', pattern);
    expect(astPreview).toContain('sum(2, 1)');
    expect(await readFile(consumer, 'utf8')).toBe(original);

    await call('ast_edit', { ...pattern, apply: true });
    const swapped = original.replace('value = sum(1, 2)', 'value = sum(2, 1)');
    expect(await readFile(consumer, 'utf8')).toBe(swapped);

    // lsp_rename preview shows exact snippet edits without modifying files or shadowed/string occurrences.
    const target = { workspace, file: 'math.ts', line: 1, symbol: 'sum', new_name: 'add' };
    const preview = await call('lsp_rename', target);
    expect(preview).toMatch(/main\.ts:1:\d+[^\n]*import \{ sum \}[^\n]*→[^\n]*import \{ add \}/);
    expect(preview).toMatch(/main\.ts:2:\d+[^\n]*sum\(2, 1\)[^\n]*→[^\n]*add\(2, 1\)/);
    expect(preview).not.toMatch(/main\.ts:[34]:/);
    expect(await readFile(consumer, 'utf8')).toBe(swapped);
    expect(await readFile(definition, 'utf8')).toContain('function sum(');

    // Read-only lsp rejects rename even with apply: true.
    expect(await call('lsp', { ...target, action: 'rename', apply: true }, true)).toMatch(/read-only/);

    // lsp_rename apply updates definition and consumer references only.
    await call('lsp_rename', { ...target, apply: true });
    expect(await readFile(consumer, 'utf8')).toBe(
      swapped.replace('{ sum }', '{ add }').replace('value = sum', 'value = add'),
    );
    expect(await readFile(definition, 'utf8')).toContain('function add(');
  });
}, 45_000);

test('cold snapshot_read + block_edit (line edit, stale refusal, PUT N*:, cross-file CUT/PUT move)', async () => {
  await withServer(async ({ call, callRaw, cwd: root }) => {
    const linesFile = join(root, 'lines.txt');
    const modA = join(root, 'module_a.ts');
    const modB = join(root, 'module_b.ts');

    await Promise.all([
      writeFile(linesFile, 'alpha\nbeta\ngamma\n'),
      writeFile(
        modA,
        [
          'export function greet(name: string): string {',
          '  return `hi ${name}`;',
          '}',
          '',
          'export function helper(n: number): number {',
          '  return n * 2;',
          '}',
          '',
          'export const keep = true;',
          '',
        ].join('\n'),
      ),
      writeFile(modB, 'export const existing = 1;\n'),
    ]);

    // 1. Cold snapshot_read(root, path) opens a workspace and returns tag + structuredContent together.
    const coldResult = await callRaw('snapshot_read', { root, path: 'lines.txt:1-3' });
    expect(Boolean(coldResult.isError)).toBe(false);
    const coldText = extractText(coldResult);
    const firstLineJson = JSON.parse(coldText.slice(0, coldText.indexOf('\n'))) as { workspace: string };
    const structured = coldResult.structuredContent as { workspace?: string } | undefined;
    expect(typeof firstLineJson.workspace).toBe('string');
    expect(structured?.workspace).toBe(firstLineJson.workspace);
    const workspace = firstLineJson.workspace;

    const tag = coldText.match(/\[lines\.txt#[A-F0-9]{4}\]/i)![0];
    await call('block_edit', { workspace, input: `${tag}\nPUT 2.=2:\n+bravo` });
    expect(await readFile(linesFile, 'utf8')).toBe('alpha\nbravo\ngamma\n');

    // 2. Reject root + workspace together on snapshot_read and root on block_edit.
    expect(await call('snapshot_read', { root, workspace, path: 'lines.txt' }, true)).toContain(
      'instead of workspace',
    );
    expect(
      await call('block_edit', { root, input: `${tag}\nPUT 2.=2:\n+nope` }, true),
    ).toContain('instead of workspace');

    // 3. Stale-snapshot refusal when the file changes externally on disk.
    const freshRead = await call('snapshot_read', { workspace, path: 'lines.txt:1-3' });
    const staleTag = freshRead.match(/\[lines\.txt#[A-F0-9]{4}\]/i)![0];
    const external = 'alpha\nexternal\ngamma\n';
    await writeFile(linesFile, external);
    expect(
      await call('block_edit', { workspace, input: `${staleTag}\nPUT 2.=2:\n+conflict` }, true),
    ).toMatch(/changed|stale|re.?read/i);
    expect(await readFile(linesFile, 'utf8')).toBe(external);

    // 4. Structural AST block replacement (`PUT N*:`).
    const readA1 = await call('snapshot_read', { workspace, path: 'module_a.ts' });
    const tagA1 = readA1.match(/\[module_a\.ts#[A-F0-9]{4}\]/i)![0];
    await call('block_edit', {
      workspace,
      input: [
        tagA1,
        'PUT 1*:',
        '+export function greet(name: string): string {',
        '+  return `hello ${name}!`;',
        '+}',
      ].join('\n'),
    });
    const afterBlockEdit = await readFile(modA, 'utf8');
    expect(afterBlockEdit).toContain('return `hello ${name}!`;');
    expect(afterBlockEdit).toContain('export function helper(n: number): number {');
    expect(afterBlockEdit).toContain('export const keep = true;');

    // 5. Multi-file structural cut-and-move (`CUT N* @fn` -> `PUT <1 @fn`).
    const readA2 = await call('snapshot_read', { workspace, path: 'module_a.ts' });
    const tagA2 = readA2.match(/\[module_a\.ts#[A-F0-9]{4}\]/i)![0];
    const readB = await call('snapshot_read', { workspace, path: 'module_b.ts' });
    const tagB = readB.match(/\[module_b\.ts#[A-F0-9]{4}\]/i)![0];

    await call('block_edit', {
      workspace,
      input: `${tagA2}\nCUT 5* @fn\n\n${tagB}\nPUT <1 @fn`,
    });

    const finalA = await readFile(modA, 'utf8');
    const finalB = await readFile(modB, 'utf8');
    expect(finalA).toContain('return `hello ${name}!`;');
    expect(finalA).not.toContain('function helper');
    expect(finalA).toContain('export const keep = true;');
    expect(finalB).toBe(
      'export function helper(n: number): number {\n  return n * 2;\n}\nexport const existing = 1;\n',
    );
  });
}, 30_000);
