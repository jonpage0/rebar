'use strict';

// Standalone persistent JS/Bun eval worker (NDJSON protocol).
// Uses dynamic import() of Node built-ins so the script runs identically in both
// CommonJS and ES Module contexts on Bun 1.4+ and Node 20+.

(async () => {
  const [vm, util, mod, path, fs, url] = await Promise.all([
    import('node:vm'),
    import('node:util'),
    import('node:module'),
    import('node:path'),
    import('node:fs'),
    import('node:url'),
  ]);
  const readFileSyncFn = fs.readFileSync || (fs.default && fs.default.readFileSync);
  const existsSyncFn = fs.existsSync || (fs.default && fs.default.existsSync);
  const pathToFileURLFn = url.pathToFileURL || (url.default && url.default.pathToFileURL);
  const isBuiltinFn = mod.isBuiltin || (mod.default && mod.default.isBuiltin);

  const rawStdoutWrite = process.stdout.write.bind(process.stdout);
  const rawStderrWrite = process.stderr.write.bind(process.stderr);

  let activeEvalId = null;
  let shuttingDown = false;
  let stdinClosed = false;
  let cellCounter = 0;
  let callCounter = 0;
  let activeInterrupt = null;
  const evalQueue = [];
  let runningEval = false;
  const pendingTools = new Map();

  function sendFrame(obj) {
    try {
      rawStdoutWrite(JSON.stringify(obj) + '\n');
    } catch {
      // Ignore EPIPE during shutdown.
    }
  }

  function emitStream(kind, data) {
    if (activeEvalId !== null && data.length > 0) {
      sendFrame({ type: kind, id: activeEvalId, data });
    }
  }

  function interceptWrite(kind) {
    return function write(chunk, encoding, callback) {
      let cb = callback;
      let enc = encoding;
      if (typeof enc === 'function') {
        cb = enc;
        enc = undefined;
      }
      const text =
        typeof chunk === 'string'
          ? chunk
          : Buffer.isBuffer(chunk) || chunk instanceof Uint8Array
            ? Buffer.from(chunk).toString(typeof enc === 'string' ? enc : 'utf8')
            : String(chunk);
      emitStream(kind, text);
      if (typeof cb === 'function') queueMicrotask(cb);
      return true;
    };
  }

  // Protect protocol stdout from any accidental writes by cell code.
  process.stdout.write = interceptWrite('stdout');
  process.stderr.write = interceptWrite('stderr');

  function isErrorLike(val) {
    if (val instanceof Error) return true;
    if (util.types && typeof util.types.isNativeError === 'function' && util.types.isNativeError(val)) {
      return true;
    }
    return (
      val !== null &&
      typeof val === 'object' &&
      typeof val.stack === 'string' &&
      typeof val.message === 'string'
    );
  }

  function formatPrintArg(val) {
    if (typeof val === 'string') return val;
    if (val === null) return 'null';
    if (val === undefined) return 'undefined';
    if (
      typeof val === 'number' ||
      typeof val === 'boolean' ||
      typeof val === 'bigint' ||
      typeof val === 'symbol'
    ) {
      return String(val);
    }
    if (isErrorLike(val)) {
      return val.stack || `${val.name}: ${val.message}`;
    }
    return util.inspect(val, { colors: false, depth: 4, breakLength: 100 });
  }

  function formatDoneValue(val) {
    if (val === undefined) return undefined;
    if (typeof val === 'string') return val;
    if (
      val === null ||
      typeof val === 'number' ||
      typeof val === 'boolean' ||
      typeof val === 'bigint' ||
      typeof val === 'symbol'
    ) {
      return String(val);
    }
    if (isErrorLike(val)) {
      return val.stack || `${val.name}: ${val.message}`;
    }
    return util.inspect(val, { colors: false, depth: 4, breakLength: 100 });
  }

  function formatError(err) {
    if (isErrorLike(err)) {
      return err.stack || `${err.name}: ${err.message}`;
    }
    if (typeof err === 'string') return err;
    return util.inspect(err, { colors: false, depth: 4 });
  }

  function makeConsole() {
    const timers = new Map();
    const counters = new Map();
    const fmt =
      typeof util.formatWithOptions === 'function'
        ? (...args) => util.formatWithOptions({ colors: false }, ...args)
        : (...args) => util.format(...args);
    return {
      log: (...args) => emitStream('stdout', fmt(...args) + '\n'),
      info: (...args) => emitStream('stdout', fmt(...args) + '\n'),
      debug: (...args) => emitStream('stdout', fmt(...args) + '\n'),
      dir: (obj, opts) =>
        emitStream('stdout', util.inspect(obj, { colors: false, ...(opts || {}) }) + '\n'),
      table: (data) =>
        emitStream('stdout', util.inspect(data, { colors: false, depth: 4 }) + '\n'),
      warn: (...args) => emitStream('stderr', fmt(...args) + '\n'),
      error: (...args) => emitStream('stderr', fmt(...args) + '\n'),
      assert: (cond, ...args) => {
        if (!cond) {
          const suffix = args.length ? ': ' + fmt(...args) : '';
          emitStream('stderr', `Assertion failed${suffix}\n`);
        }
      },
      trace: (...args) => {
        const msg = args.length ? fmt(...args) : '';
        const err = new Error(msg);
        err.name = 'Trace';
        emitStream('stderr', (err.stack || 'Trace') + '\n');
      },
      time: (label = 'default') => {
        timers.set(String(label), performance.now());
      },
      timeLog: (label = 'default', ...args) => {
        const key = String(label);
        const start = timers.get(key);
        if (start === undefined) {
          emitStream('stderr', `Timer '${key}' does not exist\n`);
          return;
        }
        const elapsed = (performance.now() - start).toFixed(3);
        const extra = args.length ? ' ' + fmt(...args) : '';
        emitStream('stdout', `${key}: ${elapsed}ms${extra}\n`);
      },
      timeEnd: (label = 'default') => {
        const key = String(label);
        const start = timers.get(key);
        if (start === undefined) {
          emitStream('stderr', `Timer '${key}' does not exist\n`);
          return;
        }
        timers.delete(key);
        const elapsed = (performance.now() - start).toFixed(3);
        emitStream('stdout', `${key}: ${elapsed}ms\n`);
      },
      count: (label = 'default') => {
        const key = String(label);
        const next = (counters.get(key) || 0) + 1;
        counters.set(key, next);
        emitStream('stdout', `${key}: ${next}\n`);
      },
      countReset: (label = 'default') => {
        counters.delete(String(label));
      },
      clear: () => {},
    };
  }

  function cellPrint(...args) {
    emitStream('stdout', args.map(formatPrintArg).join(' ') + '\n');
    return undefined;
  }

  // Build persistent VM context with standard runtime globals.
  const cellProcess = new Proxy(process, {
    get(target, prop, receiver) {
      if (prop === 'exit') {
        return (code = 0) => {
          throw new Error(`process.exit(${code}) is not permitted inside an eval cell`);
        };
      }
      if (prop === 'abort') {
        return () => {
          throw new Error('process.abort() is not permitted inside an eval cell');
        };
      }
      const value = Reflect.get(target, prop, target);
      if (prop === 'hrtime') return value;
      return typeof value === 'function' ? value.bind(target) : value;
    },
  });

  const createRequireFn = mod.createRequire || (mod.default && mod.default.createRequire);

  // A kernel can change directories between cells. Resolve against the current
  // cell's working directory, even when the model saves a reference to require.
  const localRequire = () => createRequireFn(path.join(process.cwd(), '__eval__.cjs'));
  function cellRequire(specifier) {
    return localRequire()(specifier);
  }
  cellRequire.resolve = (specifier, options) => localRequire().resolve(specifier, options);
  cellRequire.resolve.paths = (specifier) => localRequire().resolve.paths(specifier);

  function resolveExportTarget(entry, conditions) {
    if (typeof entry === 'string') return entry;
    if (Array.isArray(entry)) {
      for (const item of entry) {
        const hit = resolveExportTarget(item, conditions);
        if (hit) return hit;
      }
      return null;
    }
    if (entry && typeof entry === 'object') {
      for (const cond of conditions) {
        if (Object.prototype.hasOwnProperty.call(entry, cond)) {
          const hit = resolveExportTarget(entry[cond], conditions);
          if (hit) return hit;
        }
      }
    }
    return null;
  }

  function resolveEsmPackageFromCwd(specifier, cwd) {
    const parts = specifier.split('/');
    let pkgName;
    let subpath;
    if (specifier.startsWith('@')) {
      if (parts.length < 2) return null;
      pkgName = `${parts[0]}/${parts[1]}`;
      subpath = parts.length > 2 ? `./${parts.slice(2).join('/')}` : '.';
    } else {
      pkgName = parts[0];
      subpath = parts.length > 1 ? `./${parts.slice(1).join('/')}` : '.';
    }

    let dir = path.resolve(cwd);
    for (;;) {
      const pkgDir = path.join(dir, 'node_modules', pkgName);
      const pkgJsonPath = path.join(pkgDir, 'package.json');
      if (existsSyncFn(pkgJsonPath)) {
        let pkg;
        try {
          pkg = JSON.parse(readFileSyncFn(pkgJsonPath, 'utf8'));
        } catch {
          return null;
        }
        const conditions = ['import', 'node', 'default'];
        let rel = null;
        if (pkg.exports !== undefined && pkg.exports !== null) {
          if (typeof pkg.exports === 'string' || Array.isArray(pkg.exports)) {
            if (subpath === '.') rel = resolveExportTarget(pkg.exports, conditions);
          } else if (typeof pkg.exports === 'object') {
            const keys = Object.keys(pkg.exports);
            const hasSubpaths = keys.some((k) => k.startsWith('.'));
            if (!hasSubpaths) {
              if (subpath === '.') rel = resolveExportTarget(pkg.exports, conditions);
            } else if (Object.prototype.hasOwnProperty.call(pkg.exports, subpath)) {
              rel = resolveExportTarget(pkg.exports[subpath], conditions);
            } else {
              // Wildcard subpath export (e.g. "./*": "./dist/esm/*.js")
              for (const k of keys) {
                const starIdx = k.indexOf('*');
                if (starIdx === -1) continue;
                const pre = k.slice(0, starIdx);
                const suf = k.slice(starIdx + 1);
                if (subpath.startsWith(pre) && subpath.endsWith(suf) && subpath.length >= pre.length + suf.length) {
                  const matched = subpath.slice(pre.length, subpath.length - suf.length);
                  const target = resolveExportTarget(pkg.exports[k], conditions);
                  if (target) {
                    rel = target.replace(/\*/g, matched);
                    break;
                  }
                }
              }
            }
          }
        } else if (subpath === '.') {
          rel = pkg.module || pkg.main || 'index.js';
        } else {
          rel = subpath;
        }
        if (typeof rel === 'string') {
          const candidate = path.resolve(pkgDir, rel);
          if (existsSyncFn(candidate)) return candidate;
        }
        return null;
      }
      const parent = path.dirname(dir);
      if (parent === dir) break;
      dir = parent;
    }
    return null;
  }

  function enhanceImportError(specifier, err) {
    const raw = formatError(err);
    const nmMatch = specifier.match(/(?:^|[\\/])node_modules[\\/]((?:@[^\\/]+[\\/])?[^\\/]+)/);
    if (nmMatch && !raw.includes('import the package name directly')) {
      const pkg = nmMatch[1].replace(/\\/g, '/');
      const hint = `Hint: import the package name directly (e.g. \`import ... from "${pkg}"\`) instead of an internal node_modules path.`;
      const wrapped = new Error(`${raw}\n${hint}`);
      wrapped.stack = `${raw}\n${hint}`;
      return wrapped;
    }
    return err;
  }

  async function cellImport(specifier, attributes) {
    if (typeof specifier !== 'string' || specifier.length === 0) {
      throw makeVmTypeError('import specifier must be a non-empty string');
    }
    const importOpts = attributes ? { with: attributes } : undefined;
    try {
      if (specifier.startsWith('node:') || (typeof isBuiltinFn === 'function' && isBuiltinFn(specifier))) {
        return await import(specifier);
      }
      if (specifier.startsWith('file://') || specifier.startsWith('data:')) {
        return importOpts ? await import(specifier, importOpts) : await import(specifier);
      }
      if (
        specifier.startsWith('./') ||
        specifier.startsWith('../') ||
        specifier === '.' ||
        specifier === '..'
      ) {
        const resolved = path.resolve(process.cwd(), specifier);
        const href = pathToFileURLFn(resolved).href;
        return importOpts ? await import(href, importOpts) : await import(href);
      }
      if (path.isAbsolute(specifier)) {
        const href = pathToFileURLFn(specifier).href;
        return importOpts ? await import(href, importOpts) : await import(href);
      }

      // Bare package specifier: resolve relative to the active workspace cwd on both Bun and Node.
      if (typeof globalThis.Bun !== 'undefined' && typeof globalThis.Bun.resolveSync === 'function') {
        try {
          const resolved = globalThis.Bun.resolveSync(specifier, process.cwd());
          const href = resolved.startsWith('file://') ? resolved : pathToFileURLFn(resolved).href;
          return importOpts ? await import(href, importOpts) : await import(href);
        } catch {
          // Fall through to CJS / package.json ESM resolution.
        }
      }

      const esmResolved = resolveEsmPackageFromCwd(specifier, process.cwd());
      if (esmResolved) {
        const href = pathToFileURLFn(esmResolved).href;
        return importOpts ? await import(href, importOpts) : await import(href);
      }

      try {
        const req = createRequireFn(path.join(process.cwd(), '__eval__.cjs'));
        const resolved = req.resolve(specifier);
        const href = pathToFileURLFn(resolved).href;
        return importOpts ? await import(href, importOpts) : await import(href);
      } catch {
        return importOpts ? await import(specifier, importOpts) : await import(specifier);
      }
    } catch (err) {
      throw enhanceImportError(specifier, err);
    }
  }

  let makeVmToolResult = (text, isError) => ({ text, isError });
  let vmJsonParse = (s) => JSON.parse(s);
  let makeVmError = (msg) => new Error(msg);
  let makeVmTypeError = (msg) => new TypeError(msg);
  let makeVmEmptyArray = () => [];
  let defineVmLazyText = (obj, loadText) => {
    Object.defineProperty(obj, 'text', {
      enumerable: true,
      configurable: true,
      get() {
        const val = loadText();
        if (this === obj) {
          Object.defineProperty(obj, 'text', {
            value: val,
            writable: true,
            enumerable: true,
            configurable: true,
          });
        }
        return val;
      },
      set(val) {
        Object.defineProperty(this, 'text', {
          value: val,
          writable: true,
          enumerable: true,
          configurable: true,
        });
      },
    });
    return obj;
  };

  function callTool(name, args) {
    if (activeEvalId === null) {
      return Promise.reject(new Error('tool calls are only valid during an active eval cell'));
    }
    if (stdinClosed || shuttingDown) {
      return Promise.reject(new Error('Cannot invoke tool after stdin closed'));
    }
    let normalized;
    if (args === undefined || args === null) {
      normalized = {};
    } else if (typeof args === 'object' && !Array.isArray(args)) {
      normalized = args;
    } else {
      return Promise.reject(new TypeError('Tool arguments must be a plain object'));
    }
    // Validate JSON serializability before sending.
    try {
      JSON.stringify(normalized);
    } catch (err) {
      return Promise.reject(err);
    }
    const callId = `tc-${++callCounter}`;
    const evalId = activeEvalId;
    return new Promise((resolve, reject) => {
      pendingTools.set(callId, { evalId, resolve, reject });
      sendFrame({
        type: 'tool_call',
        id: callId,
        evalId,
        name,
        args: normalized,
      });
    });
  }

  function buildResultArgs(idOrOpts, maybeOpts) {
    const args = {};
    const mergeOpts = (obj) => {
      if (obj === undefined || obj === null) return;
      if (typeof obj !== 'object' || Array.isArray(obj)) {
        throw makeVmTypeError('tool.result options must be a plain object');
      }
      for (const [key, val] of Object.entries(obj)) {
        if (val !== undefined && val !== null) {
          args[key] = val;
        }
      }
    };

    if (idOrOpts === undefined || idOrOpts === null) {
      mergeOpts(maybeOpts);
    } else if (typeof idOrOpts === 'string') {
      args.id = idOrOpts;
      mergeOpts(maybeOpts);
      args.id = idOrOpts;
    } else if (typeof idOrOpts === 'object' && !Array.isArray(idOrOpts)) {
      mergeOpts(idOrOpts);
      mergeOpts(maybeOpts);
    } else {
      throw makeVmTypeError('tool.result expects a result id string, an options object, or no arguments');
    }
    return args;
  }

  function hydrateStoredResult(payloadText) {
    let data;
    try {
      data = vmJsonParse(payloadText);
    } catch (err) {
      throw makeVmError(`Invalid JSON returned by result tool: ${err && err.message ? err.message : String(err)}`);
    }
    if (data === null || typeof data !== 'object' || Array.isArray(data)) {
      throw makeVmError('Result tool returned non-object JSON payload');
    }

    if (data.path === undefined && typeof data.json_path === 'string') {
      data.path = data.json_path;
    }

    if (data.items === undefined || data.items === null) {
      if (typeof data.path === 'string' && data.path.length > 0) {
        let rawDisk;
        try {
          rawDisk = readFileSyncFn(data.path, 'utf8');
        } catch (err) {
          throw makeVmError(
            `Failed to read result items from ${data.path}: ${err && err.message ? err.message : String(err)}`,
          );
        }
        let diskData;
        try {
          diskData = vmJsonParse(rawDisk);
        } catch (err) {
          throw makeVmError(
            `Failed to parse result JSON from ${data.path}: ${err && err.message ? err.message : String(err)}`,
          );
        }
        if (Array.isArray(diskData)) {
          data.items = diskData;
        } else if (diskData !== null && typeof diskData === 'object') {
          data.items =
            diskData.items !== undefined && diskData.items !== null ? diskData.items : makeVmEmptyArray();
          if (data.text_path === undefined && typeof diskData.text_path === 'string') {
            data.text_path = diskData.text_path;
          }
          if (data.text === undefined && typeof diskData.text === 'string') {
            data.text = diskData.text;
          }
        } else {
          data.items = makeVmEmptyArray();
        }
      } else {
        data.items = makeVmEmptyArray();
      }
    }

    if (data.total === undefined || data.total === null) {
      data.total = Array.isArray(data.items) ? data.items.length : 0;
    }
    if (data.shown === undefined || data.shown === null) {
      data.shown =
        typeof data.returned === 'number'
          ? data.returned
          : Array.isArray(data.items)
            ? data.items.length
            : 0;
    }
    if (data.truncated === undefined || data.truncated === null) {
      data.truncated =
        typeof data.total === 'number' && typeof data.shown === 'number' ? data.shown < data.total : false;
    }

    if (typeof data.text !== 'string') {
      delete data.text;
      const textPath = typeof data.text_path === 'string' ? data.text_path : '';
      let textLoaded = false;
      let textCache = '';
      const loadText = () => {
        if (!textLoaded) {
          if (textPath.length > 0) {
            try {
              textCache = readFileSyncFn(textPath, 'utf8');
            } catch (err) {
              throw makeVmError(
                `Failed to read result text from ${textPath}: ${err && err.message ? err.message : String(err)}`,
              );
            }
          } else {
            textCache = '';
          }
          textLoaded = true;
        }
        return textCache;
      };
      defineVmLazyText(data, loadText);
    }

    return data;
  }

  async function callResult(idOrOpts, maybeOpts) {
    const args = buildResultArgs(idOrOpts, maybeOpts);
    const res = await callTool('result', args);
    if (res.isError) {
      throw makeVmError(res.text || 'Failed to load stored result');
    }
    return hydrateStoredResult(res.text);
  }

  async function callResults() {
    const res = await callTool('results', {});
    if (res.isError) {
      throw makeVmError(res.text || 'Failed to list stored results');
    }
    let parsed;
    try {
      parsed = vmJsonParse(res.text);
    } catch (err) {
      throw makeVmError(
        `Invalid JSON returned by results tool: ${err && err.message ? err.message : String(err)}`,
      );
    }
    let entries;
    if (Array.isArray(parsed)) {
      entries = parsed;
    } else if (parsed !== null && typeof parsed === 'object' && Array.isArray(parsed.results)) {
      entries = parsed.results;
    } else {
      throw makeVmError('Results tool returned non-array JSON payload');
    }
    for (const entry of entries) {
      if (entry === null || typeof entry !== 'object' || Array.isArray(entry)) {
        throw makeVmError('Results tool list contained non-object entry');
      }
      if (entry.path === undefined && typeof entry.json_path === 'string') {
        entry.path = entry.json_path;
      }
    }
    return entries;
  }

  const toolBridge = Object.freeze({
    snapshot_read: (args) => callTool('snapshot_read', args),
    read: (args) => callTool('read', args),
    lsp: (args) => callTool('lsp', args),
    ast_grep: (args) => callTool('ast_grep', args),
    result: (idOrOpts, maybeOpts) => callResult(idOrOpts, maybeOpts),
    last_result: (opts) => callResult('latest', opts),
    results: () => callResults(),
  });

  const sandbox = {
    tool: toolBridge,
    print: cellPrint,
    console: makeConsole(),
    process: cellProcess,
    require: cellRequire,
    Buffer,
    TextEncoder,
    TextDecoder,
    URL,
    URLSearchParams,
    AbortController,
    AbortSignal,
    Event,
    EventTarget,
    Headers: globalThis.Headers,
    Request: globalThis.Request,
    Response: globalThis.Response,
    fetch: globalThis.fetch,
    crypto: globalThis.crypto,
    structuredClone: globalThis.structuredClone,
    atob: globalThis.atob,
    btoa: globalThis.btoa,
    performance: globalThis.performance,
    queueMicrotask,
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
    setImmediate,
    clearImmediate,
  };
  if (typeof globalThis.Bun !== 'undefined') {
    sandbox.Bun = globalThis.Bun;
  }

  const vmContext = vm.createContext(sandbox);
  Object.defineProperty(vmContext, '__rebarImport', {
    value: cellImport,
    writable: false,
    enumerable: false,
    configurable: true,
  });
  vm.runInContext('globalThis.global = globalThis; globalThis.self = globalThis;', vmContext);
  makeVmToolResult = vm.runInContext(
    '(function(text, isError) { return { text: text, isError: isError }; })',
    vmContext,
  );
  vmJsonParse = vm.runInContext('(function(s) { return JSON.parse(s); })', vmContext);
  makeVmError = vm.runInContext('(function(msg) { return new Error(msg); })', vmContext);
  makeVmTypeError = vm.runInContext('(function(msg) { return new TypeError(msg); })', vmContext);
  makeVmEmptyArray = vm.runInContext('(function() { return []; })', vmContext);
  defineVmLazyText = vm.runInContext(
    `(function(obj, loadText) {
      Object.defineProperty(obj, 'text', {
        enumerable: true,
        configurable: true,
        get: function() {
          var val = loadText();
          if (this === obj) {
            Object.defineProperty(obj, 'text', {
              value: val,
              writable: true,
              enumerable: true,
              configurable: true,
            });
          }
          return val;
        },
        set: function(val) {
          Object.defineProperty(this, 'text', {
            value: val,
            writable: true,
            enumerable: true,
            configurable: true,
          });
        },
      });
      return obj;
    })`,
    vmContext,
  );

  // ============================================================================
  // Lightweight JS Lexer, Top-Level Statement Splitter, and Declaration Rewriter
  // ============================================================================

  const REGEX_BEFORE_KEYWORDS = new Set([
    'return', 'throw', 'case', 'delete', 'void', 'typeof', 'yield', 'await',
    'in', 'instanceof', 'new', 'of', 'do', 'else',
  ]);

  const REGEX_BEFORE_PUNCTS = new Set([
    '(', '[', '{', ',', ';', ':', '?', '=', '+=', '-=', '*=', '/=', '%=', '**=',
    '<<=', '>>=', '>>>=', '&=', '^=', '|=', '&&=', '||=', '??=', '=>', '&&', '||',
    '??', '&', '|', '^', '==', '!=', '===', '!==', '<', '<=', '>', '>=', '<<',
    '>>', '>>>', '+', '-', '*', '/', '%', '**', '!', '~', '...',
  ]);

  const MULTI_CHAR_PUNCTS = [
    '>>>=', '===', '!==', '>>>', '<<=', '>>=', '**=', '&&=', '||=', '??=', '...',
    '=>', '++', '--', '<<', '>>', '<=', '>=', '==', '!=', '&&', '||', '??', '?.',
    '**', '+=', '-=', '*=', '/=', '%=', '&=', '^=', '|=',
  ];

  function isIdentStart(ch) {
    if (!ch) return false;
    const code = ch.charCodeAt(0);
    return (
      (code >= 65 && code <= 90) ||
      (code >= 97 && code <= 122) ||
      code === 95 || // _
      code === 36 || // $
      code > 127
    );
  }

  function isIdentPart(ch) {
    if (!ch) return false;
    const code = ch.charCodeAt(0);
    return isIdentStart(ch) || (code >= 48 && code <= 57);
  }

  function isDigit(ch) {
    if (!ch) return false;
    const code = ch.charCodeAt(0);
    return code >= 48 && code <= 57;
  }

  function canStartRegex(prevTok) {
    if (!prevTok) return true;
    if (prevTok.type === 'punct') return REGEX_BEFORE_PUNCTS.has(prevTok.value);
    if (prevTok.type === 'ident') return REGEX_BEFORE_KEYWORDS.has(prevTok.value);
    if (prevTok.type === 'template_open' || prevTok.type === 'template_middle') return true;
    return false;
  }

  function tokenize(src) {
    const tokens = [];
    const len = src.length;
    let i = 0;
    let newlineBefore = false;
    // Track nested template literal brace depths.
    const templateBraceStack = [];
    let braceDepth = 0;

    // Optional shebang on line 1.
    if (src.startsWith('#!')) {
      while (i < len && src[i] !== '\n') i++;
    }

    function readTemplateChunk(startPos, isContinuation) {
      let j = startPos;
      while (j < len) {
        const c = src[j];
        if (c === '\\') {
          j += 2;
          continue;
        }
        if (c === '`') {
          j++;
          const type = isContinuation ? 'template_close' : 'template';
          tokens.push({ type, value: src.slice(startPos - 1, j), start: startPos - 1, end: j, newlineBefore });
          newlineBefore = false;
          i = j;
          return;
        }
        if (c === '$' && src[j + 1] === '{') {
          j += 2;
          const type = isContinuation ? 'template_middle' : 'template_open';
          tokens.push({ type, value: src.slice(startPos - 1, j), start: startPos - 1, end: j, newlineBefore });
          newlineBefore = false;
          templateBraceStack.push(braceDepth);
          braceDepth++;
          i = j;
          return;
        }
        j++;
      }
      // Unterminated template literal: emit remaining text so vm.Script reports SyntaxError.
      const type = isContinuation ? 'template_close' : 'template';
      tokens.push({ type, value: src.slice(startPos - 1, len), start: startPos - 1, end: len, newlineBefore });
      newlineBefore = false;
      i = len;
    }

    while (i < len) {
      const ch = src[i];

      // Whitespace
      if (ch === ' ' || ch === '\t' || ch === '\r' || ch === '\f' || ch === '\v') {
        i++;
        continue;
      }
      if (ch === '\n' || ch === '\u2028' || ch === '\u2029') {
        newlineBefore = true;
        i++;
        continue;
      }

      // Line comment
      if (ch === '/' && src[i + 1] === '/') {
        i += 2;
        while (i < len && src[i] !== '\n' && src[i] !== '\u2028' && src[i] !== '\u2029') i++;
        continue;
      }

      // Block comment
      if (ch === '/' && src[i + 1] === '*') {
        i += 2;
        while (i < len && !(src[i] === '*' && src[i + 1] === '/')) {
          if (src[i] === '\n' || src[i] === '\u2028' || src[i] === '\u2029') newlineBefore = true;
          i++;
        }
        if (i < len) i += 2;
        continue;
      }

      // Closing brace that resumes a template literal
      if (
        ch === '}' &&
        templateBraceStack.length > 0 &&
        braceDepth - 1 === templateBraceStack[templateBraceStack.length - 1]
      ) {
        templateBraceStack.pop();
        braceDepth--;
        readTemplateChunk(i + 1, true);
        continue;
      }

      // Template literal start
      if (ch === '`') {
        readTemplateChunk(i + 1, false);
        continue;
      }

      // String literal
      if (ch === '"' || ch === "'") {
        const quote = ch;
        const start = i++;
        while (i < len) {
          if (src[i] === '\\') {
            i += 2;
            continue;
          }
          if (src[i] === quote) {
            i++;
            break;
          }
          if (src[i] === '\n') break;
          i++;
        }
        tokens.push({ type: 'string', value: src.slice(start, i), start, end: i, newlineBefore });
        newlineBefore = false;
        continue;
      }

      // Regex literal vs division operator
      if (ch === '/' && canStartRegex(tokens[tokens.length - 1])) {
        const start = i++;
        let inCharClass = false;
        while (i < len) {
          const c = src[i];
          if (c === '\\') {
            i += 2;
            continue;
          }
          if (c === '[') {
            inCharClass = true;
            i++;
            continue;
          }
          if (c === ']' && inCharClass) {
            inCharClass = false;
            i++;
            continue;
          }
          if (c === '/' && !inCharClass) {
            i++;
            while (i < len && isIdentPart(src[i])) i++;
            break;
          }
          if (c === '\n') break;
          i++;
        }
        tokens.push({ type: 'regex', value: src.slice(start, i), start, end: i, newlineBefore });
        newlineBefore = false;
        continue;
      }

      // Number literal
      if (isDigit(ch) || (ch === '.' && isDigit(src[i + 1]))) {
        const start = i;
        if (ch === '0' && (src[i + 1] === 'x' || src[i + 1] === 'X' || src[i + 1] === 'b' || src[i + 1] === 'B' || src[i + 1] === 'o' || src[i + 1] === 'O')) {
          i += 2;
          while (i < len && (isIdentPart(src[i]) || src[i] === '_')) i++;
        } else {
          while (i < len && (isDigit(src[i]) || src[i] === '_')) i++;
          if (src[i] === '.' && src[i + 1] !== '.') {
            i++;
            while (i < len && (isDigit(src[i]) || src[i] === '_')) i++;
          }
          if (src[i] === 'e' || src[i] === 'E') {
            i++;
            if (src[i] === '+' || src[i] === '-') i++;
            while (i < len && (isDigit(src[i]) || src[i] === '_')) i++;
          }
          if (src[i] === 'n') i++;
        }
        tokens.push({ type: 'number', value: src.slice(start, i), start, end: i, newlineBefore });
        newlineBefore = false;
        continue;
      }

      // Identifier or keyword (also allow private field #ident)
      if (isIdentStart(ch) || (ch === '#' && isIdentStart(src[i + 1]))) {
        const start = i++;
        while (i < len && isIdentPart(src[i])) i++;
        tokens.push({ type: 'ident', value: src.slice(start, i), start, end: i, newlineBefore });
        newlineBefore = false;
        continue;
      }

      // Punctuators
      let matched = null;
      for (const p of MULTI_CHAR_PUNCTS) {
        if (src.startsWith(p, i)) {
          matched = p;
          break;
        }
      }
      if (matched === null) matched = ch;
      if (matched === '{') braceDepth++;
      else if (matched === '}' && braceDepth > 0) braceDepth--;
      tokens.push({ type: 'punct', value: matched, start: i, end: i + matched.length, newlineBefore });
      newlineBefore = false;
      i += matched.length;
    }

    return tokens;
  }

  const PREV_CONTINUATION_PUNCTS = new Set([
    '+', '-', '*', '/', '%', '**', '=', '+=', '-=', '*=', '/=', '%=', '**=',
    '<<=', '>>=', '>>>=', '&=', '^=', '|=', '&&=', '||=', '??=', ',', ':', '?',
    '.', '?.', '&&', '||', '??', '&', '|', '^', '==', '!=', '===', '!==', '<',
    '<=', '>', '>=', '<<', '>>', '>>>', '=>', '!', '~', '...',
  ]);

  const PREV_CONTINUATION_KEYWORDS = new Set([
    'typeof', 'void', 'delete', 'new', 'in', 'instanceof', 'await', 'let',
    'const', 'var', 'else', 'do', 'try', 'catch', 'finally', 'class', 'extends',
    'function', 'async', 'of', 'case', 'with', 'if', 'for', 'while', 'switch',
  ]);

  const NEXT_CONTINUATION_PUNCTS = new Set([
    '.', '?.', '?', ':', '&&', '||', '??', '==', '!=', '===', '!==', '<', '<=',
    '>', '>=', '<<', '>>', '>>>', '*', '/', '%', '**', '&', '|', '^', '=', '+=',
    '-=', '*=', '/=', '%=', '**=', '<<=', '>>=', '>>>=', '&=', '^=', '|=', '&&=',
    '||=', '??=', ',', '=>',
  ]);

  const NEXT_CONTINUATION_KEYWORDS = new Set([
    'in', 'instanceof',
  ]);

  function isOpenToken(t) {
    return (
      (t.type === 'punct' && (t.value === '(' || t.value === '[' || t.value === '{')) ||
      t.type === 'template_open'
    );
  }

  function isCloseToken(t) {
    return (
      (t.type === 'punct' && (t.value === ')' || t.value === ']' || t.value === '}')) ||
      t.type === 'template_close'
    );
  }

  function skipBalanced(tokens, idx) {
    let depth = 0;
    let i = idx;
    while (i < tokens.length) {
      if (isOpenToken(tokens[i])) depth++;
      else if (isCloseToken(tokens[i])) {
        depth--;
        if (depth <= 0) return i + 1;
      }
      i++;
    }
    return tokens.length;
  }

  function splitStatements(tokens) {
    const stmts = [];
    let i = 0;

    function parseOneStatement(startIdx) {
      if (startIdx >= tokens.length) return startIdx;
      const first = tokens[startIdx];

      // Empty statement
      if (first.type === 'punct' && first.value === ';') {
        return startIdx + 1;
      }

      // Block statement
      if (first.type === 'punct' && first.value === '{') {
        return skipBalanced(tokens, startIdx);
      }

      // Function declaration: async? function *? ident? (...) { ... }
      if (
        (first.type === 'ident' && first.value === 'function') ||
        (first.type === 'ident' &&
          first.value === 'async' &&
          startIdx + 1 < tokens.length &&
          tokens[startIdx + 1].type === 'ident' &&
          tokens[startIdx + 1].value === 'function' &&
          !tokens[startIdx + 1].newlineBefore)
      ) {
        let j = startIdx + (first.value === 'async' ? 2 : 1);
        if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === '*') j++;
        if (j < tokens.length && tokens[j].type === 'ident') j++;
        if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === '(') {
          j = skipBalanced(tokens, j);
          if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === '{') {
            j = skipBalanced(tokens, j);
            return j;
          }
        }
      }

      // Class declaration: class ident? (extends ...)? { ... }
      if (first.type === 'ident' && first.value === 'class') {
        let j = startIdx + 1;
        let depth = 0;
        while (j < tokens.length) {
          const t = tokens[j];
          if (depth === 0 && t.type === 'punct' && t.value === '{') {
            return skipBalanced(tokens, j);
          }
          if (isOpenToken(t)) depth++;
          else if (isCloseToken(t)) depth = Math.max(0, depth - 1);
          j++;
        }
        return tokens.length;
      }

      // if (...) stmt (else stmt)?
      if (first.type === 'ident' && first.value === 'if') {
        let j = startIdx + 1;
        if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === '(') {
          j = skipBalanced(tokens, j);
          j = parseOneStatement(j);
          if (j < tokens.length && tokens[j].type === 'ident' && tokens[j].value === 'else') {
            j = parseOneStatement(j + 1);
          }
          return j;
        }
      }

      // for await? (...) stmt | while (...) stmt | with (...) stmt
      if (first.type === 'ident' && (first.value === 'for' || first.value === 'while' || first.value === 'with')) {
        let j = startIdx + 1;
        if (first.value === 'for' && j < tokens.length && tokens[j].type === 'ident' && tokens[j].value === 'await') {
          j++;
        }
        if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === '(') {
          j = skipBalanced(tokens, j);
          return parseOneStatement(j);
        }
      }

      // switch (...) { ... }
      if (first.type === 'ident' && first.value === 'switch') {
        let j = startIdx + 1;
        if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === '(') {
          j = skipBalanced(tokens, j);
          if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === '{') {
            return skipBalanced(tokens, j);
          }
        }
      }

      // try { ... } (catch (...)? { ... })? (finally { ... })?
      if (first.type === 'ident' && first.value === 'try') {
        let j = startIdx + 1;
        if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === '{') {
          j = skipBalanced(tokens, j);
          if (j < tokens.length && tokens[j].type === 'ident' && tokens[j].value === 'catch') {
            j++;
            if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === '(') {
              j = skipBalanced(tokens, j);
            }
            if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === '{') {
              j = skipBalanced(tokens, j);
            }
          }
          if (j < tokens.length && tokens[j].type === 'ident' && tokens[j].value === 'finally') {
            j++;
            if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === '{') {
              j = skipBalanced(tokens, j);
            }
          }
          return j;
        }
      }

      // do stmt while (...) ;?
      if (first.type === 'ident' && first.value === 'do') {
        let j = parseOneStatement(startIdx + 1);
        if (j < tokens.length && tokens[j].type === 'ident' && tokens[j].value === 'while') {
          j++;
          if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === '(') {
            j = skipBalanced(tokens, j);
          }
          if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === ';') {
            j++;
          }
          return j;
        }
      }

      // Static ESM import declaration:
      //   import "mod" [with/assert { ... }];
      //   import [type] <bindings> from "mod" [with/assert { ... }];
      if (first.type === 'ident' && first.value === 'import') {
        const next = tokens[startIdx + 1];
        if (next && !(next.type === 'punct' && (next.value === '(' || next.value === '.'))) {
          let j = startIdx + 1;
          if (next.type === 'string') {
            j = startIdx + 2;
          } else {
            let depth = 0;
            while (j < tokens.length) {
              const t = tokens[j];
              if (depth === 0 && t.type === 'ident' && t.value === 'from') {
                j++;
                if (j < tokens.length && tokens[j].type === 'string') j++;
                break;
              }
              if (depth === 0 && t.type === 'punct' && t.value === ';') {
                return j + 1;
              }
              if (isOpenToken(t)) depth++;
              else if (isCloseToken(t)) depth = Math.max(0, depth - 1);
              j++;
            }
          }
          if (
            j + 1 < tokens.length &&
            tokens[j].type === 'ident' &&
            (tokens[j].value === 'with' || tokens[j].value === 'assert') &&
            tokens[j + 1].type === 'punct' &&
            tokens[j + 1].value === '{'
          ) {
            j = skipBalanced(tokens, j + 1);
          }
          if (j < tokens.length && tokens[j].type === 'punct' && tokens[j].value === ';') {
            j++;
          }
          return j;
        }
      }

      // Labeled statement: ident : stmt
      if (
        first.type === 'ident' &&
        startIdx + 1 < tokens.length &&
        tokens[startIdx + 1].type === 'punct' &&
        tokens[startIdx + 1].value === ':'
      ) {
        return parseOneStatement(startIdx + 2);
      }

      // General statement (declaration or expression) terminated by `;` or ASI newline at depth 0.
      let j = startIdx;
      let depth = 0;
      while (j < tokens.length) {
        const tok = tokens[j];
        if (depth === 0 && j > startIdx && tok.newlineBefore) {
          const prev = tokens[j - 1];
          const prevContinues =
            (prev.type === 'punct' && PREV_CONTINUATION_PUNCTS.has(prev.value)) ||
            (prev.type === 'ident' && PREV_CONTINUATION_KEYWORDS.has(prev.value));
          const nextContinues =
            (tok.type === 'punct' && NEXT_CONTINUATION_PUNCTS.has(tok.value)) ||
            (tok.type === 'ident' && NEXT_CONTINUATION_KEYWORDS.has(tok.value)) ||
            (tok.type === 'punct' && (tok.value === '+' || tok.value === '-'));
          if (!prevContinues && !nextContinues) {
            return j;
          }
        }
        if (depth === 0 && tok.type === 'punct' && tok.value === ';') {
          return j + 1;
        }
        if (isOpenToken(tok)) depth++;
        else if (isCloseToken(tok)) depth = Math.max(0, depth - 1);
        j++;
      }
      return tokens.length;
    }

    while (i < tokens.length) {
      const next = parseOneStatement(i);
      if (next <= i) {
        i++;
        continue;
      }
      // Drop standalone empty `;` statements.
      if (!(next === i + 1 && tokens[i].type === 'punct' && tokens[i].value === ';')) {
        stmts.push({ startIdx: i, endIdx: next });
      }
      i = next;
    }
    return stmts;
  }

  // Extract all bound identifier names from a top-level `let`/`const`/`var` declaration.
  function extractVarDeclBindings(tokens, startIdx, endIdx) {
    const names = [];
    let i = startIdx + 1; // skip let/const/var

    function skipExprUntil(stopPuncts) {
      let depth = 0;
      while (i < endIdx) {
        const t = tokens[i];
        if (depth === 0 && t.type === 'punct' && stopPuncts.has(t.value)) return;
        if (isOpenToken(t)) depth++;
        else if (isCloseToken(t)) {
          if (depth === 0) return;
          depth--;
        }
        i++;
      }
    }

    function parsePattern() {
      if (i >= endIdx) return;
      const t = tokens[i];
      if (t.type === 'ident') {
        names.push(t.value);
        i++;
        return;
      }
      if (t.type === 'punct' && t.value === '{') {
        i++;
        while (i < endIdx) {
          if (tokens[i].type === 'punct' && tokens[i].value === '}') {
            i++;
            return;
          }
          if (tokens[i].type === 'punct' && tokens[i].value === ',') {
            i++;
            continue;
          }
          if (tokens[i].type === 'punct' && tokens[i].value === '...') {
            i++;
            parsePattern();
          } else if (tokens[i].type === 'punct' && tokens[i].value === '[') {
            // Computed property key: [expr]: pattern
            i = skipBalanced(tokens, i);
            if (i < endIdx && tokens[i].type === 'punct' && tokens[i].value === ':') {
              i++;
              parsePattern();
            }
          } else if (
            (tokens[i].type === 'ident' || tokens[i].type === 'string' || tokens[i].type === 'number') &&
            i + 1 < endIdx &&
            tokens[i + 1].type === 'punct' &&
            tokens[i + 1].value === ':'
          ) {
            i += 2;
            parsePattern();
          } else if (tokens[i].type === 'ident') {
            names.push(tokens[i].value);
            i++;
          } else {
            i++;
          }
          if (i < endIdx && tokens[i].type === 'punct' && tokens[i].value === '=') {
            i++;
            skipExprUntil(new Set([',', '}']));
          }
        }
        return;
      }
      if (t.type === 'punct' && t.value === '[') {
        i++;
        while (i < endIdx) {
          if (tokens[i].type === 'punct' && tokens[i].value === ']') {
            i++;
            return;
          }
          if (tokens[i].type === 'punct' && tokens[i].value === ',') {
            i++;
            continue;
          }
          if (tokens[i].type === 'punct' && tokens[i].value === '...') {
            i++;
            parsePattern();
          } else {
            parsePattern();
          }
          if (i < endIdx && tokens[i].type === 'punct' && tokens[i].value === '=') {
            i++;
            skipExprUntil(new Set([',', ']']));
          }
        }
      }
    }

    const declaratorRanges = [];
    while (i < endIdx) {
      if (tokens[i].type === 'punct' && tokens[i].value === ';') break;
      const declStart = i;
      const namesBefore = names.length;
      parsePattern();
      if (i < endIdx && tokens[i].type === 'punct' && tokens[i].value === '=') {
        i++;
        skipExprUntil(new Set([',', ';']));
      }
      declaratorRanges.push({
        startIdx: declStart,
        endIdx: i,
        names: names.slice(namesBefore),
      });
      if (i < endIdx && tokens[i].type === 'punct' && tokens[i].value === ',') {
        i++;
      } else {
        break;
      }
    }
    return { names, declaratorRanges };
  }

  const NON_EXPR_KEYWORDS = new Set([
    'const', 'var', 'class', 'if', 'for', 'while', 'do', 'switch', 'try',
    'throw', 'return', 'break', 'continue', 'debugger', 'with', 'export',
  ]);

  function isVarDeclStatement(tokens, stmt) {
    const first = tokens[stmt.startIdx];
    if (first.type !== 'ident') return false;
    if (first.value === 'const' || first.value === 'var') return true;
    if (first.value === 'let') {
      const next = tokens[stmt.startIdx + 1];
      if (!next) return false;
      return (
        next.type === 'ident' ||
        (next.type === 'punct' && (next.value === '{' || next.value === '['))
      );
    }
    return false;
  }

  function getFunctionDeclName(tokens, stmt) {
    const first = tokens[stmt.startIdx];
    let idx = stmt.startIdx;
    if (first.type === 'ident' && first.value === 'async') {
      const second = tokens[idx + 1];
      if (!second || second.type !== 'ident' || second.value !== 'function' || second.newlineBefore) {
        return null;
      }
      idx += 2;
    } else if (first.type === 'ident' && first.value === 'function') {
      idx += 1;
    } else {
      return null;
    }
    if (idx < stmt.endIdx && tokens[idx].type === 'punct' && tokens[idx].value === '*') idx++;
    if (idx < stmt.endIdx && tokens[idx].type === 'ident') {
      return tokens[idx].value;
    }
    return null;
  }

  function getClassDeclName(tokens, stmt) {
    const first = tokens[stmt.startIdx];
    if (first.type !== 'ident' || first.value !== 'class') return null;
    const second = tokens[stmt.startIdx + 1];
    if (second && second.type === 'ident' && second.value !== 'extends') {
      return second.value;
    }
    return null;
  }

  function isExpressionStatement(tokens, stmt) {
    const first = tokens[stmt.startIdx];
    if (first.type === 'punct' && first.value === '{') return false;
    if (first.type === 'ident') {
      if (NON_EXPR_KEYWORDS.has(first.value)) return false;
      if (first.value === 'let' && isVarDeclStatement(tokens, stmt)) return false;
      if (getFunctionDeclName(tokens, stmt) !== null) return false;
      if (first.value === 'function') return false;
      if (
        first.value === 'async' &&
        stmt.startIdx + 1 < stmt.endIdx &&
        tokens[stmt.startIdx + 1].type === 'ident' &&
        tokens[stmt.startIdx + 1].value === 'function' &&
        !tokens[stmt.startIdx + 1].newlineBefore
      ) {
        return false;
      }
      if (first.value === 'import') {
        const next = tokens[stmt.startIdx + 1];
        // `import(...)` and `import.meta` are expressions; static `import ...` is not.
        if (!next || next.type !== 'punct' || (next.value !== '(' && next.value !== '.')) {
          return false;
        }
      }
      // Labeled statement: `label: ...`
      if (
        stmt.startIdx + 1 < stmt.endIdx &&
        tokens[stmt.startIdx + 1].type === 'punct' &&
        tokens[stmt.startIdx + 1].value === ':'
      ) {
        return false;
      }
    }
    return true;
  }

  function isStandaloneObjectLiteral(src) {
    try {
      new vm.Script(src);
      return false;
    } catch {
      try {
        new vm.Script(`(${src})`);
        return true;
      } catch {
        return false;
      }
    }
  }

  function decodeJsStringLiteral(raw) {
    if (!raw || raw.length < 2) return null;
    const quote = raw[0];
    if (quote !== '"' && quote !== "'") return null;
    try {
      // Safe literal decode (no arbitrary code execution; token came from string lexer).
      return new vm.Script(`(${raw})`).runInNewContext({});
    } catch {
      return null;
    }
  }

  // Rewrite a top-level static ESM `import` declaration into an `await __rebarImport(...)`
  // statement that persists all imported bindings onto `globalThis` across eval cells.
  function rewriteStaticImportStatement(tokens, stmt, code) {
    const first = tokens[stmt.startIdx];
    if (first.type !== 'ident' || first.value !== 'import') return null;
    const second = tokens[stmt.startIdx + 1];
    if (!second || (second.type === 'punct' && (second.value === '(' || second.value === '.'))) {
      return null;
    }

    let endIdx = stmt.endIdx;
    if (endIdx > stmt.startIdx && tokens[endIdx - 1].type === 'punct' && tokens[endIdx - 1].value === ';') {
      endIdx--;
    }

    let i = stmt.startIdx + 1;
    if (i >= endIdx) return null;

    // Optional trailing import attributes: `with { ... }` or `assert { ... }`
    let attrSrc = null;
    const parseTrailingAttributes = (pos) => {
      if (
        pos + 1 < endIdx &&
        tokens[pos].type === 'ident' &&
        (tokens[pos].value === 'with' || tokens[pos].value === 'assert') &&
        tokens[pos + 1].type === 'punct' &&
        tokens[pos + 1].value === '{'
      ) {
        const attrEnd = skipBalanced(tokens, pos + 1);
        if (attrEnd === endIdx) {
          attrSrc = code.slice(tokens[pos + 1].start, tokens[attrEnd - 1].end);
          return attrEnd;
        }
      }
      return pos;
    };

    // 1. Side-effect import: `import "mod"`
    if (tokens[i].type === 'string') {
      const specSrc = tokens[i].value;
      const after = parseTrailingAttributes(i + 1);
      if (after !== endIdx) return null;
      return attrSrc
        ? `await __rebarImport(${specSrc}, ${attrSrc});`
        : `await __rebarImport(${specSrc});`;
    }

    // Ignore TypeScript type-only imports: `import type Foo from "m"`, `import type { A } from "m"`, `import type * as N from "m"`.
    // Keep valid JS `import type from "m"` intact.
    if (tokens[i].type === 'ident' && tokens[i].value === 'type') {
      const afterType = tokens[i + 1];
      const isTypeOnly =
        afterType &&
        ((afterType.type === 'punct' && (afterType.value === '{' || afterType.value === '*')) ||
          (afterType.type === 'ident' &&
            afterType.value !== 'from' &&
            i + 2 < endIdx &&
            tokens[i + 2].type === 'ident' &&
            tokens[i + 2].value === 'from'));
      if (isTypeOnly) {
        return '/* type-only import ignored */';
      }
    }

    let defaultBinding = null;
    let namespaceBinding = null;
    const namedBindings = []; // { exportName, localName }

    // Optional default import identifier
    if (tokens[i].type === 'ident' && tokens[i].value !== 'from') {
      defaultBinding = tokens[i].value;
      i++;
      if (i < endIdx && tokens[i].type === 'punct' && tokens[i].value === ',') {
        i++;
      }
    }

    // Optional namespace (`* as ns`) or named (`{ a, b as c }`) clause
    if (i < endIdx && tokens[i].type === 'punct' && tokens[i].value === '*') {
      if (
        i + 2 < endIdx &&
        tokens[i + 1].type === 'ident' &&
        tokens[i + 1].value === 'as' &&
        tokens[i + 2].type === 'ident'
      ) {
        namespaceBinding = tokens[i + 2].value;
        i += 3;
      } else {
        return null;
      }
    } else if (i < endIdx && tokens[i].type === 'punct' && tokens[i].value === '{') {
      i++;
      while (i < endIdx) {
        if (tokens[i].type === 'punct' && tokens[i].value === '}') {
          i++;
          break;
        }
        if (tokens[i].type === 'punct' && tokens[i].value === ',') {
          i++;
          continue;
        }
        // Skip inline TS `type Foo` / `type Foo as Bar` inside `{ ... }`, while keeping `{ type }` and `{ type as t }`.
        if (
          tokens[i].type === 'ident' &&
          tokens[i].value === 'type' &&
          i + 1 < endIdx &&
          (tokens[i + 1].type === 'ident' || tokens[i + 1].type === 'string') &&
          tokens[i + 1].value !== 'as'
        ) {
          i += 2;
          if (
            i + 1 < endIdx &&
            tokens[i].type === 'ident' &&
            tokens[i].value === 'as' &&
            tokens[i + 1].type === 'ident'
          ) {
            i += 2;
          }
          continue;
        }
        let exportName;
        if (tokens[i].type === 'ident') {
          exportName = tokens[i].value;
          i++;
        } else if (tokens[i].type === 'string') {
          exportName = decodeJsStringLiteral(tokens[i].value);
          if (exportName === null) return null;
          i++;
        } else {
          return null;
        }
        let localName = exportName;
        if (
          i + 1 < endIdx &&
          tokens[i].type === 'ident' &&
          tokens[i].value === 'as' &&
          tokens[i + 1].type === 'ident'
        ) {
          localName = tokens[i + 1].value;
          i += 2;
        }
        namedBindings.push({ exportName, localName });
      }
    }

    if (
      i + 1 >= endIdx ||
      tokens[i].type !== 'ident' ||
      tokens[i].value !== 'from' ||
      tokens[i + 1].type !== 'string'
    ) {
      return null;
    }
    const specSrc = tokens[i + 1].value;
    const after = parseTrailingAttributes(i + 2);
    if (after !== endIdx) return null;

    const loadExpr = attrSrc
      ? `await __rebarImport(${specSrc}, ${attrSrc})`
      : `await __rebarImport(${specSrc})`;
    const assigns = [];
    if (defaultBinding) {
      assigns.push(`globalThis.${defaultBinding} = __rebar_m.default;`);
    }
    if (namespaceBinding) {
      assigns.push(`globalThis.${namespaceBinding} = __rebar_m;`);
    }
    for (const { exportName, localName } of namedBindings) {
      assigns.push(`globalThis.${localName} = __rebar_m[${JSON.stringify(exportName)}];`);
    }
    return `{\nconst __rebar_m = ${loadExpr};\n${assigns.join(' ')}\n}`;
  }

  function rewriteCell(code) {
    const tokens = tokenize(code);
    if (tokens.length === 0) return null;

    const stmts = splitStatements(tokens);
    if (stmts.length === 0) return null;

    // Handle single-statement object literal like `{ a: 1, b: 2 }` just like Node REPL.
    if (
      stmts.length === 1 &&
      tokens[stmts[0].startIdx].type === 'punct' &&
      tokens[stmts[0].startIdx].value === '{' &&
      isStandaloneObjectLiteral(code)
    ) {
      return `(async function() {\nreturn (\n${code}\n);\n}).call(globalThis)`;
    }

    const hoisted = [];
    const body = [];

    for (let s = 0; s < stmts.length; s++) {
      const stmt = stmts[s];
      const isLast = s === stmts.length - 1;
      const firstTok = tokens[stmt.startIdx];
      const lastTok = tokens[stmt.endIdx - 1];
      const stmtSrc = code.slice(firstTok.start, lastTok.end);

      // 0. Top-level static ESM `import` declaration -> dynamic __rebarImport + persist onto globalThis
      const rewrittenImport = rewriteStaticImportStatement(tokens, stmt, code);
      if (rewrittenImport !== null) {
        body.push(rewrittenImport);
        continue;
      }

      // 1. Top-level function declaration -> hoist onto globalThis
      const fnName = getFunctionDeclName(tokens, stmt);
      if (fnName !== null) {
        hoisted.push(`globalThis.${fnName} = ${stmtSrc};`);
        continue;
      }

      // 2. Top-level class declaration -> persist in-place on globalThis
      const clsName = getClassDeclName(tokens, stmt);
      if (clsName !== null) {
        body.push(`globalThis.${clsName} = ${stmtSrc};`);
        continue;
      }

      // 3. Top-level let / const / var declaration -> scoped block + persist onto globalThis
      if (isVarDeclStatement(tokens, stmt)) {
        const { names, declaratorRanges } = extractVarDeclBindings(tokens, stmt.startIdx, stmt.endIdx);
        if (names.length > 0) {
          const uniqueNames = [...new Set(names)];
          const isVar = firstTok.value === 'var';
          const hasDuplicates = uniqueNames.length < names.length;
          if (isVar && hasDuplicates) {
            // Duplicate var names in one statement (e.g. `var a = 1, a = 2;`): isolate each declarator.
            for (const decl of declaratorRanges) {
              const declSrc = code.slice(
                tokens[decl.startIdx].start,
                tokens[decl.endIdx - 1].end,
              );
              const declUnique = [...new Set(decl.names)];
              const assigns = declUnique.map((n) => `globalThis.${n} = ${n};`).join(' ');
              body.push(`{\nlet ${declSrc}\n;${assigns}\n}`);
            }
          } else {
            const rewrittenDecl = isVar
              ? 'let' + stmtSrc.slice(firstTok.end - firstTok.start)
              : stmtSrc;
            const assigns = uniqueNames.map((n) => `globalThis.${n} = ${n};`).join(' ');
            body.push(`{\n${rewrittenDecl}\n;${assigns}\n}`);
          }
          continue;
        }
      }

      // 4. Trailing expression statement -> return its evaluated value
      if (isLast && isExpressionStatement(tokens, stmt)) {
        const exprEndIdx =
          lastTok.type === 'punct' && lastTok.value === ';' ? stmt.endIdx - 1 : stmt.endIdx;
        if (exprEndIdx > stmt.startIdx) {
          const exprSrc = code.slice(firstTok.start, tokens[exprEndIdx - 1].end);
          body.push(`return (\n${exprSrc}\n);`);
          continue;
        }
      }

      body.push(stmtSrc);
    }

    return `(async function() {\n${hoisted.join('\n')}\n${body.join('\n')}\n}).call(globalThis)`;
  }

  // ============================================================================
  // Cell Execution & Protocol Loop
  // ============================================================================

  function cancelToolsForEval(evalId, reason) {
    for (const [callId, entry] of pendingTools.entries()) {
      if (entry.evalId === evalId) {
        pendingTools.delete(callId);
        entry.reject(new Error(reason));
      }
    }
  }

  function compileScript(wrapped, filename) {
    const opts = { filename };
    if (vm.constants && vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER !== undefined) {
      opts.importModuleDynamically = vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER;
    }
    return new vm.Script(wrapped, opts);
  }

  async function executeCell(msg) {
    const evalId = String(msg.id ?? '');
    const code = msg.code;
    const cwd = msg.cwd;

    activeEvalId = evalId;
    const interruptPromise = new Promise((_, reject) => {
      activeInterrupt = (reason) => {
        cancelToolsForEval(evalId, reason);
        reject(new Error(reason));
      };
    });

    try {
      if (typeof code !== 'string') {
        sendFrame({ type: 'done', id: evalId, ok: false, error: "Missing or invalid 'code' field" });
        return;
      }

      if (typeof cwd === 'string' && cwd.length > 0) {
        process.chdir(cwd);
      }

      const wrapped = rewriteCell(code);
      if (wrapped === null) {
        sendFrame({ type: 'done', id: evalId, ok: true });
        return;
      }

      cellCounter++;
      const filename = path.join(process.cwd(), `cell-${cellCounter}.js`);
      const script = compileScript(wrapped, filename);
      const cellPromise = Promise.resolve(script.runInContext(vmContext));
      // Prevent unhandled rejection if cellPromise rejects after SIGINT already won the race.
      cellPromise.catch(() => {});

      const result = await Promise.race([cellPromise, interruptPromise]);
      if (shuttingDown) return;

      const done = { type: 'done', id: evalId, ok: true };
      const formatted = formatDoneValue(result);
      if (formatted !== undefined) done.value = formatted;
      sendFrame(done);
    } catch (err) {
      if (shuttingDown) return;
      let errText = formatError(err);
      if (
        errText.includes('SyntaxError') &&
        /\bimport\b/.test(typeof code === 'string' ? code : '') &&
        !errText.includes('await import(')
      ) {
        errText +=
          '\nHint: static `import` declarations are only supported at top level; use `await import(...)` inside functions or blocks.';
      }
      sendFrame({ type: 'done', id: evalId, ok: false, error: errText });
    } finally {
      cancelToolsForEval(evalId, 'Cell finished or interrupted');
      activeInterrupt = null;
      activeEvalId = null;
    }
  }

  async function drainEvalQueue() {
    if (runningEval) return;
    runningEval = true;
    try {
      while (!shuttingDown && evalQueue.length > 0) {
        const msg = evalQueue.shift();
        if (msg.type === 'exit') {
          shuttingDown = true;
          break;
        }
        await executeCell(msg);
      }
    } finally {
      runningEval = false;
      if (shuttingDown) {
        finishExit();
      }
    }
  }

  function finishExit() {
    for (const [callId, entry] of pendingTools.entries()) {
      pendingTools.delete(callId);
      entry.reject(new Error('Worker shutting down'));
    }
    try {
      process.stdin.pause();
    } catch {}
    let exited = false;
    const done = () => {
      if (exited) return;
      exited = true;
      process.exit(0);
    };
    try {
      rawStdoutWrite('', done);
    } catch {
      done();
    }
    const timer = setTimeout(done, 50);
    if (timer && typeof timer.unref === 'function') timer.unref();
  }

  function enqueueExit() {
    if (stdinClosed) return;
    stdinClosed = true;
    for (const [callId, entry] of pendingTools.entries()) {
      pendingTools.delete(callId);
      entry.reject(new Error('stdin closed'));
    }
    evalQueue.push({ type: 'exit' });
    drainEvalQueue();
  }

  function requestImmediateExit() {
    if (shuttingDown) return;
    shuttingDown = true;
    stdinClosed = true;
    if (activeInterrupt) {
      activeInterrupt('Worker shutting down');
    }
    if (!runningEval) {
      finishExit();
    }
  }

  function handleMessage(msg) {
    if (!msg || typeof msg !== 'object') return;
    switch (msg.type) {
      case 'tool_result': {
        const callId = msg.id;
        if (typeof callId !== 'string') return;
        const entry = pendingTools.get(callId);
        if (!entry) return;
        pendingTools.delete(callId);
        const text = typeof msg.text === 'string' ? msg.text : msg.text == null ? '' : String(msg.text);
        const isError = Boolean(msg.isError);
        entry.resolve(makeVmToolResult(text, isError));
        break;
      }
      case 'eval': {
        evalQueue.push(msg);
        drainEvalQueue();
        break;
      }
      case 'exit': {
        enqueueExit();
        break;
      }
      default:
        break;
    }
  }

  process.on('SIGINT', () => {
    if (activeEvalId !== null && activeInterrupt) {
      activeInterrupt('Interrupted (SIGINT)');
    }
  });

  process.on('SIGTERM', () => {
    requestImmediateExit();
  });

  process.on('unhandledRejection', (reason) => {
    emitStream('stderr', `UnhandledRejection: ${formatError(reason)}\n`);
  });

  process.on('uncaughtException', (err) => {
    if (activeEvalId !== null) {
      emitStream('stderr', `UncaughtException: ${formatError(err)}\n`);
    } else {
      try {
        rawStderrWrite(`Fatal worker error: ${formatError(err)}\n`);
      } catch {}
    }
  });

  let inputBuffer = '';
  process.stdin.setEncoding('utf8');
  process.stdin.on('data', (chunk) => {
    inputBuffer += chunk;
    let nl;
    while ((nl = inputBuffer.indexOf('\n')) !== -1) {
      const line = inputBuffer.slice(0, nl).trim();
      inputBuffer = inputBuffer.slice(nl + 1);
      if (!line) continue;
      try {
        handleMessage(JSON.parse(line));
      } catch {
        // Ignore malformed JSON lines.
      }
    }
  });

  process.stdin.on('end', () => {
    const tail = inputBuffer.trim();
    inputBuffer = '';
    if (tail) {
      try {
        handleMessage(JSON.parse(tail));
      } catch {
        // Ignore malformed trailing JSON.
      }
    }
    enqueueExit();
  });

  process.stdin.resume();
  sendFrame({ type: 'ready' });
})();
