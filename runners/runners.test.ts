import { describe, expect, test } from 'bun:test';
import { spawn, spawnSync, type ChildProcessWithoutNullStreams } from 'node:child_process';
import { copyFile, mkdtemp, realpath, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

type OutboundFrame =
  | { type: 'ready' }
  | { type: 'stdout'; id: string; data: string }
  | { type: 'stderr'; id: string; data: string }
  | { type: 'tool_call'; id: string; evalId: string; name: 'snapshot_read' | 'read' | 'lsp' | 'ast_grep'; args: Record<string, unknown> }
  | { type: 'done'; id: string; ok: boolean; value?: string; error?: string };

type ToolHandler = (
  call: { id: string; evalId: string; name: 'snapshot_read' | 'read' | 'lsp' | 'ast_grep'; args: Record<string, unknown> },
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
