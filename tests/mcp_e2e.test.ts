import { expect, test } from 'bun:test';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { CallToolResultSchema } from '@modelcontextprotocol/sdk/types.js';

const REPO_ROOT = join(import.meta.dir, '..');
const BIN = process.env.REBAR_BIN ?? join(REPO_ROOT, 'target/debug/rebar');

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
  env.REBAR_STATS = '0';
  env.REBAR_JOURNAL = '0';
  if (overrides) {
    Object.assign(env, overrides);
  }
  return env;
}

async function withServer(
  run: (ctx: Harness) => Promise<void>,
  options?: { env?: Record<string, string>; clientName?: string; existingCwd?: string },
) {
  const ownsCwd = !options?.existingCwd;
  const cwd = options?.existingCwd ?? (await mkdtemp(join(tmpdir(), 'rebar-e2e-')));
  const client = new Client({ name: options?.clientName ?? 'rebar-e2e', version: '1' });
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
    if (ownsCwd) {
      await rm(cwd, { recursive: true, force: true });
    }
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

function planId(preview: string): string {
  const id = preview.match(/plan_id: (plan_[a-f0-9]{64})/)?.[1];
  if (!id) throw new Error("Missing plan ID in " + preview);
  return id;
}

test('listTools exposes exactly the 11 complementary tools with no legacy or context tools', async () => {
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
      'result_read',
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
    expect(lspProps.cochange?.type).toBe('boolean');

    const openWsTool = tools.find(t => t.name === 'open_workspace') as
      | (typeof tools[number] & { outputSchema?: { required?: string[] } })
      | undefined;
    expect(openWsTool?.outputSchema?.required).toEqual(['workspace']);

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
    expect(undoProps.preserve_edits?.type).toBe('boolean');
    for (const [name, flag] of [['lsp_rename', 'include_reexports'], ['ast_grep', 'captures']] as const) {
      const props = tools.find(tool => tool.name === name)!.inputSchema.properties as Record<string, {type: string}>;
      expect(props[flag]?.type).toBe('boolean');
    }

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

const hasIosSdk = process.platform === 'darwin' && !!Bun.which('sourcekit-lsp') &&
  Bun.spawnSync(['xcrun', '--sdk', 'iphonesimulator', '--show-sdk-path']).exitCode === 0;

test.skipIf(!hasIosSdk)('mixed iOS pod resolves Swift siblings and still reports real type errors', async () => {
  await withServer(async ({ callRaw, cwd }) => {
    const ios = join(cwd, 'ios');
    await mkdir(ios);
    await writeFile(join(ios, 'Sound.podspec'), "s.platform = :ios, '16.0'\ns.source_files = '*.{swift,m}'\n");
    await writeFile(join(ios, 'Device.m'), '#import <Foundation/Foundation.h>\n');
    await writeFile(join(ios, 'Tone.swift'), 'struct Tone { let pitch: Int }\n');
    const file = join(ios, 'Mixer.swift');
    const args = { workspace: cwd, action: 'diagnostics', file };
    await writeFile(file, 'func pitch(_ tone: Tone) -> Int { tone.pitch }\n');
    const valid = await callRaw('lsp', args);
    expect(valid.structuredContent).toMatchObject({ state: 'partial', issues: 0, server: 'sourcekit-lsp' });
    expect(extractText(valid)).toContain('iOS Simulator SDK fallback');
    await writeFile(file, 'func pitch(_ tone: Tone) -> String { tone.pitch }\n');
    const invalid = await callRaw('lsp', args);
    expect(invalid.structuredContent).toMatchObject({ state: 'partial', issues: 1 });
    expect(extractText(invalid)).toMatch(/Int.*String/);
  });
}, 60_000);

test.skipIf(!Bun.which('sourcekit-lsp') || !Bun.which('swift'))('real SourceKit-LSP handles a cold Swift package, fixes, cross-file navigation, rename and undo', async () => {
  await withServer(async ({ call, cwd }) => {
    const module = join(cwd, 'Sources', 'Sound');
    await mkdir(module, { recursive: true });
    await writeFile(join(cwd, 'Package.swift'), '// swift-tools-version: 5.9\nimport PackageDescription\nlet package = Package(name:"Sound", targets:[.target(name:"Sound")])\n');
    const def = join(module, 'Tone.swift');
    const use = join(module, 'Mixer.swift');
    const original = 'func run() -> Int { twice(3) }\n';
    await writeFile(def, 'public func twice(_ x: Int) -> Int { x * 2 }\n');
    await writeFile(use, original);
    const build = Bun.spawn(['swift', 'build', '--package-path', cwd], { stdout: 'ignore', stderr: 'inherit' });
    expect(await build.exited).toBe(0);
    await writeFile(use, 'func run() -> Int { twice("bad") }\n');
    const check = { workspace: cwd, action: 'diagnostics', file: use };
    expect(await call('lsp', check)).toContain('[error]');
    await writeFile(use, original);
    expect(await call('lsp', check)).toContain('no issues (via sourcekit-lsp)');
    const target = { workspace: cwd, file: def, line: 1, symbol: 'twice' };
    expect(await call('lsp', { ...target, action: 'definition', file: use })).toContain('Tone.swift');
    expect(await call('lsp', { ...target, action: 'hover' })).toContain('Int');
    expect(await call('lsp', { ...target, action: 'references' })).toContain('Mixer.swift');
    const rename = { ...target, new_name: 'doubled' };
    const preview = await call('lsp_rename', rename);
    expect(preview).toContain('Mixer.swift');
    await call('lsp_rename', { ...rename, apply: true, plan_id: planId(preview) });
    expect(await readFile(use, 'utf8')).toContain('doubled(3)');
    await call('undo', { workspace: cwd });
    expect(await readFile(use, 'utf8')).toBe(original);
  });
}, 120_000);

test('AST plans bind the workspace, match set and bytes, and reject malformed output', async () => {
  await withServer(async ({ call, callRaw, cwd }) => {
    const a=join(cwd,'a.ts');
    const b=join(cwd,'b.ts');
    const workspace=await openWorkspace(callRaw,cwd);
    const original='const value = foo(1);\n';
    await writeFile(a,original);
    const pattern={ workspace, path:'.', pat:'foo($X)',out:'bar($X)' };
    const preview=await callRaw('ast_edit',pattern);
    const { plan_id, diff_id }=preview.structuredContent as {plan_id:string; diff_id:string};
    expect(plan_id).toEqual(planId(extractText(preview)));
    const diff=await call('result_read',{workspace,id:diff_id,query:'bar'});
    expect(diff).toContain('+const value = bar(1);');
    const apply={...pattern,plan_id,apply:true};
    expect(await call('ast_edit',{...pattern,apply:true},true)).toContain('plan_id');
    expect(await call('ast_edit',{...apply,workspace:await openWorkspace(callRaw,cwd)},true)).toContain('Preview again');
    expect(await call('ast_edit',{...pattern,out:'broken('},true)).toContain('invalid syntax');
    await writeFile(b,'const other = foo(2);\n');
    expect(await call('ast_edit',apply,true)).toContain('Preview again');
    expect(await readFile(b,'utf8')).toContain('foo(2)');
    expect(await readFile(a,'utf8')).toBe(original);
    await rm(b);
    await writeFile(a,'// new context\n'+original);
    expect(await call('ast_edit',apply,true)).toContain('Preview again');
    expect(await readFile(a,'utf8')).toBe('// new context\n'+original);
  });
});

test('live lookup verifies indexed bytes and only translates matching UTF-8 spans', async () => {
  await withServer(async ({ callRaw, call, cwd }) => {
    const file='lib.ts';
    const bytes='// 🏔\nexport function identity(x: number){return x;}\n';
    const version=new Bun.CryptoHasher('sha256').update(bytes).digest('hex');
    await writeFile(join(cwd,'tsconfig.json'),'{}');
    await writeFile(join(cwd,file),bytes);
    const input={workspace:cwd,file,action:'locate',start_byte:Buffer.byteLength('// 🏔\n'),version};
    const matching=await callRaw('lsp',input);
    expect(matching.structuredContent).toMatchObject({matches:true,span_start:{line:2,column:1}});
    expect(await call('lsp',{...input,start_byte:4},true)).toContain('UTF-8');
    await writeFile(join(cwd,file),'\n\n'+bytes);
    const moved=await callRaw('lsp',{...input,symbol:'identity'});
    expect(moved.structuredContent).toMatchObject({matches:false,resolution:'unique',candidates:[{line:4}]});
    expect(moved.structuredContent).not.toHaveProperty('span_start');
    expect(await call('lsp',{...input,file:join(cwd,file)},true)).toContain('relative');
    expect(await call('lsp',{...input,file:'absent.ts'},true)).toContain('not found');
  });
},45_000);

test('impact pages keep all collected references and batches distinguish skipped files', async () => {
  await withServer(async ({ callRaw, call, cwd }) => {
    await writeFile(join(cwd,'tsconfig.json'),'{}');
    await writeFile(join(cwd,'lib.ts'),'export const answer = 42;\n');
    await writeFile(join(cwd,'note.md'),'hi');
    for(const file of ['a.ts','b.ts','c.test.ts']){
      await writeFile(join(cwd,file),'import { answer } from "./lib";\nexport const n: string = answer;\n');
    }
    const input={workspace:cwd,file:'lib.ts'};
    const impact=await call('lsp',{...input,action:'impact',symbol:'answer',line:1,limit:1,cochange:false});
    expect(impact).toContain('more affected location');
    expect(impact).not.toContain('Coverage warning');
    const id=impact.match(/res_\d+/)?.[0];
    const page=await callRaw('result_read',{workspace:cwd,id,limit:1});
    expect(page.structuredContent).toMatchObject({returned:1,next_offset:1});
    expect(await call('result_read',{workspace:cwd,id,offset:1})).toContain('c.test.ts');
    const status=await callRaw('lsp',{...input, action:'status'});
    expect(status.structuredContent).toMatchObject({state:'ready'});
    const batch=await callRaw('lsp',{workspace:cwd,action:'diagnostics',files:['lib.ts','note.md','missing.ts','a.ts','a.ts']});
    expect(batch.structuredContent).toMatchObject({checked:2,unchecked:2,files:{
      'lib.ts':{state:'clean'},'a.ts':{state:'issues'},'missing.ts':{state:'missing'},'note.md':{state:'unsupported'}
    }});
  });
},45_000);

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

    await call('ast_edit', { ...pattern, apply: true, plan_id: planId(astPreview) });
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
    await writeFile(consumer, swapped + 'sum(3, 4);\n');
    expect(await call('lsp_rename', { ...target, apply: true, plan_id: planId(preview) }, true)).toContain('Preview again');
    expect(await readFile(definition, 'utf8')).toContain('function sum(');
    await writeFile(consumer, swapped);
    const current = await call('lsp_rename', target);
    await call('lsp_rename', { ...target, apply: true, plan_id: planId(current) });
    expect(await readFile(consumer, 'utf8')).toBe(
      swapped.replace('{ sum }', '{ add }').replace('value = sum', 'value = add'),
    );
    expect(await readFile(definition, 'utf8')).toContain('function add(');
  });
}, 45_000);

