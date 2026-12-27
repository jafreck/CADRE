import { afterEach, describe, expect, it } from 'vitest';
import { chmod, link, mkdir, mkdtemp, readFile, realpath, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  assertCanonicalRealDir,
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
  it('computes deterministic cache seed keys and rejects unsafe lockfile paths', async () => {
    const dir = await makeTempDir();
    await writeFile(join(dir, 'package-lock.json'), '{"lockfileVersion":3}');
    const hashes = await hashLockfiles(dir, ['package-lock.json', 'missing.lock']);
    expect(Object.keys(hashes)).toEqual(['package-lock.json']);

    await expect(hashLockfiles(dir, ['../escape.lock'])).rejects.toThrow(/escapes root/);
    await expect(hashLockfiles(dir, ['/abs/path.lock'])).rejects.toThrow(/relative within root/);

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

  it('promotes, overwrites, seeds, strips nested paths, and validates segment & root security', async () => {
    const dir = await makeTempDir();
    const src = join(dir, 'src');
    const dest = join(dir, 'dest');
    const cacheDir = join(dir, 'cache');
    await mkdir(join(src, 'sub'), { recursive: true });
    await mkdir(dest, { recursive: true });
    await writeFile(join(src, 'artifact.txt'), 'compiled-v1');
    await writeFile(join(src, 'sub', 'tmp.lock'), 'strip-me');
    await writeFile(join(src, 'run.sh'), '#!/bin/sh\n');
    await chmod(join(src, 'run.sh'), 0o755);

    const cache = new CowSeedCache(cacheDir);

    // Invalid namespace / key segments are rejected
    for (const bad of ['', '.', '..', 'a/b', 'a\\b', 'bad\0seg']) {
      expect(() => cache.getSeedPath(bad, 'k')).toThrow(/Invalid namespace/);
      expect(() => cache.getSeedPath('ns', bad)).toThrow(/Invalid key/);
    }

    // Empty or nonexistent source returns false
    const emptySrc = join(dir, 'empty');
    await mkdir(emptySrc, { recursive: true });
    expect(await cache.promoteFrom('build', 'k-empty', emptySrc)).toBe(false);
    expect(await cache.promoteFrom('build', 'k-missing', join(dir, 'nope'))).toBe(false);
    expect(await cache.hasSeed('build', 'key1')).toBe(false);

    // Promote v1 with nested stripPaths + missing stripPath ignored
    expect(await cache.promoteFrom('build', 'key1', src, {
      stripPaths: ['sub/tmp.lock', 'nonexistent/file'],
      cloneOptions: { fallbackToCopy: true },
    })).toBe(true);
    expect(await cache.hasSeed('build', 'key1')).toBe(true);

    // Overwrite existing seed (exercises atomic oldDir swap & cleanup)
    await writeFile(join(src, 'artifact.txt'), 'compiled-v2');
    expect(await cache.promoteFrom('build', 'key1', src, {
      stripPaths: ['sub/tmp.lock'],
      cloneOptions: { fallbackToCopy: true },
    })).toBe(true);

    // Seed to destination and verify v2 + stripPaths
    await writeFile(join(dest, 'preexisting.txt'), 'keep');
    expect(await cache.seedTo('build', 'key1', dest, {
      cloneOptions: { fallbackToCopy: true },
    })).toBe(true);
    expect(await readFile(join(dest, 'artifact.txt'), 'utf8')).toBe('compiled-v2');
    expect(await readFile(join(dest, 'preexisting.txt'), 'utf8')).toBe('keep');
    await expect(readFile(join(dest, 'sub', 'tmp.lock'), 'utf8')).rejects.toThrow();

    // Seeding with escaping stripPath throws and rolls back newly created children while keeping preexisting.txt
    const dest2 = join(dir, 'dest2');
    await mkdir(dest2, { recursive: true });
    await writeFile(join(dest2, 'preexisting.txt'), 'keep');
    await expect(
      cache.seedTo('build', 'key1', dest2, {
        stripPaths: ['../escape'],
        cloneOptions: { fallbackToCopy: true },
      }),
    ).rejects.toThrow(/escapes root/);
    expect(await readFile(join(dest2, 'preexisting.txt'), 'utf8')).toBe('keep');
    await expect(readFile(join(dest2, 'artifact.txt'), 'utf8')).rejects.toThrow();

    // Missing seed or non-directory dest returns false
    expect(await cache.seedTo('build', 'missing', dest2)).toBe(false);
    expect(await cache.seedTo('build', 'key1', join(dir, 'nope'))).toBe(false);

    await cache.removeSeed('build', 'key1');
    expect(await cache.hasSeed('build', 'key1')).toBe(false);
  });

  it('rejects symlinks, hardlinks, non-directories, and restores read-only trees', async () => {
    const dir = await makeTempDir();
    const regularFile = join(dir, 'file.txt');
    await writeFile(regularFile, 'hi');

    expect(await cloneDirCow(join(dir, 'missing'), join(dir, 'out'))).toBe(false);
    expect(await cloneDirCow(regularFile, join(dir, 'out'))).toBe(false);
    expect(await assertCanonicalRealDir(dir)).toBe(true);
    expect(await assertCanonicalRealDir(regularFile)).toBe(false);
    expect(await assertCanonicalRealDir(join(dir, 'missing'))).toBe(false);
    expect(await sanitizeClonedSeedTree(regularFile)).toBe(false);
    expect(await hasDisallowedSeedEntries(regularFile)).toBe(true);
    expect(await hasDisallowedSeedEntries(join(dir, 'missing'))).toBe(true);

    if (process.platform !== 'win32') {
      // Symlink rejected
      const symDir = join(dir, 'sym-dir');
      await mkdir(symDir, { recursive: true });
      await symlink(regularFile, join(symDir, 'link'));
      expect(await sanitizeClonedSeedTree(symDir)).toBe(false);
      expect(await hasDisallowedSeedEntries(symDir)).toBe(true);

      // Hardlink (nlink > 1) rejected
      const hlDir = join(dir, 'hl-dir');
      await mkdir(hlDir, { recursive: true });
      await writeFile(join(hlDir, 'a.txt'), 'x');
      await link(join(hlDir, 'a.txt'), join(hlDir, 'b.txt'));
      expect(await sanitizeClonedSeedTree(hlDir)).toBe(false);
      expect(await hasDisallowedSeedEntries(hlDir)).toBe(true);

      // makeTreeRemovable on a single read-only file, symlink, and nested read-only tree
      const roFile = join(dir, 'ro-single.txt');
      await writeFile(roFile, 'locked');
      await chmod(roFile, 0o444);
      await makeTreeRemovable(roFile);
      await writeFile(roFile, 'unlocked');

      const roTree = join(dir, 'ro-tree');
      await mkdir(join(roTree, 'inner'), { recursive: true });
      await writeFile(join(roTree, 'inner', 'f.txt'), 'x');
      await chmod(join(roTree, 'inner', 'f.txt'), 0o444);
      await chmod(join(roTree, 'inner'), 0o555);
      await makeTreeRemovable(roTree);
      await rm(roTree, { recursive: true, force: true });
    }
  });
});
