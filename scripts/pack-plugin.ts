import { createHash } from 'node:crypto';
import { copyFile, mkdir, mkdtemp, readFile, rename, rm, writeFile } from 'node:fs/promises';
import { basename, join, resolve } from 'node:path';
import pkg from '../package.json';
import { toolNames } from '../runtime';
import { contextNames } from '../context';

const root = resolve(import.meta.dir, '..');
const dist = join(root, 'dist');
await mkdir(dist, { recursive: true });
const stage = await mkdtemp(join(dist, '.pack-'));
const plugin = join(stage, pkg.name);
const output = join(dist, `${pkg.name}-${pkg.version}.zip`);
async function json(path: string, body: unknown) {
  await writeFile(join(plugin, path), `${JSON.stringify(body, null, 2)}\n`);
}
try {
  for (const dir of ['runtime/patches', 'scripts', 'rules', 'notices']) await mkdir(join(plugin, dir), { recursive: true });
  // Positive release inventory. Never recurse into the checkout, installed
  // user plugins, or node_modules (which contains host-specific native code).
  const files = ['server.ts', 'runtime.ts', 'context.ts', 'refactor.ts', 'package.json', 'bun.lock', 'tsconfig.json', ...Object.values(pkg.patchedDependencies)];
  const hash = createHash('sha256');
  for (const file of files.sort()) {
    const bytes = await readFile(join(root, file));
    hash.update(`${file}\0${bytes.length}\0`).update(bytes);
    await writeFile(join(plugin, 'runtime', file), bytes);
  }
  await writeFile(join(plugin, 'runtime.sha256'), hash.digest('hex') + '\n');
  await copyFile(join(root, 'plugin/start.ts'), join(plugin, 'scripts/start.ts'));
  await copyFile(join(root, 'rules/devkit.md'), join(plugin, 'rules/AGENTS.md'));
  await copyFile(join(root, 'README.md'), join(plugin, 'README.md'));
  await copyFile(join(root, 'node_modules/@oh-my-pi/pi-coding-agent/LICENSE'), join(plugin, 'notices/OMP-LICENSE.txt'));
  await json('plugin.json', { name: pkg.name, version: pkg.version, displayName: 'Agy Devkit', description: 'Persistent Python and JavaScript, snapshot-based file edits, language-server navigation, and previewable refactors for local coding work.' });
  const names = ['open_workspace', ...toolNames, 'close_workspace', ...contextNames];
  await json('mcp_config.json', { mcpServers: { tools: {
    command: 'bun', args: ['${PLUGIN_ROOT}/scripts/start.ts'],
    tools: Object.fromEntries(names.map(name => [name, { eager: true }])),
  } } });
  const archive = join(stage, basename(output));
  await Bun.$`zip -X -q -r ${archive} ${pkg.name}`.cwd(stage);
  await rename(archive, output);
  console.log(output);
} finally {
  await rm(stage, { recursive: true, force: true });
}