for (const server of ['tsrs', 'tsgo']) {
  test.skipIf(!Bun.which(server))(`project rename follows re-exports in one guarded transaction via ${server}`, async () => {
    await withServer(async ({ call, callRaw, cwd }) => {
      const before = {
        'lib.ts': 'export function rank(n: number) { return n; }\nexport const api = { rank };\n',
        'barrel.ts': '/*🍋*/ export { rank, rank as mobile } from "./lib";\n',
        'entry.ts': 'export { rank, mobile } from "./barrel";\n',
        'app.ts': 'import { rank, mobile } from "./entry";\nimport * as bar from "./barrel";\nexport const stats = { rank };\nexport const total = rank(1) + mobile(2) + bar.rank(3);\n',
        'alias.ts': 'import { rank as order } from "./entry";\nexport const x = order(42);\n',
        'other.ts': 'export const rank = "rank";\n',
      };
      const after = {
        'lib.ts': 'export function score(n: number) { return n; }\nexport const api = { rank: score };\n',
        'barrel.ts': '/*🍋*/ export { score, score as mobile } from "./lib";\n',
        'entry.ts': 'export { score, mobile } from "./barrel";\n',
        'app.ts': 'import { score, mobile } from "./entry";\nimport * as bar from "./barrel";\nexport const stats = { rank: score };\nexport const total = score(1) + mobile(2) + bar.score(3);\n',
        'alias.ts': 'import { score as order } from "./entry";\nexport const x = order(42);\n',
        'other.ts': before['other.ts'],
      };
      async function check(files: Record<string, string>) {
        for (const [file, expected] of Object.entries(files)) {
          expect(await readFile(join(cwd, file), 'utf8')).toBe(expected);
        }
      }
      await writeFile(join(cwd, 'tsconfig.json'), '{}');
      for (const [file, content] of Object.entries(before)) await writeFile(join(cwd, file), content);
      const workspace = await openWorkspace(callRaw, cwd);
      const local = { workspace, file: 'lib.ts', line: 1, symbol: 'rank', new_name: 'score' };
      const target = { ...local, include_reexports: true };
      const ordinary = await call('lsp_rename', local);
      expect(ordinary).toContain('score as rank');
      const preview = await call('lsp_rename', target);
      expect(preview).toContain('Includes 2 unaliased re-export');
      expect(preview).toContain('other.ts');
      expect(preview).toContain('export const rank = "rank"');
      expect(preview).not.toContain('score as rank');
      await check(before);
      const apply = { ...target, apply: true, plan_id: planId(preview) };
      expect(await call('lsp_rename', apply, true)).toContain('Refused to apply');
      expect(await call('lsp_rename', { ...apply, force: true, plan_id: planId(ordinary) }, true)).toContain('Preview again');
      // Changing the warning on the same line must invalidate even a forced plan.
      const other = join(cwd, 'other.ts');
      await writeFile(other, 'export const rank = "different";\n');
      expect(await call('lsp_rename', { ...apply, force: true }, true)).toContain('Preview again');
      await writeFile(other, before['other.ts']);
      const consumer = join(cwd, 'app.ts');
      await writeFile(consumer, before['app.ts'] + '// concurrent change\n');
      expect(await call('lsp_rename', { ...apply, force: true }, true)).toContain('Preview again');
      await writeFile(consumer, before['app.ts']);
      await check(before);
      const barrel = join(cwd, 'barrel.ts');
      const collision = before['barrel.ts'] + 'export const score = 2;\n';
      await writeFile(barrel, collision);
      expect(await call('lsp_rename', target, true)).toContain('already exports');
      await check({ ...before, 'barrel.ts': collision });
      await writeFile(barrel, before['barrel.ts']);
      const fresh = await call('lsp_rename', target);
      const result = await call('lsp_rename', { ...apply, force: true, plan_id: planId(fresh), diagnostics: true });
      expect(result).toContain('Transaction: tx_1');
      expect(result).toContain('0 errors');
      await check(after);
      expect(await call('undo', { workspace, list: true })).toContain('transactions (1)');
      const later = '// user work\n';
      await writeFile(consumer, after['app.ts'] + later);
      const undo = { workspace, tx_id: 'tx_1', preserve_edits: true };
      expect(await call('undo', { workspace, tx_id: 'tx_1' }, true)).toContain('Cannot undo');
      expect(await call('undo', { ...undo, dry_run: true })).toContain('preserve newer edits');
      const conflict = after['app.ts'].replace('score(1)', 'score(100)') + later;
      await writeFile(consumer, conflict);
      expect(await call('undo', undo, true)).toContain('Cannot undo');
      await check({ ...after, 'app.ts': conflict });
      await writeFile(consumer, after['app.ts'] + later);
      expect(await call('undo', undo)).toContain('Undid tx_1');
      await check({ ...before, 'app.ts': before['app.ts'] + later });
    }, { env: { REBAR_TS_SERVER: server } });
  }, 60_000);
}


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

