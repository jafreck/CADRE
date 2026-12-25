import { createHash, randomUUID } from 'node:crypto';
import {
  chmod,
  link,
  lstat,
  mkdir,
  readdir,
  readFile,
  rm,
  stat,
  symlink,
  writeFile,
} from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { afterAll, afterEach, describe, expect, it } from 'vitest';
import {
  CowSeedCache,
  cloneDirCow,
  computeCacheSeedKey,
  hashLockfiles,
  makeTreeRemovable,
  sanitizeClonedSeedTree,
} from '@cadre-dev/framework/workspace';
import {
  assertCanonicalRealDir,
  hasDisallowedSeedEntries,
} from '../../src/util/cow.js';

const SCRATCH_ROOT = resolve(process.cwd(), '.cadre', 'cow-fs-tests');
const createdDirs: string[] = [];

async function makeTempDir(label: string): Promise<string> {
  const dir = join(SCRATCH_ROOT, `${label}-${randomUUID().slice(0, 8)}`);
  await mkdir(dir, { recursive: true });
  createdDirs.push(dir);
  return dir;
}

afterEach(async () => {
  while (createdDirs.length > 0) {
    const dir = createdDirs.pop()!;
    await makeTreeRemovable(dir).catch(() => undefined);
    await rm(dir, { recursive: true, force: true }).catch(() => undefined);
  }
});

afterAll(async () => {
  await makeTreeRemovable(SCRATCH_ROOT).catch(() => undefined);
  await rm(SCRATCH_ROOT, { recursive: true, force: true }).catch(() => undefined);
});

describe.skipIf(process.platform === 'win32')('cloneDirCow', () => {
  it('clones a directory tree with dotfiles and isolates mutations between source and clone', async () => {
    const root = await makeTempDir('clone-basic');
    const src = join(root, 'src');
    const dest = join(root, 'dest');

    await mkdir(join(src, 'nested', 'deep'), { recursive: true });
    await writeFile(join(src, '.hidden'), 'dot-content');
    await writeFile(join(src, 'root.txt'), 'original-root');
    await writeFile(join(src, 'nested', 'deep', 'leaf.txt'), 'original-leaf');

    const ok = await cloneDirCow(src, dest);
    expect(ok).toBe(true);

    expect(await readFile(join(dest, '.hidden'), 'utf-8')).toBe('dot-content');
    expect(await readFile(join(dest, 'root.txt'), 'utf-8')).toBe('original-root');
    expect(await readFile(join(dest, 'nested', 'deep', 'leaf.txt'), 'utf-8')).toBe('original-leaf');

    // Mutate clone and verify source is untouched (CoW isolation).
    await writeFile(join(dest, 'root.txt'), 'mutated-dest');
    await writeFile(join(dest, 'nested', 'deep', 'leaf.txt'), 'mutated-leaf');
    expect(await readFile(join(src, 'root.txt'), 'utf-8')).toBe('original-root');
    expect(await readFile(join(src, 'nested', 'deep', 'leaf.txt'), 'utf-8')).toBe('original-leaf');

    // Mutate source and verify clone is untouched.
    await writeFile(join(src, '.hidden'), 'mutated-src-dot');
    expect(await readFile(join(dest, '.hidden'), 'utf-8')).toBe('dot-content');
  });

  it('clones into an existing empty destination without nesting basename(src)', async () => {
    const root = await makeTempDir('clone-existing-dest');
    const src = join(root, 'src');
    const dest = join(root, 'dest');
    await mkdir(src, { recursive: true });
    await mkdir(dest, { recursive: true });
    await writeFile(join(src, 'item.txt'), 'hello');

    expect(await cloneDirCow(src, dest)).toBe(true);
    expect(await readdir(dest)).toEqual(['item.txt']);
    expect(await readFile(join(dest, 'item.txt'), 'utf-8')).toBe('hello');
  });

  it('returns false for non-existent source or regular file source without creating dest', async () => {
    const root = await makeTempDir('clone-invalid');
    const missingSrc = join(root, 'does-not-exist');
    const destA = join(root, 'dest-a');

    expect(await cloneDirCow(missingSrc, destA)).toBe(false);
    await expect(lstat(destA)).rejects.toThrow();

    expect(await cloneDirCow(missingSrc, destA, { fallbackToCopy: true })).toBe(false);
    await expect(lstat(destA)).rejects.toThrow();

    const fileSrc = join(root, 'regular-file.txt');
    const destB = join(root, 'dest-b');
    await writeFile(fileSrc, 'not-a-dir');
    expect(await cloneDirCow(fileSrc, destB, { fallbackToCopy: true })).toBe(false);
    await expect(lstat(destB)).rejects.toThrow();
  });
});

