import { cp, mkdir, mkdtemp, readFile, rename, rm } from 'node:fs/promises';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

// No package imports before bootstrap. Antigravity's plugin root is read-only;
// only publish a runtime to the shared plugin data directory after install succeeds.
const root = join(import.meta.dir, '..');
const data = process.env.PLUGIN_DATA;
if (!data) throw new Error('Run this launcher as an installed Antigravity plugin (PLUGIN_DATA is required).');
if (Bun.semver.order(Bun.version, '1.4.4') < 0) throw new Error('agy-devkit requires Bun 1.4.4 or newer.');
const id = (await readFile(join(root, 'runtime.sha256'), 'utf8')).trim();
if (!/^[a-f0-9]{64}$/.test(id)) throw new Error('Invalid agy-devkit runtime identity; reinstall the plugin.');
const runtime = join(data, `runtime-${process.platform}-${process.arch}-${id}`);
const entry = join(runtime, 'server.ts');
if (!await Bun.file(entry).exists()) {
  await mkdir(data, { recursive: true });
  const stage = await mkdtemp(join(data, '.install-'));
  try {
    await cp(join(root, 'runtime'), stage, { recursive: true });
    // stdout belongs exclusively to the MCP transport. Dependencies and the
    // local patch come from the shipped lockfile, not the active workspace.
    const install = Bun.spawn([process.execPath, 'install', '--production', '--frozen-lockfile', '--ignore-scripts'], {
      cwd: stage, stdin: 'ignore', stdout: 2, stderr: 'inherit',
    });
    const status = await install.exited;
    if (status !== 0) throw new Error(`Devkit dependency install exited ${status}; check registry/network access.`);
    try {
      await rename(stage, runtime);
    } catch (error) {
      // Another conversation may have finished installing the same content first.
      if (!['EEXIST', 'ENOTEMPTY'].includes((error as NodeJS.ErrnoException).code ?? '') || !await Bun.file(entry).exists()) throw error;
    }
  } finally {
    await rm(stage, { recursive: true, force: true });
  }
}
// A plugin installation never opts into searching local history implicitly.
process.env.AGY_DEVKIT_CONTEXT_COMMAND ??= '';
await import(pathToFileURL(entry).href);
