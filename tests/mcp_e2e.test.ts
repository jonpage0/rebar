import { expect, test } from 'bun:test';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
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

function buildServerEnv(overrides?: Record<string, string>): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (typeof value === 'string') {
      env[key] = value;
    }
  }
  env.AGY_DEVKIT_STATS = '0';
  if (overrides) {
    Object.assign(env, overrides);
  }
  return env;
}

async function withServer(
  run: (ctx: Harness) => Promise<void>,
  options?: { env?: Record<string, string> },
) {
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
        env: buildServerEnv(options?.env),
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

test('listTools exposes exactly the 10 complementary tools with no legacy or context tools', async () => {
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
      'undo',
    ]);

    for (const forbidden of [
      'read',
      'edit',
      'result',
      'results',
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
    const lspProps = lspTool.inputSchema.properties as Record<
      string,
      { enum?: string[]; type?: string; minimum?: number; maximum?: number }
    >;
    expect(lspProps.action?.enum).toContain('references');
    expect(lspProps.action?.enum).toContain('diagnostics');
    expect(lspProps.action?.enum).toContain('hover');
    expect(lspProps.action?.enum).toContain('symbols');
    expect(lspProps.action?.enum).toContain('impact');
    expect(lspProps.action?.enum).not.toContain('rename');
    expect(lspProps.new_name).toBeUndefined();
    expect(lspProps.depth?.type).toBe('integer');
    expect(lspProps.depth?.minimum).toBe(1);
    expect(lspProps.depth?.maximum).toBe(4);

    for (const editToolName of ['block_edit', 'ast_edit', 'lsp_rename']) {
      const editTool = tools.find(t => t.name === editToolName)!;
      const editProps = editTool.inputSchema.properties as Record<string, { type?: string }>;
      expect(editProps.diagnostics?.type).toBe('boolean');
    }

    const undoTool = tools.find(t => t.name === 'undo')!;
    const undoProps = undoTool.inputSchema.properties as Record<string, { type?: string }>;
    expect(undoTool.inputSchema.required).toEqual(['workspace']);
    expect(undoProps.tx_id?.type).toBe('string');
    expect(undoProps.list?.type).toBe('boolean');
    expect(undoProps.dry_run?.type).toBe('boolean');
    expect(undoProps.force?.type).toBe('boolean');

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

test('searchable result store (res_N) truncates large ast_grep preview and hydrates in Python & JS eval', async () => {
  await withServer(async ({ call, callRaw, cwd }) => {
    const packages: Array<[string, string, number]> = [
      ['pkg-a', 'a', 30],
      ['pkg-b', 'b', 40],
      ['pkg-c', 'c', 50],
    ];
    await Promise.all(
      packages.map(async ([dir, prefix, count]) => {
        const dirPath = join(cwd, dir);
        await mkdir(dirPath, { recursive: true });
        const lines = Array.from({ length: count }, (_, i) => `trackEvent("${prefix}_${i}");`);
        await writeFile(join(dirPath, 'calls.ts'), `${lines.join('\n')}\n`);
      }),
    );

    const workspace = await openWorkspace(callRaw, cwd);

    // 120 total matches should return a truncated top-50 preview + res_1 handle footer.
    const preview = await call('ast_grep', {
      workspace,
      lang: 'typescript',
      pat: 'trackEvent($ARG)',
    });
    const previewMatches = preview.match(/trackEvent\("[abc]_\d+"\)/g) ?? [];
    expect(previewMatches.length).toBe(50);
    expect(preview).toContain('[Full result saved as res_1 (120 total, showing 50).');
    expect(preview).toContain('await tool.result("res_1")');

    // Python eval cell groups all 120 matches by package via tool.result("res_1") without rerunning ast_grep.
    const pyOut = await call('eval', {
      workspace,
      language: 'py',
      code: [
        'import json',
        'from collections import Counter',
        'res = await tool.result("res_1")',
        'counts = Counter(item["path"].split("/")[0] for item in res.items)',
        'filtered = await tool.result("res_1", query="pkg-b", offset=5, limit=10)',
        'print(json.dumps({',
        '    "id": res.id,',
        '    "tool": res.tool,',
        '    "total": res.total,',
        '    "shown": res.shown,',
        '    "truncated": res.truncated,',
        '    "len": len(res),',
        '    "counts": dict(sorted(counts.items())),',
        '    "has_full_text": \'trackEvent("c_49")\' in res.text,',
        '    "filtered_matched": filtered["matched"],',
        '    "filtered_len": len(filtered.items),',
        '}))',
      ].join('\n'),
    });
    const pyData = JSON.parse(pyOut) as {
      id: string;
      tool: string;
      total: number;
      shown: number;
      truncated: boolean;
      len: number;
      counts: Record<string, number>;
      has_full_text: boolean;
      filtered_matched: number;
      filtered_len: number;
    };
    expect(pyData).toEqual({
      id: 'res_1',
      tool: 'ast_grep',
      total: 120,
      shown: 50,
      truncated: true,
      len: 120,
      counts: { 'pkg-a': 30, 'pkg-b': 40, 'pkg-c': 50 },
      has_full_text: true,
      filtered_matched: 40,
      filtered_len: 10,
    });

    // JS eval cell inspects saved handles via tool.results() + tool.last_result().
    const jsOut = await call('eval', {
      workspace,
      language: 'js',
      code: [
        'const list = await tool.results();',
        'const last = await tool.last_result();',
        'const byPkg = {};',
        'for (const item of last.items) {',
        '  const pkg = item.path.split("/")[0];',
        '  byPkg[pkg] = (byPkg[pkg] || 0) + 1;',
        '}',
        'print(JSON.stringify({',
        '  listLen: list.length,',
        '  firstId: list[0]?.id,',
        '  firstTotal: list[0]?.total,',
        '  lastId: last.id,',
        '  itemCount: last.items.length,',
        '  truncated: last.truncated,',
        '  byPkg,',
        '  textHasAll: last.text.includes(\'trackEvent("a_0")\') && last.text.includes(\'trackEvent("c_49")\'),',
        '}));',
      ].join('\n'),
    });
    const jsData = JSON.parse(jsOut) as {
      listLen: number;
      firstId: string;
      firstTotal: number;
      lastId: string;
      itemCount: number;
      truncated: boolean;
      byPkg: Record<string, number>;
      textHasAll: boolean;
    };
    expect(jsData).toEqual({
      listLen: 1,
      firstId: 'res_1',
      firstTotal: 120,
      lastId: 'res_1',
      itemCount: 120,
      truncated: true,
      byPkg: { 'pkg-a': 30, 'pkg-b': 40, 'pkg-c': 50 },
      textHasAll: true,
    });
  });
}, 30_000);

test('unified transactional undo lists, dry-runs, detects external conflicts, and reverts block_edit, ast_edit, and lsp_rename', async () => {
  await withServer(async ({ call, callRaw, cwd }) => {
    const notesFile = join(cwd, 'notes.txt');
    const mathFile = join(cwd, 'math.ts');
    const appFile = join(cwd, 'app.ts');

    const origNotes = 'line one\nline two\nline three\n';
    const origMath = 'export function compute(a: number, b: number): number { return a + b; }\n';
    const origApp = 'import { compute } from "./math";\nexport const result = compute(1, 2);\n';

    await Promise.all([
      writeFile(join(cwd, 'tsconfig.json'), '{"compilerOptions":{"strict":true}}\n'),
      writeFile(notesFile, origNotes),
      writeFile(mathFile, origMath),
      writeFile(appFile, origApp),
    ]);

    const workspace = await openWorkspace(callRaw, cwd);

    // tx_1: block_edit on notes.txt
    const snapNotes = await call('snapshot_read', { workspace, path: 'notes.txt' });
    const notesTag = snapNotes.match(/\[notes\.txt#[A-F0-9]{4}\]/i)![0];
    const blockOut = await call('block_edit', {
      workspace,
      input: `${notesTag}\nPUT 2.=2:\n+line TWO`,
    });
    expect(blockOut).toContain('Transaction: tx_1');
    expect(await readFile(notesFile, 'utf8')).toBe('line one\nline TWO\nline three\n');

    // tx_2: ast_edit(apply: true) on app.ts
    const astOut = await call('ast_edit', {
      workspace,
      path: 'app.ts',
      pat: 'compute($A, $B)',
      out: 'compute($B, $A)',
      apply: true,
    });
    expect(astOut).toContain('Transaction: tx_2');
    const swappedApp = 'import { compute } from "./math";\nexport const result = compute(2, 1);\n';
    expect(await readFile(appFile, 'utf8')).toBe(swappedApp);

    // tx_3: lsp_rename(apply: true) renaming compute -> calculate across math.ts and app.ts
    const renameOut = await call('lsp_rename', {
      workspace,
      file: 'math.ts',
      line: 1,
      symbol: 'compute',
      new_name: 'calculate',
      apply: true,
    });
    expect(renameOut).toContain('Transaction: tx_3');
    const renamedMath = 'export function calculate(a: number, b: number): number { return a + b; }\n';
    const renamedApp = 'import { calculate } from "./math";\nexport const result = calculate(2, 1);\n';
    expect(await readFile(mathFile, 'utf8')).toBe(renamedMath);
    expect(await readFile(appFile, 'utf8')).toBe(renamedApp);

    // undo({ list: true }) reports all 3 transactions.
    const listed = await call('undo', { workspace, list: true });
    expect(listed).toContain('tx_1');
    expect(listed).toContain('block_edit');
    expect(listed).toContain('tx_2');
    expect(listed).toContain('ast_edit');
    expect(listed).toContain('tx_3');
    expect(listed).toContain('lsp_rename');

    // undo({ dry_run: true }) previews latest tx_3 without touching disk.
    const dryRun = await call('undo', { workspace, dry_run: true });
    expect(dryRun).toContain('Dry run');
    expect(dryRun).toContain('tx_3');
    expect(await readFile(mathFile, 'utf8')).toBe(renamedMath);
    expect(await readFile(appFile, 'utf8')).toBe(renamedApp);

    // Clean undo reverts tx_3 (lsp_rename), then tx_2 (ast_edit).
    const undoTx3 = await call('undo', { workspace });
    expect(undoTx3).toContain('Undid tx_3');
    expect(await readFile(mathFile, 'utf8')).toBe(origMath);
    expect(await readFile(appFile, 'utf8')).toBe(swappedApp);

    const undoTx2 = await call('undo', { workspace });
    expect(undoTx2).toContain('Undid tx_2');
    expect(await readFile(appFile, 'utf8')).toBe(origApp);

    // External modification triggers conflict refusal on tx_1 unless force: true is passed.
    const externalNotes = 'line one\nexternal edit\nline three\n';
    await writeFile(notesFile, externalNotes);

    const conflictErr = await call('undo', { workspace, tx_id: 'tx_1' }, true);
    expect(conflictErr).toContain('Cannot undo tx_1');
    expect(conflictErr).toContain('force: true');
    expect(await readFile(notesFile, 'utf8')).toBe(externalNotes);

    // force: true overrides external conflict and restores original notes.txt.
    const forced = await call('undo', { workspace, tx_id: 'tx_1', force: true });
    expect(forced).toContain('Undid tx_1');
    expect(forced).toContain('force: true');
    expect(await readFile(notesFile, 'utf8')).toBe(origNotes);

    const listedAfter = await call('undo', { workspace, list: true });
    expect(listedAfter).toContain('[reverted]');
  });
}, 45_000);

test('block_edit with diagnostics: true reports post-edit TypeScript errors and clean fixes in the same response', async () => {
  await withServer(async ({ call, callRaw, cwd }) => {
    const checkFile = join(cwd, 'check.ts');
    await Promise.all([
      writeFile(join(cwd, 'tsconfig.json'), '{"compilerOptions":{"strict":true}}\n'),
      writeFile(checkFile, 'export const value: number = 42;\n'),
    ]);

    const workspace = await openWorkspace(callRaw, cwd);

    // Introduce a TypeScript type error with diagnostics: true.
    const read1 = await call('snapshot_read', { workspace, path: 'check.ts' });
    const tag1 = read1.match(/\[check\.ts#[A-F0-9]{4}\]/i)![0];
    const brokenOut = await call('block_edit', {
      workspace,
      input: `${tag1}\nPUT 1.=1:\n+export const value: number = "broken";`,
      diagnostics: true,
    });
    expect(brokenOut).toContain('Transaction: tx_1');
    expect(brokenOut).toContain('Diagnostics (post-edit):');
    expect(brokenOut).toContain('not assignable');

    // Fix the type error with diagnostics: true and verify clean 0 errors in the same response.
    const read2 = await call('snapshot_read', { workspace, path: 'check.ts' });
    const tag2 = read2.match(/\[check\.ts#[A-F0-9]{4}\]/i)![0];
    const fixedOut = await call('block_edit', {
      workspace,
      input: `${tag2}\nPUT 1.=1:\n+export const value: number = 99;`,
      diagnostics: true,
    });
    expect(fixedOut).toContain('Transaction: tx_2');
    expect(fixedOut).toContain('Diagnostics (post-edit):');
    expect(fixedOut).toContain('0 errors');
  });
}, 45_000);

test('lsp action: impact traces callers, highlights affected test files, and saves a queryable res_N handle', async () => {
  await withServer(async ({ call, callRaw, cwd }) => {
    await Promise.all([
      writeFile(join(cwd, 'tsconfig.json'), '{"compilerOptions":{"strict":true}}\n'),
      writeFile(
        join(cwd, 'core.ts'),
        'export function compute(x: number): number {\n  return x * 2;\n}\n',
      ),
      writeFile(
        join(cwd, 'service.ts'),
        'import { compute } from "./core";\n\nexport function runService(n: number): number {\n  return compute(n) + 1;\n}\n',
      ),
      writeFile(
        join(cwd, 'handler.ts'),
        'import { runService } from "./service";\n\nexport function handleRequest(input: number): number {\n  return runService(input);\n}\n',
      ),
      writeFile(
        join(cwd, 'service.test.ts'),
        [
          'import { compute } from "./core";',
          'import { runService } from "./service";',
          '',
          'export function testService(): number {',
          '  return runService(21);',
          '}',
          '',
          'export function testCompute(): number {',
          '  return compute(10);',
          '}',
          '',
        ].join('\n'),
      ),
    ]);

    const workspace = await openWorkspace(callRaw, cwd);

    const impact = await call('lsp', {
      workspace,
      action: 'impact',
      file: 'core.ts',
      line: 1,
      symbol: 'compute',
      depth: 2,
    });
    expect(impact).toContain('Impact analysis for `compute`');
    expect(impact).toContain('service.ts');
    expect(impact).toContain('Affected test files:');
    const affectedTests = impact.slice(impact.indexOf('Affected test files:'));
    expect(affectedTests).toContain('service.test.ts');
    expect(impact).toContain('[Result handle: res_1');

    // Verify the saved res_1 handle is queryable in eval via await tool.last_result().
    const evalOut = await call('eval', {
      workspace,
      language: 'js',
      code: [
        'const last = await tool.last_result();',
        'const paths = last.items.map(item => item.path);',
        'const hasCallHierarchy = last.items.some(item => item.via === "call_hierarchy");',
        'const hasHandlerD2 = last.items.some(item => item.path === "handler.ts" && item.depth === 2);',
        'const hasTestFlag = last.items.some(item => item.path === "service.test.ts" && item.is_test === true);',
        'print(JSON.stringify({',
        '  id: last.id,',
        '  tool: last.tool,',
        '  total: last.total,',
        '  count: last.items.length,',
        '  hasService: paths.includes("service.ts"),',
        '  hasTestFlag,',
        '  hasCallHierarchy,',
        '  hasHandlerD2,',
        '  textHasTestsSection: last.text.includes("Affected test files:"),',
        '}));',
      ].join('\n'),
    });
    const data = JSON.parse(evalOut) as {
      id: string;
      tool: string;
      total: number;
      count: number;
      hasService: boolean;
      hasTestFlag: boolean;
      hasCallHierarchy: boolean;
      hasHandlerD2: boolean;
      textHasTestsSection: boolean;
    };
    expect(data.id).toBe('res_1');
    expect(data.tool).toBe('lsp');
    expect(data.total).toBeGreaterThanOrEqual(2);
    expect(data.count).toBe(data.total);
    expect(data.hasService).toBe(true);
    expect(data.hasTestFlag).toBe(true);
    expect(data.textHasTestsSection).toBe(true);
    if (data.hasCallHierarchy) {
      expect(data.hasHandlerD2).toBe(true);
      expect(impact).toContain('handler.ts');
    }
  });
}, 45_000);

test('records local usage.jsonl telemetry and reports unused tools via agy-devkit stats', async () => {
  const statsDir = await mkdtemp(join(tmpdir(), 'agy-devkit-stats-e2e-'));
  const statsFile = join(statsDir, 'usage.jsonl');
  try {
    await withServer(
      async ({ call, callRaw, cwd }) => {
        await writeFile(join(cwd, 'sample.ts'), 'const x = count(1);\n');
        const workspace = await openWorkspace(callRaw, cwd);
        await call('ast_grep', { workspace, lang: 'typescript', pat: 'count($A)', path: 'sample.ts' });
        // Trigger one intentional error to verify error_calls + error_kind tracking.
        await call('lsp', { workspace, action: 'rename', file: 'sample.ts', line: 1, symbol: 'count' }, true);
        expect(await call('close_workspace', { workspace })).toBe('Closed.');
      },
      {
        env: {
          AGY_DEVKIT_STATS: '1',
          AGY_DEVKIT_STATS_FILE: statsFile,
        },
      },
    );

    const jsonProc = Bun.spawnSync([BIN, 'stats', '--file', statsFile, '--since', '7d', '--json'], {
      cwd: REPO_ROOT,
      stdout: 'pipe',
      stderr: 'pipe',
    });
    expect(jsonProc.exitCode).toBe(0);
    const report = JSON.parse(jsonProc.stdout.toString()) as {
      total_calls: number;
      sessions: number;
      ok_calls: number;
      error_calls: number;
      tools: Array<{ tool: string; calls: number; errors: number }>;
      unused_tools: string[];
      clients: Array<{ client: string; calls: number; sessions: number }>;
      workspaces: Array<{ workspace: string; calls: number }>;
    };

    expect(report.total_calls).toBe(4);
    expect(report.sessions).toBe(1);
    expect(report.ok_calls).toBe(3);
    expect(report.error_calls).toBe(1);
    expect(report.clients).toHaveLength(1);
    expect(report.clients[0]?.client).toBe('agy-devkit-e2e 1');
    expect(report.clients[0]?.calls).toBe(4);
    expect(report.workspaces).toHaveLength(1);
    expect(report.workspaces[0]?.calls).toBe(4);

    const lspStats = report.tools.find(t => t.tool === 'lsp');
    expect(lspStats?.calls).toBe(1);
    expect(lspStats?.errors).toBe(1);

    for (const used of ['open_workspace', 'ast_grep', 'lsp', 'close_workspace']) {
      expect(report.unused_tools).not.toContain(used);
    }
    for (const unused of ['eval', 'snapshot_read', 'block_edit', 'ast_edit', 'lsp_rename', 'undo']) {
      expect(report.unused_tools).toContain(unused);
    }

    const textProc = Bun.spawnSync([BIN, 'stats', '--file', statsFile, '--by-client'], {
      cwd: REPO_ROOT,
      stdout: 'pipe',
      stderr: 'pipe',
    });
    expect(textProc.exitCode).toBe(0);
    const rendered = textProc.stdout.toString();
    expect(rendered).toContain('Unused tools (0 calls):');
    expect(rendered).toContain('undo');
    expect(rendered).toContain('Clients:');
    expect(rendered).toContain('agy-devkit-e2e 1');

    const resetProc = Bun.spawnSync([BIN, 'stats', '--file', statsFile, '--reset', '--json'], {
      cwd: REPO_ROOT,
      stdout: 'pipe',
      stderr: 'pipe',
    });
    expect(resetProc.exitCode).toBe(0);
    const resetPayload = JSON.parse(resetProc.stdout.toString()) as { removed: boolean };
    expect(resetPayload.removed).toBe(true);
  } finally {
    await rm(statsDir, { recursive: true, force: true });
  }
}, 20_000);
