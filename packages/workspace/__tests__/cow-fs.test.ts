import { describe, expect, it, afterEach } from 'vitest';
import { mkdir, mkdtemp, readFile, realpath, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  cloneDirCow,
  computeCacheSeedKey,
  CowSeedCache,
  hashLockfiles,
  hasDisallowedSeedEntries,
  makeTreeRemovable,
  sanitizeClonedSeedTree,
} from '@cadre-dev/workspace';

const tempDirs: string[] = [];
async function makeTempDir(prefix = 'cadre-cow-test-'): Promise<string> {
  const dir = await realpath(await mkdtemp(join(tmpdir(), prefix)));
  tempDirs.push(dir);
  return dir;
}

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await makeTreeRemovable(dir);
    await rm(dir, { recursive: true, force: true }).catch(() => undefined);
  }
});

describe('@cadre-dev/workspace CoW primitives and CowSeedCache', () => {
  it('computes deterministic cache seed keys and lockfile hashes', async () => {
    const dir = await makeTempDir();
    await writeFile(join(dir, 'package-lock.json'), '{"lockfileVersion":3}');
    const hashes = await hashLockfiles(dir, ['package-lock.json', 'missing.lock']);
    expect(Object.keys(hashes)).toEqual(['package-lock.json']);

    const k1 = computeCacheSeedKey({
      toolchainVersion: 'node-26',
      lockfileHashes: { b: '2', a: '1' },
      buildProfile: 'release',
    });
    const k2 = computeCacheSeedKey({
      toolchainVersion: 'node-26',
      lockfileHashes: { a: '1', b: '2' },
      buildProfile: 'release',
    });
    expect(k1).toBe(k2);
  });

  it('promotes and seeds CoW directories while rejecting symlinks', async () => {
    const dir = await makeTempDir();
    const src = join(dir, 'src');
    const dest = join(dir, 'dest');
    const cacheDir = join(dir, 'cache');
    await mkdir(src, { recursive: true });
    await mkdir(dest, { recursive: true });
    await writeFile(join(src, 'artifact.txt'), 'compiled');
    await writeFile(join(src, '.lock'), 'strip-me');

    const cache = new CowSeedCache(cacheDir);
    const promoted = await cache.promoteFrom('build', 'key1', src, {
      stripPaths: ['.lock'],
      cloneOptions: { fallbackToCopy: true },
    });
    expect(promoted).toBe(true);
    expect(await cache.hasSeed('build', 'key1')).toBe(true);

    const applied = await cache.seedTo('build', 'key1', dest, {
      cloneOptions: { fallbackToCopy: true },
    });
    expect(applied).toBe(true);
    expect(await readFile(join(dest, 'artifact.txt'), 'utf8')).toBe('compiled');
    await expect(readFile(join(dest, '.lock'), 'utf8')).rejects.toThrow();

    // Symlinks are rejected by sanitizeClonedSeedTree & hasDisallowedSeedEntries
    if (process.platform !== 'win32') {
      const badDir = join(dir, 'bad');
      await mkdir(badDir, { recursive: true });
      await symlink(join(src, 'artifact.txt'), join(badDir, 'link'));
      expect(await sanitizeClonedSeedTree(badDir)).toBe(false);
      expect(await hasDisallowedSeedEntries(badDir)).toBe(true);
    }

    // cloneDirCow handles fallback copy cleanly
    const copyDest = join(dir, 'copy-dest');
    expect(await cloneDirCow(src, copyDest, { fallbackToCopy: true })).toBe(true);
    expect(await readFile(join(copyDest, 'artifact.txt'), 'utf8')).toBe('compiled');

    await cache.removeSeed('build', 'key1');
    expect(await cache.hasSeed('build', 'key1')).toBe(false);
  });
});