describe.skipIf(process.platform === 'win32')('sanitizeClonedSeedTree & hasDisallowedSeedEntries', () => {
  it('normalizes read-only directories and file modes top-down', async () => {
    const root = await makeTempDir('sanitize-modes');
    const tree = join(root, 'tree');
    const subDir = join(tree, 'readonly-sub');
    const plainFile = join(subDir, 'data.txt');
    const execFile = join(subDir, 'run.sh');

    await mkdir(subDir, { recursive: true });
    await writeFile(plainFile, 'hello');
    await writeFile(execFile, '#!/bin/sh\necho hi\n');
    await chmod(plainFile, 0o444);
    await chmod(execFile, 0o555);
    await chmod(subDir, 0o500);

    // Before sanitization, the 0o500 dir is flagged as disallowed.
    expect(await hasDisallowedSeedEntries(tree)).toBe(true);

    expect(await sanitizeClonedSeedTree(tree)).toBe(true);
    expect(await hasDisallowedSeedEntries(tree)).toBe(false);

    expect((await stat(tree)).mode & 0o777).toBe(0o700);
    expect((await stat(subDir)).mode & 0o777).toBe(0o700);
    expect((await stat(plainFile)).mode & 0o777).toBe(0o600);
    expect((await stat(execFile)).mode & 0o777).toBe(0o700);
  });

  it('rejects symlinks in both sanitizeClonedSeedTree and hasDisallowedSeedEntries', async () => {
    const root = await makeTempDir('sanitize-symlink');
    const tree = join(root, 'tree');
    await mkdir(tree, { recursive: true });
    await writeFile(join(tree, 'real.txt'), 'ok');
    await symlink(join(tree, 'real.txt'), join(tree, 'link.txt'));

    expect(await hasDisallowedSeedEntries(tree)).toBe(true);
    expect(await sanitizeClonedSeedTree(tree)).toBe(false);
  });

  it('rejects hard links (nlink > 1) in both sanitizeClonedSeedTree and hasDisallowedSeedEntries', async () => {
    const root = await makeTempDir('sanitize-hardlink');
    const tree = join(root, 'tree');
    await mkdir(tree, { recursive: true });
    const fileA = join(tree, 'a.txt');
    const fileB = join(tree, 'b.txt');
    await writeFile(fileA, 'shared-inode');
    await link(fileA, fileB);

    expect((await lstat(fileA)).nlink).toBeGreaterThan(1);
    expect(await hasDisallowedSeedEntries(tree)).toBe(true);
    expect(await sanitizeClonedSeedTree(tree)).toBe(false);
  });

  it('rejects special permission bits (sticky/setgid)', async () => {
    const root = await makeTempDir('sanitize-special-bits');
    const tree = join(root, 'tree');
    const stickyDir = join(tree, 'sticky');
    await mkdir(stickyDir, { recursive: true });
    await chmod(stickyDir, 0o1700);

    expect(await hasDisallowedSeedEntries(tree)).toBe(true);
    expect(await sanitizeClonedSeedTree(tree)).toBe(false);
  });

  it('rejects non-directory or missing root', async () => {
    const root = await makeTempDir('sanitize-root-invalid');
    const regularFile = join(root, 'file.txt');
    await writeFile(regularFile, 'x');

    expect(await sanitizeClonedSeedTree(regularFile)).toBe(false);
    expect(await hasDisallowedSeedEntries(regularFile)).toBe(true);
    expect(await sanitizeClonedSeedTree(join(root, 'missing'))).toBe(false);
    expect(await hasDisallowedSeedEntries(join(root, 'missing'))).toBe(true);
  });
});

