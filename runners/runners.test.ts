import { describe, expect, test } from 'bun:test';
import { spawn, spawnSync, type ChildProcessWithoutNullStreams } from 'node:child_process';
import { copyFile, mkdir, mkdtemp, realpath, rm, unlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

type ToolName = 'snapshot_read' | 'read' | 'lsp' | 'ast_grep' | 'result' | 'results';

type OutboundFrame =
  | { type: 'ready' }
  | { type: 'stdout'; id: string; data: string }
  | { type: 'stderr'; id: string; data: string }
  | { type: 'tool_call'; id: string; evalId: string; name: ToolName; args: Record<string, unknown> }
  | { type: 'done'; id: string; ok: boolean; value?: string; error?: string };

type ToolHandler = (
  call: { id: string; evalId: string; name: ToolName; args: Record<string, unknown> },
) => Promise<{ text: string; isError?: boolean }> | { text: string; isError?: boolean };

interface EvalOutcome {
  ok: boolean;
  stdout: string;
  stderr: string;
  value?: string;
  error?: string;
  toolCalls: Array<{ id: string; name: string; args: Record<string, unknown> }>;
}

class RunnerClient {
  readonly proc: ChildProcessWithoutNullStreams;
  private buffer = '';
  private nextId = 0;
  private readyResolve!: () => void;
  private readyReject!: (err: Error) => void;
  readonly ready: Promise<void>;
  private exitPromise: Promise<{ code: number | null; signal: NodeJS.Signals | null }>;
  private protocolErrors: string[] = [];
  private stderrRaw = '';
  private pendingEvals = new Map<
    string,
    {
      stdout: string;
      stderr: string;
      toolCalls: Array<{ id: string; name: string; args: Record<string, unknown> }>;
      onToolCall?: ToolHandler;
      resolve: (outcome: EvalOutcome) => void;
      reject: (err: Error) => void;
    }
  >();

  constructor(command: string, args: string[], cwd?: string) {
    this.ready = new Promise((resolve, reject) => {
      this.readyResolve = resolve;
      this.readyReject = reject;
    });
    this.proc = spawn(command, args, {
      cwd,
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    this.proc.stdout.setEncoding('utf8');
    this.proc.stderr.setEncoding('utf8');
    this.proc.stderr.on('data', (chunk: string) => {
      this.stderrRaw += chunk;
    });
    this.proc.stdout.on('data', (chunk: string) => {
      this.buffer += chunk;
      let nl: number;
      while ((nl = this.buffer.indexOf('\n')) !== -1) {
        const line = this.buffer.slice(0, nl).trim();
        this.buffer = this.buffer.slice(nl + 1);
        if (!line) continue;
        let frame: OutboundFrame;
        try {
          frame = JSON.parse(line) as OutboundFrame;
        } catch {
          this.protocolErrors.push(`Non-JSON line on protocol stdout: ${JSON.stringify(line)}`);
          continue;
        }
        this.handleFrame(frame);
      }
    });
    this.exitPromise = new Promise((resolve) => {
      this.proc.once('exit', (code, signal) => {
        const err = new Error(
          `Worker exited unexpectedly (code=${code}, signal=${signal}, stderr=${this.stderrRaw})`,
        );
        this.readyReject(err);
        for (const pending of this.pendingEvals.values()) {
          pending.reject(err);
        }
        this.pendingEvals.clear();
        resolve({ code, signal });
      });
    });
  }

  private handleFrame(frame: OutboundFrame) {
    if (frame.type === 'ready') {
      this.readyResolve();
      return;
    }
    if (frame.type === 'stdout') {
      const pending = this.pendingEvals.get(frame.id);
      if (pending) pending.stdout += frame.data;
      return;
    }
    if (frame.type === 'stderr') {
      const pending = this.pendingEvals.get(frame.id);
      if (pending) pending.stderr += frame.data;
      return;
    }
    if (frame.type === 'tool_call') {
      const pending = this.pendingEvals.get(frame.evalId);
      if (!pending) return;
      pending.toolCalls.push({ id: frame.id, name: frame.name, args: frame.args });
      const handler = pending.onToolCall;
      if (!handler) {
        this.send({
          type: 'tool_result',
          id: frame.id,
          text: `Unexpected tool call: ${frame.name}`,
          isError: true,
        });
        return;
      }
      Promise.resolve(handler(frame))
        .then((res) => {
          this.send({
            type: 'tool_result',
            id: frame.id,
            text: res.text,
            isError: Boolean(res.isError),
          });
        })
        .catch((err) => {
          this.send({
            type: 'tool_result',
            id: frame.id,
            text: String(err),
            isError: true,
          });
        });
      return;
    }
    if (frame.type === 'done') {
      const pending = this.pendingEvals.get(frame.id);
      if (!pending) return;
      this.pendingEvals.delete(frame.id);
      pending.resolve({
        ok: frame.ok,
        stdout: pending.stdout,
        stderr: pending.stderr,
        value: frame.value,
        error: frame.error,
        toolCalls: pending.toolCalls,
      });
    }
  }

  send(payload: Record<string, unknown>) {
    if (!this.proc.stdin.destroyed) {
      this.proc.stdin.write(JSON.stringify(payload) + '\n');
    }
  }

  async eval(
    code: string,
    opts?: { cwd?: string; onToolCall?: ToolHandler },
  ): Promise<EvalOutcome> {
    const id = `eval-${++this.nextId}`;
    const promise = new Promise<EvalOutcome>((resolve, reject) => {
      this.pendingEvals.set(id, {
        stdout: '',
        stderr: '',
        toolCalls: [],
        onToolCall: opts?.onToolCall,
        resolve,
        reject,
      });
    });
    const msg: Record<string, unknown> = { type: 'eval', id, code };
    if (opts?.cwd !== undefined) msg.cwd = opts.cwd;
    this.send(msg);
    return promise;
  }

  assertCleanProtocol() {
    expect(this.protocolErrors).toEqual([]);
  }

  async closeViaExit(): Promise<{ code: number | null; signal: NodeJS.Signals | null }> {
    this.send({ type: 'exit' });
    return this.exitPromise;
  }

  async closeViaEof(): Promise<{ code: number | null; signal: NodeJS.Signals | null }> {
    this.proc.stdin.end();
    return this.exitPromise;
  }

  kill() {
    if (!this.proc.killed) {
      this.proc.kill('SIGKILL');
    }
  }
}

function hasCommand(cmd: string): boolean {
  const res = spawnSync(cmd, ['--version'], { stdio: 'ignore' });
  return res.status === 0;
}

const RUNNERS_DIR = import.meta.dir;
const PY_RUNNER = join(RUNNERS_DIR, 'runner.py');
const JS_RUNNER = join(RUNNERS_DIR, 'runner.js');

async function withWorker(
  command: string,
  args: string[],
  fn: (client: RunnerClient) => Promise<void>,
) {
  const client = new RunnerClient(command, args);
  try {
    await client.ready;
    await fn(client);
    client.assertCleanProtocol();
    const exit = await client.closeViaExit();
    expect(exit.code).toBe(0);
  } finally {
    client.kill();
  }
}

const PACKAGE_COUNTS: ReadonlyArray<readonly [string, number]> = [
  ['pkg-a', 1000],
  ['pkg-b', 800],
  ['pkg-c', 600],
  ['pkg-d', 500],
  ['pkg-e', 400],
  ['pkg-f', 350],
  ['pkg-g', 200],
  ['pkg-h', 150],
];

function buildSyntheticAstMatches() {
  const items: Array<{ package: string; file: string; line: number; text: string }> = [];
  let seq = 0;
  for (const [pkg, count] of PACKAGE_COUNTS) {
    for (let i = 0; i < count; i++) {
      seq++;
      items.push({
        package: pkg,
        file: `packages/${pkg}/src/file_${i % 20}.ts`,
        line: (i % 200) + 1,
        text: `callTarget(arg_${seq})`,
      });
    }
  }
  return items;
}

describe('Python runner (runners/runner.py)', () => {
  test('persists state, isolates workers, and handles imports/functions/dataclasses', async () => {
    const w1 = new RunnerClient('python3', [PY_RUNNER]);
    const w2 = new RunnerClient('python3', [PY_RUNNER]);
    try {
      await Promise.all([w1.ready, w2.ready]);

      const r1 = await w1.eval('probe_py = 831');
      expect(r1.ok).toBe(true);
      expect(r1.stdout).toBe('');
      expect(r1.value).toBeUndefined();

      const r2 = await w1.eval('print(probe_py + 1)');
      expect(r2.ok).toBe(true);
      expect(r2.stdout).toBe('832\n');
      expect(r2.value).toBeUndefined();

      const rOther = await w2.eval("print('probe_py' in globals())");
      expect(rOther.ok).toBe(true);
      expect(rOther.stdout).toBe('False\n');

      await w1.eval('import math\nfrom dataclasses import dataclass\n@dataclass\nclass Pt:\n    x: int\n    y: int\ndef dist(p):\n    return math.hypot(p.x, p.y)');
      const r3 = await w1.eval('dist(Pt(3, 4))');
      expect(r3.ok).toBe(true);
      expect(r3.value).toBe('5.0');

      w1.assertCleanProtocol();
      w2.assertCleanProtocol();
      expect((await w1.closeViaExit()).code).toBe(0);
      expect((await w2.closeViaEof()).code).toBe(0);
    } finally {
      w1.kill();
      w2.kill();
    }
  });

  test('captures stdout/stderr/buffer and protects protocol fd from raw os.write(1, ...)', async () => {
    await withWorker('python3', [PY_RUNNER], async (client) => {
      const res = await client.eval(`
import os, sys
print("hello", 42)
sys.stdout.buffer.write(b"buf-out\\n")
sys.stderr.write("err-line\\n")
os.write(1, b"NOT_JSON_RAW_FD1\\n")
1 + 2
`);
      expect(res.ok).toBe(true);
      expect(res.stdout).toBe('hello 42\nbuf-out\n');
      expect(res.stderr).toBe('err-line\n');
      expect(res.value).toBe('3');
    });
  });

  test('supports top-level await, bidirectional tool.* calls, errors, and concurrent gather', async () => {
    await withWorker('python3', [PY_RUNNER], async (client) => {
      const res1 = await client.eval(
        `
res = await tool.lsp({"action": "references", "file": "source.ts", "line": 1, "symbol": "count"})
print(res.text, res["text"], res.is_error, res.isError, res["is_error"], res["isError"])
`,
        {
          onToolCall: (call) => {
            expect(call.name).toBe('lsp');
            expect(call.args).toEqual({
              action: 'references',
              file: 'source.ts',
              line: 1,
              symbol: 'count',
            });
            return { text: 'usage.ts:2', isError: false };
          },
        },
      );
      expect(res1.ok).toBe(true);
      expect(res1.stdout).toBe('usage.ts:2 usage.ts:2 False False False False\n');

      // snapshot_read + read alias with keyword arguments + tool error
      const resSnap = await client.eval(
        `
s = await tool.snapshot_read(path="source.ts:1-2")
print(s.is_error, s.text)
`,
        {
          onToolCall: (call) => {
            expect(call.name).toBe('snapshot_read');
            expect(call.args).toEqual({ path: 'source.ts:1-2' });
            return { text: '[source.ts#ABCD]\n1:export {}', isError: false };
          },
        },
      );
      expect(resSnap.ok).toBe(true);
      expect(resSnap.stdout).toBe('False [source.ts#ABCD]\n1:export {}\n');

      // Keyword arguments + tool error
      const resErr = await client.eval(
        `
r = await tool.read(path="missing.ts")
print(r.is_error, r.isError, r["text"])
`,
        {
          onToolCall: (call) => {
            expect(call.name).toBe('read');
            expect(call.args).toEqual({ path: 'missing.ts' });
            return { text: 'ENOENT: missing.ts', isError: true };
          },
        },
      );
      expect(resErr.ok).toBe(true);
      expect(resErr.stdout).toBe('True True ENOENT: missing.ts\n');

      // Concurrent out-of-order asyncio.gather
      const resGather = await client.eval(
        `
import asyncio
a, b = await asyncio.gather(
    tool.read({"path": "slow.ts"}),
    tool.ast_grep({"lang": "typescript", "pat": "foo($X)"}),
)
print(a.text + "|" + b.text)
`,
        {
          onToolCall: async (call) => {
            if (call.name === 'read') {
              await new Promise((r) => setTimeout(r, 40));
              return { text: 'first', isError: false };
            }
            return { text: 'second', isError: false };
          },
        },
      );
      expect(resGather.ok).toBe(true);
      expect(resGather.stdout).toBe('first|second\n');
    });
  });

  test('supports cwd switching and survives exceptions, SyntaxError, and SystemExit', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'agy-py-cwd-'));
    try {
      const expectedDir = await realpath(dir);
      await withWorker('python3', [PY_RUNNER], async (client) => {
        await client.eval('keep = "alive"');
        const cwdRes = await client.eval('import os; print(os.path.realpath(os.getcwd()))', {
          cwd: dir,
        });
        expect(cwdRes.ok).toBe(true);
        expect(cwdRes.stdout.trim()).toBe(expectedDir);

        const badCwd = await client.eval('print(1)', { cwd: join(dir, 'nope-missing') });
        expect(badCwd.ok).toBe(false);
        expect(badCwd.error).toBeTruthy();

        const runtimeErr = await client.eval('1 / 0');
        expect(runtimeErr.ok).toBe(false);
        expect(runtimeErr.error).toContain('ZeroDivisionError');

        const syntaxErr = await client.eval('def broken(:');
        expect(syntaxErr.ok).toBe(false);
        expect(syntaxErr.error).toContain('SyntaxError');

        const exitErr = await client.eval('import sys; sys.exit(2)');
        expect(exitErr.ok).toBe(false);
        expect(exitErr.error).toContain('SystemExit');

        const stillAlive = await client.eval('print(keep)');
        expect(stillAlive.ok).toBe(true);
        expect(stillAlive.stdout).toBe('alive\n');
      });
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test('handles SIGINT in both sync and async cells while keeping worker alive', async () => {
    await withWorker('python3', [PY_RUNNER], async (client) => {
      await client.eval('preserved = 99');

      // 1. Sync sleep interrupted by SIGINT
      const syncPromise = client.eval('import time; time.sleep(10)');
      await new Promise((r) => setTimeout(r, 120));
      client.proc.kill('SIGINT');
      const syncRes = await syncPromise;
      expect(syncRes.ok).toBe(false);
      expect(syncRes.error).toContain('KeyboardInterrupt');

      // 2. Async sleep interrupted by SIGINT
      const asyncPromise = client.eval('import asyncio; await asyncio.sleep(10)');
      await new Promise((r) => setTimeout(r, 120));
      client.proc.kill('SIGINT');
      const asyncRes = await asyncPromise;
      expect(asyncRes.ok).toBe(false);
      expect(asyncRes.error).toContain('KeyboardInterrupt');

      // 3. Worker still alive with state intact
      const after = await client.eval('print(preserved + 1)');
      expect(after.ok).toBe(true);
      expect(after.stdout).toBe('100\n');
    });
  });

  test('supports tool.result, tool.last_result, tool.results, disk-backed hydration, and error handling', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'agy-py-results-'));
    try {
      const matches = buildSyntheticAstMatches();
      expect(matches.length).toBe(4000);
      const res2JsonPath = join(dir, 'res_2.json');
      const res2TextPath = join(dir, 'res_2.txt');
      await writeFile(
        res2JsonPath,
        JSON.stringify({
          id: 'res_2',
          tool: 'ast_grep',
          summary: '4000 matches across 8 packages',
          total: 4000,
          shown: 50,
          truncated: true,
          path: res2JsonPath,
          text_path: res2TextPath,
          items: matches,
        }),
        'utf8',
      );

      await withWorker('python3', [PY_RUNNER], async (client) => {
        // 1. Inline small result via tool.result("res_1"), tool.last_result(), tool.result(), and filter kwargs
        const inlinePayload = {
          id: 'res_1',
          tool: 'lsp',
          summary: '2 references',
          total: 2,
          shown: 2,
          truncated: false,
          path: join(dir, 'res_1.json'),
          text_path: join(dir, 'res_1.txt'),
          items: [
            { path: 'a.ts', line: 10 },
            { path: 'b.ts', line: 20 },
          ],
          text: 'a.ts:10\nb.ts:20\n',
        };
        const rInline = await client.eval(
          `
r1 = await tool.result("res_1")
print(
    r1.id, r1.tool, r1.summary, r1.total, r1.shown, r1.truncated,
    len(r1), len(r1["items"]), r1["total"], r1.get("summary"), r1.get("missing", "fallback"),
    r1.text == "a.ts:10\\nb.ts:20\\n", r1["text"] == r1.text,
    "StoredResult" in repr(r1) and "res_1" in repr(r1),
)
r_last = await tool.last_result()
r_def = await tool.result()
r_filt = await tool.result("res_1", query="b.ts", offset=0, limit=1)
print(r_last.id, r_def.id, r_filt.matched, r_filt["offset"], len(r_filt), r_filt.items[0]["path"])
`,
          {
            onToolCall: (call) => {
              expect(call.name).toBe('result');
              if (call.args.query === 'b.ts') {
                expect(call.args).toEqual({ id: 'res_1', query: 'b.ts', offset: 0, limit: 1 });
                return {
                  text: JSON.stringify({
                    id: 'res_1',
                    tool: 'lsp',
                    summary: '2 references',
                    total: 2,
                    matched: 1,
                    offset: 0,
                    returned: 1,
                    path: join(dir, 'res_1.json'),
                    text_path: join(dir, 'res_1.txt'),
                    items: [{ path: 'b.ts', line: 20 }],
                  }),
                  isError: false,
                };
              }
              return { text: JSON.stringify(inlinePayload), isError: false };
            },
          },
        );
        expect(rInline.ok).toBe(true);
        expect(rInline.toolCalls.map((c) => c.args)).toEqual([
          { id: 'res_1' },
          { id: 'latest' },
          {},
          { id: 'res_1', query: 'b.ts', offset: 0, limit: 1 },
        ]);
        expect(rInline.stdout).toBe(
          'res_1 lsp 2 references 2 2 False 2 2 2 2 references fallback True True True\n' +
            'res_1 res_1 1 0 1 b.ts\n',
        );

        // 2. Large disk-backed result: envelope omits items & text; res_2.txt does NOT exist yet
        const rBig = await client.eval(
          `
from collections import Counter
big = await tool.result("res_2")
counts = Counter(m["package"] for m in big.items)
summary_repr = repr(big)
print(
    len(big), big.total, big.shown, big.truncated,
    counts["pkg-a"], counts["pkg-d"], counts["pkg-h"], sum(counts.values()),
    "res_2" in summary_repr and "items=4000" in summary_repr,
)
`,
          {
            onToolCall: (call) => {
              expect(call.name).toBe('result');
              expect(call.args).toEqual({ id: 'res_2' });
              return {
                text: JSON.stringify({
                  id: 'res_2',
                  tool: 'ast_grep',
                  summary: '4000 matches across 8 packages',
                  total: 4000,
                  shown: 50,
                  truncated: true,
                  path: res2JsonPath,
                  text_path: res2TextPath,
                }),
                isError: false,
              };
            },
          },
        );
        expect(rBig.ok).toBe(true);
        expect(rBig.stdout).toBe('4000 4000 50 True 1000 500 150 4000 True\n');

        // Create res_2.txt AFTER hydration to prove .text is genuinely lazy, then unlink to prove caching
        const fullText = 'full-text-header\n4000 matches rendered\n';
        await writeFile(res2TextPath, fullText, 'utf8');
        const rLazyText = await client.eval('print(big.text == "full-text-header\\n4000 matches rendered\\n", big["text"] == big.text)');
        expect(rLazyText.ok).toBe(true);
        expect(rLazyText.stdout).toBe('True True\n');

        await unlink(res2TextPath);
        const rCachedText = await client.eval('print(big.text == "full-text-header\\n4000 matches rendered\\n")');
        expect(rCachedText.ok).toBe(true);
        expect(rCachedText.stdout).toBe('True\n');

        // 3. tool.results() listing multiple stored results (attribute + dict access + json_path fallback)
        const rList = await client.eval(
          `
entries = await tool.results()
print(
    len(entries),
    entries[0].id, entries[0]["id"], entries[0].total, entries[0]["total"], entries[0].truncated,
    entries[1].id, entries[1].path.endswith("res_1.json"),
)
`,
          {
            onToolCall: (call) => {
              expect(call.name).toBe('results');
              expect(call.args).toEqual({});
              return {
                text: JSON.stringify([
                  {
                    id: 'res_2',
                    tool: 'ast_grep',
                    summary: '4000 matches across 8 packages',
                    total: 4000,
                    shown: 50,
                    truncated: true,
                    path: res2JsonPath,
                    text_path: res2TextPath,
                  },
                  {
                    id: 'res_1',
                    tool: 'lsp',
                    summary: '2 references',
                    total: 2,
                    shown: 2,
                    truncated: false,
                    json_path: join(dir, 'res_1.json'),
                    text_path: join(dir, 'res_1.txt'),
                  },
                ]),
                isError: false,
              };
            },
          },
        );
        expect(rList.ok).toBe(true);
        expect(rList.stdout).toBe('2 res_2 res_2 4000 4000 True res_1 True\n');

        // 4. Unknown result ID (isError: true) raises cleanly without crashing worker
        const rMissingUncaught = await client.eval('await tool.result("res_999")', {
          onToolCall: (call) => {
            expect(call.name).toBe('result');
            expect(call.args).toEqual({ id: 'res_999' });
            return { text: 'Unknown result handle: res_999', isError: true };
          },
        });
        expect(rMissingUncaught.ok).toBe(false);
        expect(rMissingUncaught.error).toContain('RuntimeError');
        expect(rMissingUncaught.error).toContain('Unknown result handle: res_999');

        const rMissingCaught = await client.eval(
          `
try:
    await tool.result("res_999")
except RuntimeError as exc:
    print("caught:", exc)
`,
          {
            onToolCall: () => ({ text: 'Unknown result handle: res_999', isError: true }),
          },
        );
        expect(rMissingCaught.ok).toBe(true);
        expect(rMissingCaught.stdout).toBe('caught: Unknown result handle: res_999\n');

        const rResultsErr = await client.eval('await tool.results()', {
          onToolCall: () => ({ text: 'Result store unavailable', isError: true }),
        });
        expect(rResultsErr.ok).toBe(false);
        expect(rResultsErr.error).toContain('RuntimeError');
        expect(rResultsErr.error).toContain('Result store unavailable');

        // Worker still alive with previous cell state intact
        const rAlive = await client.eval('print(len(big), big.id)');
        expect(rAlive.ok).toBe(true);
        expect(rAlive.stdout).toBe('4000 res_2\n');
      });
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test('forwards regex option on tool.result and tool.last_result', async () => {
    await withWorker('python3', [PY_RUNNER], async (client) => {
      const seenCalls: Array<Record<string, unknown>> = [];
      const res = await client.eval(
        `
r1 = await tool.result("res_1", query="foo.*bar", regex=True, offset=2, limit=5)
r2 = await tool.last_result(query="^error\\\\d+", regex=True)
r3 = await tool.result("res_1", query="plain", regex=False)
r4 = await tool.last_result(query="default_mode")
print(r1.id, r2.id, r3.id, r4.id)
`,
        {
          onToolCall: (call) => {
            expect(call.name).toBe('result');
            seenCalls.push(call.args);
            return {
              text: JSON.stringify({
                id: call.args.id ?? 'res_1',
                tool: 'eval',
                summary: 'matched',
                total: 1,
                shown: 1,
                truncated: false,
                items: [{ line: 1, text: 'foo_bar' }],
              }),
              isError: false,
            };
          },
        },
      );
      expect(res.ok).toBe(true);
      expect(seenCalls).toEqual([
        { id: 'res_1', query: 'foo.*bar', regex: true, offset: 2, limit: 5 },
        { id: 'latest', query: '^error\\d+', regex: true },
        { id: 'res_1', query: 'plain', regex: false },
        { id: 'latest', query: 'default_mode' },
      ]);
      expect(res.stdout).toBe('res_1 latest res_1 latest\n');
    });
  });
});

function runJsSuite(runtimeName: string, command: string) {
  describe(`JS runner (runners/runner.js on ${runtimeName})`, () => {
    test('persists let, const, var, destructuring, function, class, and closures across cells', async () => {
      const w1 = new RunnerClient(command, [JS_RUNNER]);
      const w2 = new RunnerClient(command, [JS_RUNNER]);
      try {
        await Promise.all([w1.ready, w2.ready]);

        // Exact server.test.ts contract
        const r1 = await w1.eval('let probeJs = { count: 51 };');
        expect(r1.ok).toBe(true);
        expect(r1.value).toBeUndefined();

        const r2 = await w1.eval('print(++probeJs.count)');
        expect(r2.ok).toBe(true);
        expect(r2.stdout).toBe('52\n');
        expect(r2.value).toBeUndefined();

        // Separate worker isolation
        const rOther = await w2.eval('print(typeof probeJs)');
        expect(rOther.ok).toBe(true);
        expect(rOther.stdout).toBe('undefined\n');

        // Closures see reassignments of top-level let across cells
        await w1.eval('let n = 10;\nfunction readN() { return n; }');
        await w1.eval('n = 25;');
        const rClosure = await w1.eval('readN()');
        expect(rClosure.ok).toBe(true);
        expect(rClosure.value).toBe('25');

        // Function hoisting within a cell + async/generator functions
        const rHoist = await w1.eval(`
print(tripled(7));
function tripled(x) { return x * 3; }
async function asyncAdd(a, b) { return a + b; }
function* genTwo() { yield 1; yield 2; }
`);
        expect(rHoist.ok).toBe(true);
        expect(rHoist.stdout).toBe('21\n');
        const rAsyncFn = await w1.eval('print(await asyncAdd(3, 4), [...genTwo()].join(","))');
        expect(rAsyncFn.ok).toBe(true);
        expect(rAsyncFn.stdout).toBe('7 1,2\n');

        // Destructuring (object, array, defaults, rest, computed key) + const/var + uninitialized let
        await w1.eval(`
const key = 'dyn';
const { a, b: renamed = 5, [key]: dynVal, ...restObj } = { a: 1, dyn: 9, extra: true };
let [first, , third = 30, ...tail] = [10, 20, undefined, 40, 50];
var legacy = 'ok';
let emptyVar;
`);
        const rDestruct = await w1.eval(
          'print(a, renamed, dynVal, restObj.extra, first, third, tail.length, legacy, emptyVar)',
        );
        expect(rDestruct.ok).toBe(true);
        expect(rDestruct.stdout).toBe('1 5 9 true 10 30 2 ok undefined\n');

        // Re-declaring const/let in a later cell succeeds smoothly
        const rRedecl = await w1.eval('const a = 999;\nprint(a)');
        expect(rRedecl.ok).toBe(true);
        expect(rRedecl.stdout).toBe('999\n');

        // Classes and subclassing across cells
        await w1.eval('class Base { constructor(v) { this.v = v; } get() { return this.v; } }');
        await w1.eval('class Sub extends Base { get() { return super.get() * 2; } }');
        const rClass = await w1.eval('new Sub(21).get()');
        expect(rClass.ok).toBe(true);
        expect(rClass.value).toBe('42');

        // Block-scoped let does NOT clobber top-level variable
        const rBlock = await w1.eval('let scoped = 1;\n{ let scoped = 99; print(scoped); }\nprint(scoped);');
        expect(rBlock.ok).toBe(true);
        expect(rBlock.stdout).toBe('99\n1\n');

        w1.assertCleanProtocol();
        w2.assertCleanProtocol();
        expect((await w1.closeViaExit()).code).toBe(0);
        expect((await w2.closeViaEof()).code).toBe(0);
      } finally {
        w1.kill();
        w2.kill();
      }
    });

    test('captures print, console.*, process.stdout/stderr, and trailing expression values', async () => {
      await withWorker(command, [JS_RUNNER], async (client) => {
        // print/console.log return undefined so done.value is omitted
        const res = await client.eval(`
print(52);
print(true);
print("hi");
console.log("log-%d", 7);
console.warn("warn-msg");
console.error("err-msg");
process.stdout.write("raw-out\\n");
process.stderr.write("raw-err\\n");
console.log("end");
`);
        expect(res.ok).toBe(true);
        expect(res.stdout).toBe('52\ntrue\nhi\nlog-7\nraw-out\nend\n');
        expect(res.stderr).toBe('warn-msg\nerr-msg\nraw-err\n');
        expect(res.value).toBeUndefined();

        // Standard Node/Bun Writable.write() returns boolean true
        const writeRet = await client.eval('process.stderr.write("write-ret\\n")');
        expect(writeRet.ok).toBe(true);
        expect(writeRet.stderr).toBe('write-ret\n');
        expect(writeRet.value).toBe('true');

        const trailingComment = await client.eval('1 + 2 // trailing comment');
        expect(trailingComment.ok).toBe(true);
        expect(trailingComment.value).toBe('3');

        const objLit = await client.eval('{ a: 1, b: 2 }');
        expect(objLit.ok).toBe(true);
        expect(objLit.value).toContain('a: 1');
        expect(objLit.value).toContain('b: 2');
      });
    });

    test('handles tricky syntax (regexes, templates, ASI, multi-line control flow, require/import)', async () => {
      await withWorker(command, [JS_RUNNER], async (client) => {
        const res = await client.eval(`
const rx = /a;b"[c/d]"/g
const div = 20 / 4 / 2
const tpl = \`outer \${ { inner: \`val=\${1 + 2}\` }.inner }\`
let sum = 0
for (let i = 1; i <= 4; i++)
  sum += i
if (sum === 10)
  sum += 5
else if (sum === 0)
  sum = -1
else
  sum = 0
const multi = 1
  + 2
  + 3
const p = require('node:path')
const fsMod = await import('node:path')
print(rx.test('a;b"c"'), div, tpl, sum, multi, p.basename('/a/b.txt'), fsMod.basename('/x/y.ts'))
`);
        expect(res.ok).toBe(true);
        expect(res.stdout).toBe('true 2.5 outer val=3 15 6 b.txt y.ts\n');
      });
    });

    test('supports top-level await, bidirectional tool.* calls, errors, and Promise.all', async () => {
      await withWorker(command, [JS_RUNNER], async (client) => {
        const references = { action: 'references', file: 'source.ts', line: 1, symbol: 'count' };
        const bridged = await client.eval(
          `print((await tool.lsp(${JSON.stringify(references)})).text.includes('usage.ts'))`,
          {
            onToolCall: (call) => {
              expect(call.name).toBe('lsp');
              expect(call.args).toEqual(references);
              return { text: 'usage.ts:2:24 count(41)', isError: false };
            },
          },
        );
        expect(bridged.ok).toBe(true);
        expect(bridged.stdout).toBe('true\n');

        // snapshot_read + read alias with destructured await result + isError: true
        const snapRes = await client.eval(
          `const snap = await tool.snapshot_read({ path: 'source.ts:1-2' }); print(snap.isError, snap.text);`,
          {
            onToolCall: (call) => {
              expect(call.name).toBe('snapshot_read');
              expect(call.args).toEqual({ path: 'source.ts:1-2' });
              return { text: '[source.ts#ABCD]\n1:export {}', isError: false };
            },
          },
        );
        expect(snapRes.ok).toBe(true);
        expect(snapRes.stdout).toBe('false [source.ts#ABCD]\n1:export {}\n');

        // Destructured await result persists + handles isError: true
        const errRes = await client.eval(
          `const { text, isError } = await tool.read({ path: 'missing.ts' });`,
          {
            onToolCall: (call) => {
              expect(call.name).toBe('read');
              return { text: 'File not found', isError: true };
            },
          },
        );
        expect(errRes.ok).toBe(true);
        const persisted = await client.eval('print(isError, text)');
        expect(persisted.ok).toBe(true);
        expect(persisted.stdout).toBe('true File not found\n');

        // Concurrent Promise.all with out-of-order responses
        const concurrent = await client.eval(
          `
const [r1, r2] = await Promise.all([
  tool.read({ path: 'slow.ts' }),
  tool.ast_grep({ lang: 'typescript', pat: 'count($ARG)' }),
]);
print(r1.text + '|' + r2.text);
`,
          {
            onToolCall: async (call) => {
              if (call.name === 'read') {
                await new Promise((r) => setTimeout(r, 40));
                return { text: 'slow-res', isError: false };
              }
              return { text: 'fast-res', isError: false };
            },
          },
        );
        expect(concurrent.ok).toBe(true);
        expect(concurrent.stdout).toBe('slow-res|fast-res\n');
      });
    });

    test('require.resolve follows the current workspace across cells', async () => {
      const base = await mkdtemp(join(tmpdir(), 'rebar-resolve-'));
      try {
        const sibling = join(base, 'sibling');
        await mkdir(sibling);
        await writeFile(join(base, 'local.cjs'), 'module.exports = 1;');
        await writeFile(join(sibling, 'local.cjs'), 'module.exports = 2;');
        await withWorker(command, [JS_RUNNER], async (client) => {
          const first = await client.eval(
            'const resolveHere = require.resolve; print(require(resolveHere("./local.cjs")))',
            { cwd: base },
          );
          expect(first.stdout.trim()).toBe('1');
          const next = await client.eval(
            'print(require(resolveHere("./local.cjs")), typeof require(require.resolve("node:path")).join)',
            { cwd: sibling },
          );
          expect(next.stdout.trim()).toBe('2 function');
          const absent = await client.eval('require.resolve("./absent.cjs")', { cwd: sibling });
          expect(absent.ok).toBe(false);
          expect(absent.error).toContain('absent.cjs');
        });
      } finally {
        await rm(base, { recursive: true, force: true });
      }
    });

    test('supports cwd switching, survives exceptions/SyntaxError/process.exit, and handles SIGINT', async () => {
      const dir = await mkdtemp(join(tmpdir(), 'agy-js-cwd-'));
      try {
        const expectedDir = await realpath(dir);
        await withWorker(command, [JS_RUNNER], async (client) => {
          await client.eval('let alive = "yes";');

          const cwdRes = await client.eval(
            'const fs = require("node:fs"); print(fs.realpathSync(process.cwd()));',
            { cwd: dir },
          );
          expect(cwdRes.ok).toBe(true);
          expect(cwdRes.stdout.trim()).toBe(expectedDir);

          const badCwd = await client.eval('print(1)', { cwd: join(dir, 'does-not-exist') });
          expect(badCwd.ok).toBe(false);
          expect(badCwd.error).toBeTruthy();

          const throwErr = await client.eval('throw new Error("boom");');
          expect(throwErr.ok).toBe(false);
          expect(throwErr.error).toContain('boom');

          const asyncErr = await client.eval('await Promise.reject(new Error("async-boom"));');
          expect(asyncErr.ok).toBe(false);
          expect(asyncErr.error).toContain('async-boom');

          const syntaxErr = await client.eval('function broken( {');
          expect(syntaxErr.ok).toBe(false);
          expect(syntaxErr.error).toContain('SyntaxError');

          const exitErr = await client.eval('process.exit(1);');
          expect(exitErr.ok).toBe(false);
          expect(exitErr.error).toContain('process.exit');

          // SIGINT interrupts an active async cell without killing the worker
          const hangPromise = client.eval('await new Promise(() => {});');
          await new Promise((r) => setTimeout(r, 120));
          client.proc.kill('SIGINT');
          const hangRes = await hangPromise;
          expect(hangRes.ok).toBe(false);
          expect(hangRes.error).toContain('SIGINT');

          const after = await client.eval('print(alive)');
          expect(after.ok).toBe(true);
          expect(after.stdout).toBe('yes\n');
        });
      } finally {
        await rm(dir, { recursive: true, force: true });
      }
    });

    test('runs standalone from a temp directory with no package.json', async () => {
      const standaloneDir = await mkdtemp(join(tmpdir(), 'agy-js-standalone-'));
      try {
        const copiedRunner = join(standaloneDir, 'runner.js');
        await copyFile(JS_RUNNER, copiedRunner);
        await withWorker(command, [copiedRunner], async (client) => {
          await client.eval('let x = 40;');
          const res = await client.eval('print(x + 2)');
          expect(res.ok).toBe(true);
          expect(res.stdout).toBe('42\n');
        });
      } finally {
        await rm(standaloneDir, { recursive: true, force: true });
      }
    });

    test('supports tool.result, tool.last_result, tool.results, disk-backed hydration, and error handling', async () => {
      const dir = await mkdtemp(join(tmpdir(), `agy-${runtimeName}-results-`));
      try {
        const matches = buildSyntheticAstMatches();
        expect(matches.length).toBe(4000);
        const res2JsonPath = join(dir, 'res_2.json');
        const res2TextPath = join(dir, 'res_2.txt');
        await writeFile(
          res2JsonPath,
          JSON.stringify({
            id: 'res_2',
            tool: 'ast_grep',
            summary: '4000 matches across 8 packages',
            total: 4000,
            shown: 50,
            truncated: true,
            path: res2JsonPath,
            text_path: res2TextPath,
            items: matches,
          }),
          'utf8',
        );

        await withWorker(command, [JS_RUNNER], async (client) => {
          // 1. Inline small result via tool.result("res_1"), tool.last_result(), tool.result(), and options forms
          const inlinePayload = {
            id: 'res_1',
            tool: 'lsp',
            summary: '2 references',
            total: 2,
            shown: 2,
            truncated: false,
            path: join(dir, 'res_1.json'),
            text_path: join(dir, 'res_1.txt'),
            items: [
              { path: 'a.ts', line: 10 },
              { path: 'b.ts', line: 20 },
            ],
            text: 'a.ts:10\nb.ts:20\n',
          };
          const rInline = await client.eval(
            `
const r1 = await tool.result('res_1');
print(
  r1.id, r1.tool, r1.summary, r1.total, r1.shown, r1.truncated,
  r1.items.length, r1 instanceof Object, r1.items instanceof Array,
  Object.keys(r1).includes('text'), r1.text === 'a.ts:10\\nb.ts:20\\n',
);
const rLast = await tool.last_result();
const rDef = await tool.result();
const rObj = await tool.result({ id: 'res_1', query: 'b.ts', offset: 0, limit: 1, skipNull: null, skipUndef: undefined });
const rPair = await tool.result('res_1', { query: 'a.ts', offset: 0, limit: 1 });
print(rLast.id, rDef.id, rObj.matched, rObj.offset, rObj.items.length, rObj.items[0].path, rPair.items[0].path);
`,
            {
              onToolCall: (call) => {
                expect(call.name).toBe('result');
                if (call.args.query === 'b.ts') {
                  return {
                    text: JSON.stringify({
                      id: 'res_1',
                      tool: 'lsp',
                      summary: '2 references',
                      total: 2,
                      matched: 1,
                      offset: 0,
                      returned: 1,
                      path: join(dir, 'res_1.json'),
                      text_path: join(dir, 'res_1.txt'),
                      items: [{ path: 'b.ts', line: 20 }],
                    }),
                    isError: false,
                  };
                }
                if (call.args.query === 'a.ts') {
                  return {
                    text: JSON.stringify({
                      id: 'res_1',
                      tool: 'lsp',
                      summary: '2 references',
                      total: 2,
                      matched: 1,
                      offset: 0,
                      returned: 1,
                      path: join(dir, 'res_1.json'),
                      text_path: join(dir, 'res_1.txt'),
                      items: [{ path: 'a.ts', line: 10 }],
                    }),
                    isError: false,
                  };
                }
                return { text: JSON.stringify(inlinePayload), isError: false };
              },
            },
          );
          expect(rInline.ok).toBe(true);
          expect(rInline.toolCalls.map((c) => c.args)).toEqual([
            { id: 'res_1' },
            { id: 'latest' },
            {},
            { id: 'res_1', query: 'b.ts', offset: 0, limit: 1 },
            { id: 'res_1', query: 'a.ts', offset: 0, limit: 1 },
          ]);
          expect(rInline.stdout).toBe(
            'res_1 lsp 2 references 2 2 false 2 true true true true\n' +
              'res_1 res_1 1 0 1 b.ts a.ts\n',
          );

          // 2. Large disk-backed result: envelope omits items & text; res_2.txt does NOT exist yet
          const rBig = await client.eval(
            `
const big = await tool.result('res_2');
const counts = new Map();
for (const m of big.items) {
  counts.set(m.package, (counts.get(m.package) || 0) + 1);
}
const totalGrouped = [...counts.values()].reduce((a, b) => a + b, 0);
print(
  big.items.length, big.total, big.shown, big.truncated,
  Object.keys(big).includes('text'),
  counts.get('pkg-a'), counts.get('pkg-d'), counts.get('pkg-h'), totalGrouped,
);
`,
            {
              onToolCall: (call) => {
                expect(call.name).toBe('result');
                expect(call.args).toEqual({ id: 'res_2' });
                return {
                  text: JSON.stringify({
                    id: 'res_2',
                    tool: 'ast_grep',
                    summary: '4000 matches across 8 packages',
                    total: 4000,
                    shown: 50,
                    truncated: true,
                    path: res2JsonPath,
                    text_path: res2TextPath,
                  }),
                  isError: false,
                };
              },
            },
          );
          expect(rBig.ok).toBe(true);
          expect(rBig.stdout).toBe('4000 4000 50 true true 1000 500 150 4000\n');

          // Write res_2.txt AFTER hydration to prove lazy loading, then delete it to prove caching
          const fullText = 'full-text-header\n4000 matches rendered\n';
          await writeFile(res2TextPath, fullText, 'utf8');
          const rLazyText = await client.eval(
            "print(big.text === 'full-text-header\\n4000 matches rendered\\n')",
          );
          expect(rLazyText.ok).toBe(true);
          expect(rLazyText.stdout).toBe('true\n');

          await unlink(res2TextPath);
          const rCachedText = await client.eval(
            "print(big.text === 'full-text-header\\n4000 matches rendered\\n')",
          );
          expect(rCachedText.ok).toBe(true);
          expect(rCachedText.stdout).toBe('true\n');

          // 3. tool.results() listing multiple stored results
          const rList = await client.eval(
            `
const entries = await tool.results();
print(
  Array.isArray(entries), entries instanceof Array, entries.length,
  entries[0].id, entries[0].total, entries[0].truncated,
  entries[1].id, entries[1].path.endsWith('res_1.json'),
);
`,
            {
              onToolCall: (call) => {
                expect(call.name).toBe('results');
                expect(call.args).toEqual({});
                return {
                  text: JSON.stringify([
                    {
                      id: 'res_2',
                      tool: 'ast_grep',
                      summary: '4000 matches across 8 packages',
                      total: 4000,
                      shown: 50,
                      truncated: true,
                      path: res2JsonPath,
                      text_path: res2TextPath,
                    },
                    {
                      id: 'res_1',
                      tool: 'lsp',
                      summary: '2 references',
                      total: 2,
                      shown: 2,
                      truncated: false,
                      json_path: join(dir, 'res_1.json'),
                      text_path: join(dir, 'res_1.txt'),
                    },
                  ]),
                  isError: false,
                };
              },
            },
          );
          expect(rList.ok).toBe(true);
          expect(rList.stdout).toBe('true true 2 res_2 4000 true res_1 true\n');

          // 4. Unknown result ID (isError: true) rejects cleanly without crashing worker
          const rMissingUncaught = await client.eval("await tool.result('res_999')", {
            onToolCall: (call) => {
              expect(call.name).toBe('result');
              expect(call.args).toEqual({ id: 'res_999' });
              return { text: 'Unknown result handle: res_999', isError: true };
            },
          });
          expect(rMissingUncaught.ok).toBe(false);
          expect(rMissingUncaught.error).toContain('Unknown result handle: res_999');

          const rMissingCaught = await client.eval(
            `
try {
  await tool.result('res_999');
} catch (err) {
  print(err instanceof Error, err.message);
}
`,
            {
              onToolCall: () => ({ text: 'Unknown result handle: res_999', isError: true }),
            },
          );
          expect(rMissingCaught.ok).toBe(true);
          expect(rMissingCaught.stdout).toBe('true Unknown result handle: res_999\n');

          const rResultsErr = await client.eval('await tool.results()', {
            onToolCall: () => ({ text: 'Result store unavailable', isError: true }),
          });
          expect(rResultsErr.ok).toBe(false);
          expect(rResultsErr.error).toContain('Result store unavailable');

          // Worker still alive with previous cell state intact
          const rAlive = await client.eval('print(big.items.length, big.id)');
          expect(rAlive.ok).toBe(true);
          expect(rAlive.stdout).toBe('4000 res_2\n');
        });
      } finally {
        await rm(dir, { recursive: true, force: true });
      }
    });

    test('forwards regex option on tool.result and tool.last_result', async () => {
      await withWorker(command, [JS_RUNNER], async (client) => {
        const seenCalls: Array<Record<string, unknown>> = [];
        const res = await client.eval(
          `
const r1 = await tool.result('res_1', { query: 'foo.*bar', regex: true, offset: 2, limit: 5 });
const r2 = await tool.result({ id: 'res_1', query: 'alpha|beta', regex: true });
const r3 = await tool.last_result({ query: '^error\\\\d+', regex: true });
const r4 = await tool.last_result({ query: 'plain', regex: false });
print(r1.id, r2.id, r3.id, r4.id);
`,
          {
            onToolCall: (call) => {
              expect(call.name).toBe('result');
              seenCalls.push(call.args);
              return {
                text: JSON.stringify({
                  id: call.args.id ?? 'res_1',
                  tool: 'eval',
                  summary: 'matched',
                  total: 1,
                  shown: 1,
                  truncated: false,
                  items: [{ line: 1, text: 'foo_bar' }],
                }),
                isError: false,
              };
            },
          },
        );
        expect(res.ok).toBe(true);
        expect(seenCalls).toEqual([
          { id: 'res_1', query: 'foo.*bar', regex: true, offset: 2, limit: 5 },
          { id: 'res_1', query: 'alpha|beta', regex: true },
          { id: 'latest', query: '^error\\d+', regex: true },
          { id: 'latest', query: 'plain', regex: false },
        ]);
        expect(res.stdout).toBe('res_1 res_1 latest latest\n');
      });
    });

    test('supports top-level static ESM imports (builtins, relative, cwd node_modules ESM-only, multiline, TS type-only) and actionable error hints', async () => {
      const dir = await mkdtemp(join(tmpdir(), 'rebar-js-esm-'));
      try {
        await writeFile(
          join(dir, 'helper.mjs'),
          'export default "def-val";\nexport const alpha = 10;\nexport const beta = (x) => x * 2;\n',
        );
        await writeFile(
          join(dir, 'side.mjs'),
          'globalThis.__sideEffectRan = (globalThis.__sideEffectRan || 0) + 1;\n',
        );
        const esmPkgDir = join(dir, 'node_modules', 'esm-only-pkg');
        await mkdir(esmPkgDir, { recursive: true });
        await writeFile(
          join(esmPkgDir, 'package.json'),
          JSON.stringify({
            name: 'esm-only-pkg',
            type: 'module',
            exports: {
              '.': { import: './index.mjs' },
              './sub': { import: './sub.mjs' },
            },
          }),
        );
        await writeFile(join(esmPkgDir, 'index.mjs'), 'export const magic = 42;\n');
        await writeFile(join(esmPkgDir, 'sub.mjs'), 'export const subVal = "sub-ok";\n');

        await withWorker(command, [JS_RUNNER], async (client) => {
          // 1. Built-ins, relative default+named+multiline, TS type-only, side-effect, and cwd ESM-only package
          const r1 = await client.eval(
            `
import pathDef, { join as pathJoin } from "node:path";
import * as osNs from "node:os";
import type { Ignored } from "esm-only-pkg";
import helperDef, {
  type AlsoIgnored,
  alpha,
  beta as dbl,
} from "./helper.mjs";
import { magic } from "esm-only-pkg";
import { subVal } from "esm-only-pkg/sub";
import "./side.mjs";
print(pathJoin("a", "b"), typeof pathDef.join, typeof osNs.platform, helperDef, alpha, dbl(7), magic, subVal);
`,
            { cwd: dir },
          );
          expect(r1.ok).toBe(true);
          expect(r1.stdout).toBe('a/b function function def-val 10 14 42 sub-ok\n');

          // 2. Imported bindings persist into subsequent cells & dynamic import() still works
          const r2 = await client.eval(
            `
const dyn = await import("node:path");
print(helperDef, dbl(magic), dyn.basename("/x/y.ts"));
`,
            { cwd: dir },
          );
          expect(r2.ok).toBe(true);
          expect(r2.stdout).toBe('def-val 84 y.ts\n');

          // 3. Guessed internal node_modules path gives an actionable package-name hint
          const badNm = await client.eval(
            `import { magic as m } from "${join(dir, 'node_modules', 'esm-only-pkg', 'dist', 'missing.js').replace(/\\/g, '/')}";`,
            { cwd: dir },
          );
          expect(badNm.ok).toBe(false);
          expect(badNm.error).toContain('import ... from "esm-only-pkg"');

          // 4. Nested static import gives top-level vs await import() hint
          const nested = await client.eval(
            `function f() { import x from "node:path"; return x; }`,
            { cwd: dir },
          );
          expect(nested.ok).toBe(false);
          expect(nested.error).toContain('await import(...)');
        });
      } finally {
        await rm(dir, { recursive: true, force: true });
      }
    });
  });
}

runJsSuite('bun', process.execPath);

if (hasCommand('node')) {
  runJsSuite('node', 'node');
} else {
  describe('JS runner (runners/runner.js on node)', () => {
    test.skip('node is not installed on this host', () => {});
  });
}
