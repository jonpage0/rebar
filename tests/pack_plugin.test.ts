import { expect, test } from 'bun:test';
import { execFileSync } from 'node:child_process';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const root = join(import.meta.dir, '..');
const pack = join(root, 'scripts/pack-plugin.sh');

test('release ZIPs use the installed tool catalog, routing rules, and playbook', async () => {
  const dist = await mkdtemp(join(tmpdir(), 'rebar-pack-'));
  try {
    const fixture = join(dist, 'binary');
    const sums = join(dist, 'checksums.sha256');
    const version = (await Bun.file(join(root, 'package.json')).json()).version;
    expect((await Bun.file(join(root, 'packaging/plugin.json')).json()).version).toBe(version);
    await writeFile(fixture, 'fixture\n');
    await writeFile(sums, new Bun.CryptoHasher('sha256').update('fixture\n').digest('hex') +
      '  rebar-' + version + '-darwin-arm64\n');
    for (const args of [['--offline', 'darwin-arm64', fixture], ['--universal', sums]]) {
      const archive = execFileSync('sh', [pack, ...args, '--version', version, '--dist-dir', dist, '--skip-validate'],
        { cwd: root, encoding: 'utf8' }).trim();
      const entry = (path: string) => execFileSync('unzip', ['-p', archive, 'rebar/' + path], { encoding: 'utf8' });
      expect(JSON.parse(entry('plugin.json')).version).toBe(version);
      expect(entry('mcp_config.json')).toBe(await readFile(join(root, 'packaging/mcp_config.json'), 'utf8'));
      expect(entry('rules/AGENTS.md')).toBe(await readFile(join(root, 'rules/rebar.md'), 'utf8'));
      expect(entry('skills/rebar/SKILL.md')).toBe(await readFile(join(root, 'skills/rebar/SKILL.md'), 'utf8'));
      for (const name of ['LICENSE-MIT', 'LICENSE-APACHE']) {
        expect(entry(name)).toBe(await readFile(join(root, name), 'utf8'));
      }
      if (args[0] === '--offline') {
        expect(entry('bin/rebar')).toBe('fixture\n');
      } else {
        expect(entry('checksums.sha256')).toBe(await readFile(sums, 'utf8'));
      }
    }
  } finally {
    await rm(dist, { recursive: true, force: true });
  }
}, 20_000);