describe.skipIf(process.platform === 'win32')('makeTreeRemovable', () => {
  it('makes a nested 0o500 read-only directory tree cleanly deletable without following symlinks', async () => {
    const root = await makeTempDir('removable');
    const target = join(root, 'locked');
    const deep = join(target, 'a', 'b');
    const externalDir = join(root, 'external');

    await mkdir(deep, { recursive: true });
    await mkdir(externalDir, { recursive: true });
    await writeFile(join(deep, 'readonly.txt'), 'secret');
    await chmod(join(deep, 'readonly.txt'), 0o400);
    await symlink(externalDir, join(target, 'ext-link'));

    // Lock external dir to verify symlink is NOT followed, then lock nested target dirs bottom-up.
    await chmod(externalDir, 0o500);
    await chmod(deep, 0o500);
    await chmod(join(target, 'a'), 0o500);
    await chmod(target, 0o500);

    await makeTreeRemovable(target);

    // External dir through symlink must remain untouched (0o500).
    expect((await stat(externalDir)).mode & 0o777).toBe(0o500);

    // Target tree must now be cleanly removable.
    await rm(target, { recursive: true, force: true });
    await expect(lstat(target)).rejects.toThrow();

    // Non-existent path is a safe no-op.
    await expect(makeTreeRemovable(join(root, 'no-such-dir'))).resolves.toBeUndefined();
  });
});

describe('assertCanonicalRealDir', () => {
  it('accepts canonical real directories and rejects symlinks, files, and missing paths', async () => {
    const root = await makeTempDir('canonical');
    const realDir = join(root, 'real');
    const nestedReal = join(realDir, 'child');
    const linkDir = join(root, 'link-dir');
    const filePath = join(root, 'file.txt');

    await mkdir(nestedReal, { recursive: true });
    await symlink(realDir, linkDir);
    await writeFile(filePath, 'content');

    expect(await assertCanonicalRealDir(realDir)).toBe(true);
    expect(await assertCanonicalRealDir(nestedReal)).toBe(true);
    expect(await assertCanonicalRealDir(linkDir)).toBe(false);
    expect(await assertCanonicalRealDir(join(linkDir, 'child'))).toBe(false);
    expect(await assertCanonicalRealDir(filePath)).toBe(false);
    expect(await assertCanonicalRealDir(join(root, 'missing'))).toBe(false);
  });
});