test('saved captures expose syntax to JS, Python and result_read without another source scan', async () => {
  await withServer(async ({ call, cwd }) => {
    const file = join(cwd, 'calls.ts');
    await writeFile(file, [
      'publish("🍋", /* message */ 2_000, payload);',
      'publish("test", config.wait ?? 999);',
      'publish();',
      'publish(log(2, 3), 15);',
    ].join('\n'));
    const args = { workspace: cwd, path: 'calls.ts', pat: 'publish($$$ARGS)' };
    const plain = await call('ast_grep', args);
    expect(plain).not.toContain('row.captures');
    const plainPage = JSON.parse(await call('result_read', { workspace: cwd, id: 'res_1' }));
    expect(plainPage.items[0].captures).toBeUndefined();
    const preview = await call('ast_grep', { ...args, captures: true, limit: 1 });
    expect(preview).toContain('4 total, showing 1');
    expect(preview).toContain("tool.result('res_2')");
    await rm(file);
    const page = JSON.parse(await call('result_read', { workspace: cwd, id: 'res_2' }));
    const first = page.items[0];
    expect(first.captures.ARGS.map((n: {kind: string}) => n.kind)).toEqual(['string', 'number', 'identifier']);
    const delay = first.captures.ARGS[1];
    expect(delay.text).toBe('2_000');
    expect(Buffer.from(first.text).subarray(delay.start_byte, delay.end_byte).toString()).toBe('2_000');
    expect(page.items[1].captures.ARGS[1].kind).toBe('binary_expression');
    expect(page.items[2].captures.ARGS).toEqual([]);
    expect(page.items[3].captures.ARGS[0].text).toBe('log(2, 3)');
    const js = await call('eval', { workspace: cwd, language: 'js',
      code: "const rows=(await tool.result('res_2')).items; print(rows.map(r=>r.captures.ARGS.length).join(','))" });
    expect(js).toContain('3,2,0,2');
    const py = await call('eval', { workspace: cwd, language: 'py',
      code: "print((await tool.result('res_2')).items[3]['captures']['ARGS'][1]['text'])" });
    expect(py).toContain('15');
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
    expect(preview).toContain('result_read(id="res_1", offset=50, limit=50)');
    expect(preview).not.toContain('await tool.result');
    const page = JSON.parse(await call('result_read', { workspace, id: 'res_1', offset: 50, limit: 50 }));
    expect(page.items[0].text).toBe('trackEvent("b_20")');
    expect(page.next_offset).toBe(100);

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
    const rewrite = {
      workspace,
      path: 'app.ts',
      pat: 'compute($A, $B)',
      out: 'compute($B, $A)',
    };
    const astOut = await call('ast_edit', {
      ...rewrite, apply: true, plan_id: planId(await call('ast_edit', rewrite)),
    });
    expect(astOut).toContain('Transaction: tx_2');
    const swappedApp = 'import { compute } from "./math";\nexport const result = compute(2, 1);\n';
    expect(await readFile(appFile, 'utf8')).toBe(swappedApp);

    // tx_3: lsp_rename(apply: true) renaming compute -> calculate across math.ts and app.ts
    const rename = {
      workspace,
      file: 'math.ts',
      line: 1,
      symbol: 'compute',
      new_name: 'calculate',
    };
    const renameOut = await call('lsp_rename', {
      ...rename, apply: true, plan_id: planId(await call('lsp_rename', rename)),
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

test('records local usage.jsonl telemetry and reports unused tools via rebar stats', async () => {
  const statsDir = await mkdtemp(join(tmpdir(), 'rebar-stats-e2e-'));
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
          REBAR_STATS: '1',
          REBAR_STATS_FILE: statsFile,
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
    expect(report.clients[0]?.client).toBe('rebar-e2e 1');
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
    expect(rendered).toContain('rebar-e2e 1');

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

test('Antigravity client caps eval output <= 8 KiB, spills to res_N, and supports regex + BM25 search', async () => {
  await withServer(
    async ({ call, callRaw, cwd }) => {
      const workspace = await openWorkspace(callRaw, cwd);

      const spilled = await call('eval', {
        workspace,
        language: 'py',
        code: [
          'for i in range(400):',
          '    if i == 120:',
          '        print(f"line_{i:03d}: billing invoice payment retry timeout")',
          '    elif i == 240:',
          '        print(f"line_{i:03d}: billing retry billing retry billing invoice payment")',
          '    else:',
          '        print(f"line_{i:03d}: routine log entry payload " + "x" * 24)',
        ].join('\n'),
      });
      expect(Buffer.byteLength(spilled, 'utf8')).toBeLessThanOrEqual(8192);
      expect(spilled).toContain('[Full result saved as res_1');
      // D5: Python eval spill emits valid Python kwargs (`offset=..., limit=...`, `regex=True`), never JS object literals.
      expect(spilled).toContain('regex=True');
      expect(spilled).not.toContain('{ offset:');

      // D4 + D5: Follow the emitted Python `offset=` hint directly inside a Python cell and verify it
      // executes without NameError and returns the exact first omitted line right after the head block!
      const offsetMatch = spilled.match(/await tool\.result\("res_1", offset=(\d+), limit=(\d+)\)/);
      expect(offsetMatch).not.toBeNull();
      const nextOffset = Number(offsetMatch![1]);
      const headChunk = spilled.split('\n... [omitted ')[0]!;
      const lastHeadLine = headChunk.trimEnd().split('\n').at(-1)!;
      expect(lastHeadLine).toContain(`line_${String(nextOffset - 1).padStart(3, '0')}:`);

      // Python regex + multi-term BM25 ranking + executing emitted Python continuation call verbatim.
      const pyQuery = await call('eval', {
        workspace,
        language: 'py',
        code: [
          'import json',
          `next_page = ${offsetMatch![0]}`,
          'rx = await tool.result("res_1", query=r"line_120:.*timeout$", regex=True)',
          'bm = await tool.result("res_1", query="billing retry")',
          'print(json.dumps({',
          '    "next_first_line": next_page.items[0]["line"],',
          '    "rx_count": len(rx.items),',
          '    "rx_line": rx.items[0]["line"],',
          '    "bm_count": len(bm.items),',
          '    "bm_top_line": bm.items[0]["line"],',
          '}))',
        ].join('\n'),
      });
      expect(JSON.parse(pyQuery)).toEqual({
        next_first_line: nextOffset + 1,
        rx_count: 1,
        rx_line: 121,
        bm_count: 2,
        bm_top_line: 241,
      });

      // JS regex search over the same handle.
      const jsQuery = await call('eval', {
        workspace,
        language: 'js',
        code: [
          'const rx = await tool.result("res_1", { query: "line_240:.*invoice", regex: true });',
          'print(JSON.stringify({ count: rx.items.length, line: rx.items[0]?.line }));',
        ].join('\n'),
      });
      expect(JSON.parse(jsQuery)).toEqual({ count: 1, line: 241 });
    },
    { clientName: 'antigravity-e2e' },
  );
}, 30_000);

test('snapshot_read :outline, session dedup + :full bypass, and block_edit sym: addressing', async () => {
  await withServer(async ({ call, callRaw, cwd }) => {
    const file = join(cwd, 'service.ts');
    await writeFile(
      file,
      [
        'export class Worker {',
        '  run(x: number): number {',
        '    return x + 1;',
        '  }',
        '}',
        '',
        'export class Runner {',
        '  run(x: number): number {',
        '    return x + 2;',
        '  }',
        '}',
        '',
        'export function helper(n: number): number {',
        '  return n * 3;',
        '}',
        '',
      ].join('\n'),
    );

    const workspace = await openWorkspace(callRaw, cwd);

    // 1. Folded AST outline + budgeted outline with explicit omission disclosure.
    const outline = await call('snapshot_read', { workspace, path: 'service.ts:outline' });
    expect(outline).toContain('[service.ts#');
    expect(outline).toContain('Worker::run');
    expect(outline).toContain('Runner::run');
    expect(outline).toContain('helper');

    const budgeted = await call('snapshot_read', { workspace, path: 'service.ts:outline:budget=260' });
    expect(budgeted).toContain('omitted=');

    // 2. Full read followed by unchanged repeat triggers compact 1-line session dedup; :full re-emits.
    const full1 = await call('snapshot_read', { workspace, path: 'service.ts' });
    const tag1 = full1.match(/\[service\.ts#[A-F0-9]{4}\]/i)![0];
    expect(full1).toContain('return n * 3;');

    const deduped = await call('snapshot_read', { workspace, path: 'service.ts' });
    expect(deduped).toContain('unchanged since earlier read in this session');
    expect(deduped).not.toContain('return n * 3;');

    const forced = await call('snapshot_read', { workspace, path: 'service.ts:full' });
    expect(forced).toContain('return n * 3;');

    // D3: eval bridge `tool.read` bypasses dedup AND never suppresses model's first read.
    await writeFile(join(cwd, 'bridge_only.txt'), 'bridge line 1\nbridge line 2\n');
    const evalBridgeOut = await call('eval', {
      workspace,
      language: 'py',
      code: [
        'a = await tool.read(path="service.ts:1-3")',
        'b = await tool.read(path="bridge_only.txt")',
        'print("return x + 1;" in a.text and "unchanged since earlier" not in a.text and len(b.text) > 0)',
      ].join('\n'),
    });
    expect(evalBridgeOut).toBe('True');
    const modelFirstBridgeFile = await call('snapshot_read', { workspace, path: 'bridge_only.txt' });
    expect(modelFirstBridgeFile).toContain('1:bridge line 1');
    expect(modelFirstBridgeFile).not.toContain('unchanged since earlier');

    // 3. Ambiguous unqualified `sym:run` fails loudly listing both candidates.
    const ambigErr = await call(
      'block_edit',
      {
        workspace,
        input: `${tag1}\nPUT sym:run:\n+  run(x: number): number {\n+    return x;\n+  }`,
      },
      true,
    );
    expect(ambigErr).toContain('Worker::run');
    expect(ambigErr).toContain('Runner::run');

    // 4. Qualified `sym:Worker::run` replaces exact method cleanly, and D2 post-edit re-read
    // returns fresh lines under the new tag (never a false "unchanged" dedup stub).
    await call('block_edit', {
      workspace,
      input: [
        tag1,
        'PUT sym:Worker::run:',
        '+  run(x: number): number {',
        '+    return x + 100;',
        '+  }',
      ].join('\n'),
    });
    const updated = await readFile(file, 'utf8');
    expect(updated).toContain('return x + 100;');
    expect(updated).toContain('return x + 2;');

    const postEditRead = await call('snapshot_read', { workspace, path: 'service.ts:1-5' });
    expect(postEditRead).toContain('return x + 100;');
    expect(postEditRead).not.toContain('unchanged since earlier');
  });
}, 30_000);

test('lsp impact degrades cleanly to tree-sitter fallback and surfaces HEAD-anchored git co-change partners', async () => {
  await withServer(async ({ call, callRaw, cwd }) => {
    const runGit = (args: string[], date?: string) => {
      const env = buildServerEnv({
        GIT_AUTHOR_NAME: 'Rebar E2E',
        GIT_AUTHOR_EMAIL: 'e2e@rebar.fm',
        GIT_COMMITTER_NAME: 'Rebar E2E',
        GIT_COMMITTER_EMAIL: 'e2e@rebar.fm',
        ...(date ? { GIT_AUTHOR_DATE: date, GIT_COMMITTER_DATE: date } : {}),
      });
      const proc = Bun.spawnSync(
        [
          'git',
          '-c',
          'core.fsmonitor=false',
          '-c',
          'core.hooksPath=/dev/null',
          '-c',
          'commit.gpgsign=false',
          '-c',
          'tag.gpgsign=false',
          ...args,
        ],
        { cwd, env, stdout: 'pipe', stderr: 'pipe' },
      );
      expect(proc.exitCode).toBe(0);
    };

    runGit(['init', '-b', 'main']);

    // Use Ruby (.rb) so no LSP server is configured -> exercises Tier 2 tree-sitter fallback + Tier 3 git co-change.
    const dates = [
      '2021-06-01T00:00:00Z',
      '2021-06-03T00:00:00Z',
      '2021-06-05T00:00:00Z',
      '2021-06-07T00:00:00Z',
    ];
    for (let i = 0; i < dates.length; i++) {
      await writeFile(join(cwd, 'pricing.rb'), `def calc_total(n)\n  n * ${i + 2}\nend\n`);
      await writeFile(
        join(cwd, 'checkout.rb'),
        `def finish(n)\n  # calc_total(0)\n  calc_total(n)\nend\n`,
      );
      await writeFile(join(cwd, 'pricing_test.rb'), `def test_calc\n  calc_total(5)\nend\n`);
      await writeFile(join(cwd, 'schema.sql'), `-- version ${i + 1}\n`);
      runGit(['add', '.']);
      runGit(['commit', '-m', `rev ${i + 1}`], dates[i]);
    }

    const workspace = await openWorkspace(callRaw, cwd);
    const impact = await call('lsp', {
      workspace,
      action: 'impact',
      file: 'pricing.rb',
      line: 1,
      symbol: 'calc_total',
    });
    expect(impact).toContain('tree-sitter (syntactic heuristic');
    expect(impact).toContain('checkout.rb');
    expect(impact).toContain('Affected test files:');
    expect(impact).toContain('pricing_test.rb');
    expect(impact).toContain('Co-change partners (git heuristic');
    expect(impact).toContain('schema.sql');

    // cochange: false suppresses git co-change section.
    const noCochange = await call('lsp', {
      workspace,
      action: 'impact',
      file: 'pricing.rb',
      line: 1,
      symbol: 'calc_total',
      cochange: false,
    });
    expect(noCochange).not.toContain('Co-change partners');
    expect(noCochange).not.toContain('schema.sql');
  });
}, 30_000);

test('durable edit journal survives MCP server restart, supports offline rebar undo, and doctor prints schema footprint', async () => {
  const cwd = await mkdtemp(join(tmpdir(), 'rebar-journal-ws-'));
  const journalDir = await mkdtemp(join(tmpdir(), 'rebar-journal-store-'));
  const target = join(cwd, 'config.txt');
  const original = 'mode=alpha\nport=8080\n';
  const modified = 'mode=beta\nport=8080\n';

  try {
    await writeFile(target, original);
    const env = { REBAR_JOURNAL: '1', REBAR_JOURNAL_DIR: journalDir };

    // Session 1: commit a block_edit, then exit the MCP server completely.
    await withServer(
      async ({ call, callRaw }) => {
        const workspace = await openWorkspace(callRaw, cwd);
        const snap = await call('snapshot_read', { workspace, path: 'config.txt' });
        const tag = snap.match(/\[config\.txt#[A-F0-9]{4}\]/i)![0];
        const editOut = await call('block_edit', {
          workspace,
          input: `${tag}\nPUT 1.=1:\n+mode=beta`,
        });
        expect(editOut).toContain('Transaction: tx_1');
        expect(await readFile(target, 'utf8')).toBe(modified);
      },
      { env, existingCwd: cwd },
    );

    // Session 2 (fresh MCP server process): undo list sees tx_1 from disk!
    await withServer(
      async ({ call, callRaw }) => {
        const workspace = await openWorkspace(callRaw, cwd);
        const listed = await call('undo', { workspace, list: true });
        expect(listed).toContain('tx_1');
        expect(listed).toContain('config.txt');
      },
      { env, existingCwd: cwd },
    );

    // Offline CLI `rebar undo`: --list, --dry-run, and apply recover original file cleanly!
    const cliEnv = buildServerEnv(env);
    const dryProc = Bun.spawnSync(
      [BIN, 'undo', '--workspace', cwd, '--dry-run', '--json'],
      { cwd: REPO_ROOT, env: cliEnv, stdout: 'pipe', stderr: 'pipe' },
    );
    expect(dryProc.exitCode).toBe(0);
    const dryJson = JSON.parse(dryProc.stdout.toString()) as { tx_id: string; dry_run: boolean };
    expect(dryJson.tx_id).toBe('tx_1');
    expect(dryJson.dry_run).toBe(true);
    expect(await readFile(target, 'utf8')).toBe(modified);

    const later = 'user=true\n';
    await writeFile(target, modified + later);
    const undoProc = Bun.spawnSync([BIN, 'undo', '--workspace', cwd, '--tx-id', 'tx_1', '--preserve-edits'], {
      cwd: REPO_ROOT,
      env: cliEnv,
      stdout: 'pipe',
      stderr: 'pipe',
    });
    expect(undoProc.exitCode).toBe(0);
    expect(undoProc.stdout.toString()).toContain('Undid tx_1');
    expect(await readFile(target, 'utf8')).toBe(original + later);

    // rebar doctor --json reports schema_footprint alongside binaries and profiles.
    const docProc = Bun.spawnSync([BIN, 'doctor', '--json'], {
      cwd: REPO_ROOT,
      env: cliEnv,
      stdout: 'pipe',
      stderr: 'pipe',
    });
    expect(docProc.exitCode).toBe(0);
    const docJson = JSON.parse(docProc.stdout.toString()) as {
      version: string;
      schema_footprint: { tool_count: number; tools_list_bytes: number; total_est_tokens: number };
    };
    expect(docJson.version).toBe((await Bun.file(join(REPO_ROOT, 'package.json')).json()).version);
    expect(docJson.schema_footprint.tool_count).toBe(11);
    expect(docJson.schema_footprint.tools_list_bytes).toBeGreaterThan(2000);
    expect(docJson.schema_footprint.total_est_tokens).toBeGreaterThan(500);
  } finally {
    await rm(cwd, { recursive: true, force: true });
    await rm(journalDir, { recursive: true, force: true });
  }
}, 30_000);

test('path-based and omitted workspace auto-reuse, snapshot_read range+limit tolerance, and block_edit context echo', async () => {
  const repoRoot = await mkdtemp(join(tmpdir(), 'rebar-auto-ws-'));
  const ledgerPath = join(repoRoot, 'usage.jsonl');
  try {
    const gitDir = join(repoRoot, '.git');
    const srcDir = join(repoRoot, 'packages', 'core', 'src');
    await mkdir(gitDir, { recursive: true });
    await mkdir(srcDir, { recursive: true });
    const target = join(srcDir, 'calc.ts');
    await writeFile(
      target,
      [
        'export const a = 1;',
        'export const b = 2;',
        'export const c = 3;',
        'export const d = 4;',
        'export const e = 5;',
        '',
      ].join('\n'),
    );

    await withServer(
      async ({ call }) => {
        // 1. Omitted workspace on snapshot_read with absolute path + redundant limit matching inline range.
        const readOut = await call('snapshot_read', {
          path: `${target}:1-5:full`,
          limit: 5,
        });
        const header = readOut.split('\n')[0]!;
        expect(header).toMatch(/^\[packages\/core\/src\/calc\.ts#[A-F0-9]{4}\]$/i);

        // 2. Passing absolute directory path as workspace to block_edit reuses the inferred workspace and echoes 2-line N| context.
        const editOut = await call('block_edit', {
          workspace: repoRoot,
          input: `${header}\nPUT 3.=3:\n+export const c = 30;`,
        });
        expect(editOut).toContain('1|export const a = 1;');
        expect(editOut).toContain('2|export const b = 2;');
        expect(editOut).toContain('3:export const c = 30;');
        expect(editOut).toContain('4|export const d = 4;');
        expect(editOut).toContain('5|export const e = 5;');

        // 3. Omitted workspace on ast_grep finds the edited node cleanly.
        const grepOut = await call('ast_grep', {
          path: target,
          pat: 'export const c = $V',
        });
        expect(grepOut).toContain('30');

        // 4. Undo and close_workspace both accept the absolute directory path directly.
        const undoOut = await call('undo', { workspace: repoRoot });
        expect(undoOut).toContain('Undid tx_1');
        expect(await readFile(target, 'utf8')).toContain('export const c = 3;');

        const closeOut = await call('close_workspace', { workspace: repoRoot });
        expect(closeOut).toBe('Closed.');
      },
      { env: { REBAR_STATS: '1', REBAR_STATS_FILE: ledgerPath } },
    );

    const statsOut = Bun.spawnSync([BIN, 'stats', '--json'], {
      cwd: REPO_ROOT,
      env: buildServerEnv({ REBAR_STATS: '1', REBAR_STATS_FILE: ledgerPath }),
      stdout: 'pipe',
      stderr: 'pipe',
    });
    expect(statsOut.exitCode).toBe(0);
    const stats = JSON.parse(statsOut.stdout.toString()) as {
      total_calls: number;
      error_calls: number;
      workspaces: Array<{ workspace: string; calls: number }>;
    };
    expect(stats.total_calls).toBe(5);
    expect(stats.error_calls).toBe(0);
    expect(stats.workspaces[0]?.calls).toBe(5);
  } finally {
    await rm(repoRoot, { recursive: true, force: true });
  }
}, 30_000);