describe('computeCacheSeedKey & hashLockfiles', () => {
  it('computes a deterministic SHA-256 hex digest independent of lockfile key order', () => {
    const keyA = computeCacheSeedKey({
      toolchainVersion: 'rustc 1.84.0',
      lockfileHashes: {
        'Cargo.lock': 'aaa111',
        'package-lock.json': 'bbb222',
        'nested/Cargo.lock': 'ccc333',
      },
      buildProfile: 'debug',
    });

    const keyB = computeCacheSeedKey({
      toolchainVersion: 'rustc 1.84.0',
      lockfileHashes: {
        'nested/Cargo.lock': 'ccc333',
        'Cargo.lock': 'aaa111',
        'package-lock.json': 'bbb222',
      },
      buildProfile: 'debug',
    });

    const keyDifferentProfile = computeCacheSeedKey({
      toolchainVersion: 'rustc 1.84.0',
      lockfileHashes: {
        'Cargo.lock': 'aaa111',
        'package-lock.json': 'bbb222',
        'nested/Cargo.lock': 'ccc333',
      },
      buildProfile: 'release',
    });

    expect(keyA).toMatch(/^[0-9a-f]{64}$/);
    expect(keyA).toBe(keyB);
    expect(keyA).not.toBe(keyDifferentProfile);
  });

  it('hashes existing lockfiles relative to worktreeDir, omits missing files, and rejects traversal', async () => {
    const root = await makeTempDir('hash-lockfiles');
    await mkdir(join(root, 'sub'), { recursive: true });
    await writeFile(join(root, 'Cargo.lock'), 'cargo-lock-v1');
    await writeFile(join(root, 'sub', 'package-lock.json'), 'npm-lock-v2');

    const hashes = await hashLockfiles(root, [
      'Cargo.lock',
      'missing.lock',
      'sub/package-lock.json',
      'no-dir/yarn.lock',
    ]);

    expect(hashes).toEqual({
      'Cargo.lock': createHash('sha256').update('cargo-lock-v1').digest('hex'),
      'sub/package-lock.json': createHash('sha256').update('npm-lock-v2').digest('hex'),
    });

    await expect(hashLockfiles(root, ['../escape.lock'])).rejects.toThrow();
  });
});

describe.skipIf(process.platform === 'win32')('CowSeedCache', () => {
  it('promotes, checks, seeds, strips paths, isolates mutations, and removes seeds', async () => {
    const root = await makeTempDir('seed-cache-lifecycle');
    const cache = new CowSeedCache(join(root, 'cache'));
    const sourceDir = join(root, 'source');
    const destDir = join(root, 'dest');

    await mkdir(join(sourceDir, 'debug'), { recursive: true });
    await mkdir(destDir, { recursive: true });
    await writeFile(join(sourceDir, '.cargo-lock'), 'lock');
    await writeFile(join(sourceDir, 'debug', 'artifact.rlib'), 'rlib-bytes');
    await writeFile(join(sourceDir, 'debug', 'temp.stamp'), 'stamp');

    expect(cache.rootDir).toBe(resolve(root, 'cache'));
    expect(await cache.hasSeed('cargo-target', 'key-1')).toBe(false);

    const promoted = await cache.promoteFrom('cargo-target', 'key-1', sourceDir, {
      stripPaths: ['.cargo-lock'],
    });
    expect(promoted).toBe(true);
    expect(await cache.hasSeed('cargo-target', 'key-1')).toBe(true);

    // Stripped path removed from seed, but source still has it.
    const seedPath = cache.getSeedPath('cargo-target', 'key-1');
    await expect(lstat(join(seedPath, '.cargo-lock'))).rejects.toThrow();
    expect(await readFile(join(sourceDir, '.cargo-lock'), 'utf-8')).toBe('lock');

    // Seed into destination while stripping another path only in destination.
    const seeded = await cache.seedTo('cargo-target', 'key-1', destDir, {
      stripPaths: ['debug/temp.stamp'],
    });
    expect(seeded).toBe(true);

    expect(await readFile(join(destDir, 'debug', 'artifact.rlib'), 'utf-8')).toBe('rlib-bytes');
    await expect(lstat(join(destDir, 'debug', 'temp.stamp'))).rejects.toThrow();
    expect(await readFile(join(seedPath, 'debug', 'temp.stamp'), 'utf-8')).toBe('stamp');

    // Verify full isolation between source, seed, and dest.
    await writeFile(join(sourceDir, 'debug', 'artifact.rlib'), 'source-v2');
    await writeFile(join(destDir, 'debug', 'artifact.rlib'), 'dest-mutated');
    expect(await readFile(join(seedPath, 'debug', 'artifact.rlib'), 'utf-8')).toBe('rlib-bytes');

    // Remove seed and verify cleanup.
    await cache.removeSeed('cargo-target', 'key-1');
    expect(await cache.hasSeed('cargo-target', 'key-1')).toBe(false);
    await expect(lstat(seedPath)).rejects.toThrow();
  });

  it('atomically replaces an existing seed without leaving temporary or old directories behind', async () => {
    const root = await makeTempDir('seed-cache-replace');
    const cache = new CowSeedCache(join(root, 'cache'));
    const sourceV1 = join(root, 'src-v1');
    const sourceV2 = join(root, 'src-v2');
    const dest = join(root, 'dest');

    await mkdir(sourceV1, { recursive: true });
    await mkdir(sourceV2, { recursive: true });
    await mkdir(dest, { recursive: true });
    await writeFile(join(sourceV1, 'version.txt'), 'v1');
    await writeFile(join(sourceV1, 'only-v1.txt'), 'old');
    await writeFile(join(sourceV2, 'version.txt'), 'v2');

    expect(await cache.promoteFrom('builds', 'main', sourceV1)).toBe(true);
    expect(await cache.promoteFrom('builds', 'main', sourceV2)).toBe(true);

    const namespaceEntries = await readdir(join(cache.rootDir, 'builds'));
    expect(namespaceEntries).toEqual(['main']);

    expect(await cache.seedTo('builds', 'main', dest)).toBe(true);
    expect(await readFile(join(dest, 'version.txt'), 'utf-8')).toBe('v2');
    await expect(lstat(join(dest, 'only-v1.txt'))).rejects.toThrow();
  });

  it('rejects path-traversal and unsafe segments in getSeedPath and stripPaths', async () => {
    const root = await makeTempDir('seed-cache-traversal');
    const cache = new CowSeedCache(join(root, 'cache'));

    expect(() => cache.getSeedPath('../escape', 'key')).toThrow();
    expect(() => cache.getSeedPath('ns', '../escape')).toThrow();
    expect(() => cache.getSeedPath('a/b', 'key')).toThrow();
    expect(() => cache.getSeedPath('ns', 'a\\b')).toThrow();
    expect(() => cache.getSeedPath('', 'key')).toThrow();
    expect(() => cache.getSeedPath('ns', '.')).toThrow();
    expect(() => cache.getSeedPath('ns', '..')).toThrow();

    await expect(cache.hasSeed('../escape', 'key')).rejects.toThrow();

    // Ensure stripPaths cannot delete files outside the seed directory.
    const sourceDir = join(root, 'src');
    await mkdir(sourceDir, { recursive: true });
    await writeFile(join(sourceDir, 'keep.txt'), 'keep');
    const sentinel = join(cache.rootDir, 'ns', 'sentinel.txt');
    await mkdir(join(cache.rootDir, 'ns'), { recursive: true });
    await writeFile(sentinel, 'do-not-delete');

    await expect(
      cache.promoteFrom('ns', 'k1', sourceDir, { stripPaths: ['../sentinel.txt'] }),
    ).rejects.toThrow();
    expect(await readFile(sentinel, 'utf-8')).toBe('do-not-delete');
    expect(await cache.hasSeed('ns', 'k1')).toBe(false);
  });

  it('enforces canonical dirs, non-empty checks, and sanitization defaults while supporting trusted skip options', async () => {
    const root = await makeTempDir('seed-cache-security');
    const cache = new CowSeedCache(join(root, 'cache'));
    const emptySource = join(root, 'empty');
    const symlinkSource = join(root, 'sym-source');
    const realWithSymlink = join(root, 'with-symlink');
    const dest = join(root, 'dest');

    await mkdir(emptySource, { recursive: true });
    await mkdir(realWithSymlink, { recursive: true });
    await mkdir(dest, { recursive: true });
    await writeFile(join(realWithSymlink, 'file.txt'), 'tracked');
    await symlink('file.txt', join(realWithSymlink, 'link.txt'));
    await symlink(realWithSymlink, symlinkSource);

    // Empty source rejected.
    expect(await cache.promoteFrom('ns', 'empty', emptySource)).toBe(false);

    // Symlinked sourceDir rejected.
    expect(await cache.promoteFrom('ns', 'sym-src', symlinkSource)).toBe(false);

    // Source containing symlink rejected by default sanitization, with no leftover tmp dirs.
    expect(await cache.promoteFrom('ns', 'unsanitized', realWithSymlink)).toBe(false);
    expect(await cache.hasSeed('ns', 'unsanitized')).toBe(false);
    expect(await readdir(join(cache.rootDir, 'ns'))).toEqual([]);

    // Trusted Git commit seed with skipSanitize: true succeeds.
    expect(
      await cache.promoteFrom('git', 'commit-abc', realWithSymlink, { skipSanitize: true }),
    ).toBe(true);

    // Default seedTo rejects the seed because it contains a symlink.
    expect(await cache.seedTo('git', 'commit-abc', dest)).toBe(false);

    // With skipValidation: true, seeding succeeds and preserves the tracked symlink.
    expect(await cache.seedTo('git', 'commit-abc', dest, { skipValidation: true })).toBe(true);
    expect((await lstat(join(dest, 'link.txt'))).isSymbolicLink()).toBe(true);

    // Symlinked destination directory is rejected.
    const symlinkDest = join(root, 'sym-dest');
    await symlink(dest, symlinkDest);
    expect(await cache.seedTo('git', 'commit-abc', symlinkDest, { skipValidation: true })).toBe(false);
  });

  it('promotes sources with read-only subtrees and removes read-only seeds cleanly', async () => {
    const root = await makeTempDir('seed-cache-readonly');
    const cache = new CowSeedCache(join(root, 'cache'));
    const source = join(root, 'ro-source');
    const roSub = join(source, 'mod');

    await mkdir(roSub, { recursive: true });
    await writeFile(join(roSub, 'pkg.go'), 'package mod\n');
    await chmod(join(roSub, 'pkg.go'), 0o444);
    await chmod(roSub, 0o500);

    expect(await cache.promoteFrom('go-mod', 'v1', source)).toBe(true);
    const seedPath = cache.getSeedPath('go-mod', 'v1');
    expect((await stat(join(seedPath, 'mod'))).mode & 0o777).toBe(0o700);
    expect((await stat(join(seedPath, 'mod', 'pkg.go'))).mode & 0o777).toBe(0o600);

    // Make seed read-only again and ensure removeSeed still deletes it cleanly.
    await chmod(join(seedPath, 'mod'), 0o500);
    await cache.removeSeed('go-mod', 'v1');
    expect(await cache.hasSeed('go-mod', 'v1')).toBe(false);
    await expect(lstat(seedPath)).rejects.toThrow();
  });

  it('serializes concurrent promoteFrom and seedTo operations on the same key', async () => {
    const root = await makeTempDir('seed-cache-concurrency');
    const cache = new CowSeedCache(join(root, 'cache'));
    const srcA = join(root, 'src-a');
    const srcB = join(root, 'src-b');
    const destA = join(root, 'dest-a');
    const destB = join(root, 'dest-b');

    await Promise.all([
      mkdir(srcA, { recursive: true }),
      mkdir(srcB, { recursive: true }),
      mkdir(destA, { recursive: true }),
      mkdir(destB, { recursive: true }),
    ]);
    await writeFile(join(srcA, 'marker.txt'), 'from-a');
    await writeFile(join(srcB, 'marker.txt'), 'from-b');

    const [pA, pB, sA, sB] = await Promise.all([
      cache.promoteFrom('concurrent', 'shared', srcA),
      cache.promoteFrom('concurrent', 'shared', srcB),
      cache.seedTo('concurrent', 'shared', destA),
      cache.seedTo('concurrent', 'shared', destB),
    ]);

    expect(pA).toBe(true);
    expect(pB).toBe(true);
    expect(sA).toBe(true);
    expect(sB).toBe(true);
    expect(await readFile(join(destA, 'marker.txt'), 'utf-8')).toBe('from-b');
    expect(await readFile(join(destB, 'marker.txt'), 'utf-8')).toBe('from-b');
  });
});
