/**
 * Copy-on-Write (CoW) filesystem primitives and atomic seed cache.
 *
 * @module workspace/cow
 */

import * as childProcess from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import {
  chmod,
  cp,
  lstat,
  mkdir,
  readdir,
  readFile,
  realpath,
  rename,
  rm,
  stat,
} from 'node:fs/promises';
import { dirname, isAbsolute, join, relative, resolve, sep } from 'node:path';
import { promisify } from 'node:util';
import { createMutex, type SerialRunner } from './mutex.js';

function execFileAsync(
  file: string,
  args: readonly string[],
  options: childProcess.ExecFileOptionsWithStringEncoding | childProcess.ExecFileOptions,
): Promise<{ stdout: string; stderr: string }> {
  return promisify(childProcess.execFile)(file, args, options) as Promise<{
    stdout: string;
    stderr: string;
  }>;
}

const DEFAULT_CLONE_TIMEOUT_MS = 30_000;

export interface CloneDirCowOptions {
  readonly timeoutMs?: number;
  readonly linuxReflink?: 'auto' | 'always';
  readonly fallbackToCopy?: boolean;
}

export interface CacheKeyInput {
  readonly toolchainVersion: string;
  readonly lockfileHashes: Readonly<Record<string, string>>;
  readonly buildProfile: string;
}

export interface CowSeedPromoteOptions {
  readonly stripPaths?: readonly string[];
  readonly skipSanitize?: boolean;
  readonly cloneOptions?: CloneDirCowOptions;
}

export interface CowSeedApplyOptions {
  readonly stripPaths?: readonly string[];
  readonly skipValidation?: boolean;
  readonly cloneOptions?: CloneDirCowOptions;
}

function isErrnoException(err: unknown): err is NodeJS.ErrnoException {
  return err instanceof Error && 'code' in err;
}

async function pathExistsLstat(targetPath: string): Promise<boolean> {
  try {
    await lstat(targetPath);
    return true;
  } catch {
    return false;
  }
}

async function removeTree(targetPath: string): Promise<void> {
  await makeTreeRemovable(targetPath);
  await rm(targetPath, { recursive: true, force: true }).catch(() => {});
}

function validatePathSegment(segment: string, label: string): void {
  if (
    segment.length === 0
    || segment === '.'
    || segment === '..'
    || segment.includes('..')
    || segment.includes('/')
    || segment.includes('\\')
    || segment.includes('\0')
  ) {
    throw new Error(`Invalid ${label} segment: ${JSON.stringify(segment)}`);
  }
}

function assertRelativeWithinRoot(rootDir: string, relPath: string, label: string): string {
  if (relPath.length === 0 || relPath.includes('\0') || isAbsolute(relPath)) {
    throw new Error(`Invalid ${label} path (must be relative within root): ${JSON.stringify(relPath)}`);
  }
  const candidate = resolve(rootDir, relPath);
  const rel = relative(rootDir, candidate);
  if (rel.length === 0 || rel === '.' || rel.startsWith('..') || isAbsolute(rel)) {
    throw new Error(`Invalid ${label} path (escapes root): ${JSON.stringify(relPath)}`);
  }
  return candidate;
}

async function stripConfinedPaths(rootDir: string, stripPaths?: readonly string[]): Promise<void> {
  if (!stripPaths || stripPaths.length === 0) return;
  const realRoot = await realpath(rootDir);
  for (const relPath of stripPaths) {
    const candidate = assertRelativeWithinRoot(realRoot, relPath, 'stripPath');
    const rel = relative(realRoot, candidate);
    const parts = rel.split(sep);

    let current = realRoot;
    let skipEntry = false;
    for (let i = 0; i < parts.length - 1; i++) {
      current = join(current, parts[i]!);
      try {
        const info = await lstat(current);
        if (info.isSymbolicLink() || !info.isDirectory()) {
          throw new Error(`stripPath traverses non-directory or symlink ancestor: ${JSON.stringify(relPath)}`);
        }
      } catch (err) {
        if (isErrnoException(err) && (err.code === 'ENOENT' || err.code === 'ENOTDIR')) {
          skipEntry = true;
          break;
        }
        throw err;
      }
    }
    if (skipEntry) continue;

    try {
      const targetInfo = await lstat(candidate);
      if (!targetInfo.isSymbolicLink() && targetInfo.isDirectory()) {
        await makeTreeRemovable(candidate);
      }
      await rm(candidate, { recursive: true, force: true });
    } catch (err) {
      if (isErrnoException(err) && (err.code === 'ENOENT' || err.code === 'ENOTDIR')) continue;
      throw err;
    }
  }
}

async function cleanCreatedChildren(
  destDir: string,
  preExistingEntries: ReadonlySet<string>,
): Promise<void> {
  const currentEntries = await readdir(destDir).catch(() => [] as string[]);
  for (const entry of currentEntries) {
    if (preExistingEntries.has(entry)) continue;
    await removeTree(join(destDir, entry));
  }
}

export async function cloneDirCow(
  src: string,
  dest: string,
  options?: CloneDirCowOptions,
): Promise<boolean> {
  const timeoutMs = options?.timeoutMs ?? DEFAULT_CLONE_TIMEOUT_MS;
  const linuxReflink = options?.linuxReflink ?? 'auto';
  const fallbackToCopy = options?.fallbackToCopy ?? false;

  const resolvedSrc = resolve(src);
  const resolvedDest = resolve(dest);

  try {
    if (!(await stat(resolvedSrc)).isDirectory()) return false;
  } catch {
    return false;
  }

  let createdDest = false;
  if (!(await pathExistsLstat(resolvedDest))) {
    try {
      await mkdir(resolvedDest, { recursive: true });
      createdDest = true;
    } catch {
      return false;
    }
  }

  const srcWithDot = resolvedSrc.endsWith(sep) ? `${resolvedSrc}.` : `${resolvedSrc}${sep}.`;
  let osCloneSucceeded = false;

  if (process.platform === 'darwin') {
    try {
      await execFileAsync('/bin/cp', ['-cRP', srcWithDot, resolvedDest], { timeout: timeoutMs });
      osCloneSucceeded = true;
    } catch {
      osCloneSucceeded = false;
    }
  } else if (process.platform === 'linux') {
    try {
      await execFileAsync(
        '/bin/cp',
        [`--reflink=${linuxReflink}`, '-RP', '--preserve=timestamps', srcWithDot, resolvedDest],
        { timeout: timeoutMs },
      );
      osCloneSucceeded = true;
    } catch {
      osCloneSucceeded = false;
    }
  }

  if (osCloneSucceeded) return true;

  if (fallbackToCopy) {
    try {
      await cp(resolvedSrc, resolvedDest, { recursive: true, preserveTimestamps: true });
      return true;
    } catch {
      // Fall through to cleanup
    }
  }

  if (createdDest) await removeTree(resolvedDest);
  return false;
}

export async function sanitizeClonedSeedTree(root: string): Promise<boolean> {
  try {
    const rootInfo = await lstat(root);
    if (rootInfo.isSymbolicLink() || !rootInfo.isDirectory()) return false;
    if ((rootInfo.mode & 0o7000) !== 0) return false;
    await chmod(root, 0o700);

    const dirStack: string[] = [root];
    while (dirStack.length > 0) {
      const currentDir = dirStack.pop()!;
      for (const entry of await readdir(currentDir)) {
        const entryPath = join(currentDir, entry);
        const info = await lstat(entryPath);
        if (info.isSymbolicLink() || (info.mode & 0o7000) !== 0) return false;
        if (info.isDirectory()) {
          await chmod(entryPath, 0o700);
          dirStack.push(entryPath);
        } else if (info.isFile()) {
          if (info.nlink > 1) return false;
          await chmod(entryPath, (info.mode & 0o100) !== 0 ? 0o700 : 0o600);
        } else {
          return false;
        }
      }
    }
    return true;
  } catch {
    return false;
  }
}

export async function hasDisallowedSeedEntries(root: string): Promise<boolean> {
  const checkPosixDirMode = process.platform !== 'win32';
  try {
    const rootInfo = await lstat(root);
    if (rootInfo.isSymbolicLink() || !rootInfo.isDirectory()) return true;
    if ((rootInfo.mode & 0o7000) !== 0 || (checkPosixDirMode && (rootInfo.mode & 0o700) !== 0o700)) return true;

    const dirStack: string[] = [root];
    while (dirStack.length > 0) {
      const currentDir = dirStack.pop()!;
      for (const entry of await readdir(currentDir)) {
        const entryPath = join(currentDir, entry);
        const info = await lstat(entryPath);
        if (info.isSymbolicLink() || (info.mode & 0o7000) !== 0) return true;
        if (info.isDirectory()) {
          if (checkPosixDirMode && (info.mode & 0o700) !== 0o700) return true;
          dirStack.push(entryPath);
        } else if (info.isFile()) {
          if (info.nlink > 1) return true;
        } else {
          return true;
        }
      }
    }
    return false;
  } catch {
    return true;
  }
}

export async function makeTreeRemovable(root: string): Promise<void> {
  let rootInfo;
  try {
    rootInfo = await lstat(root);
  } catch {
    return;
  }
  if (rootInfo.isSymbolicLink()) return;
  if (!rootInfo.isDirectory()) {
    if (rootInfo.isFile() && (rootInfo.mode & 0o200) === 0) {
      await chmod(root, rootInfo.mode | 0o200).catch(() => {});
    }
    return;
  }

  const dirStack: string[] = [root];
  while (dirStack.length > 0) {
    const currentDir = dirStack.pop()!;
    await chmod(currentDir, 0o700).catch(() => {});
    for (const entry of await readdir(currentDir).catch(() => [] as string[])) {
      const entryPath = join(currentDir, entry);
      try {
        const info = await lstat(entryPath);
        if (info.isSymbolicLink()) continue;
        if (info.isDirectory()) dirStack.push(entryPath);
        else if (info.isFile() && (info.mode & 0o200) === 0) {
          await chmod(entryPath, info.mode | 0o200).catch(() => {});
        }
      } catch {
        // Ignore vanished entries
      }
    }
  }
}

export async function assertCanonicalRealDir(dir: string): Promise<boolean> {
  try {
    const info = await lstat(dir);
    if (info.isSymbolicLink() || !info.isDirectory()) return false;
    return (await realpath(dir)) === dir;
  } catch {
    return false;
  }
}

export function computeCacheSeedKey(input: CacheKeyInput): string {
  const sortedLockfileHashes: Record<string, string> = {};
  for (const key of Object.keys(input.lockfileHashes).sort()) {
    sortedLockfileHashes[key] = input.lockfileHashes[key]!;
  }
  const payload = JSON.stringify({
    toolchainVersion: input.toolchainVersion,
    lockfileHashes: sortedLockfileHashes,
    buildProfile: input.buildProfile,
  });
  return createHash('sha256').update(payload).digest('hex');
}

export async function hashLockfiles(
  worktreeDir: string,
  lockfiles: readonly string[],
): Promise<Record<string, string>> {
  const baseDir = resolve(worktreeDir);
  const result: Record<string, string> = {};
  for (const relPath of lockfiles) {
    const fullPath = assertRelativeWithinRoot(baseDir, relPath, 'lockfile');
    try {
      const content = await readFile(fullPath);
      result[relPath] = createHash('sha256').update(content).digest('hex');
    } catch (err) {
      if (isErrnoException(err) && (err.code === 'ENOENT' || err.code === 'ENOTDIR')) continue;
      throw err;
    }
  }
  return result;
}

export class CowSeedCache {
  readonly rootDir: string;
  private readonly locks = new Map<string, SerialRunner>();

  constructor(rootDir: string) {
    this.rootDir = resolve(rootDir);
  }

  private getLock(namespace: string, key: string): SerialRunner {
    const lockKey = `${namespace}\0${key}`;
    let runner = this.locks.get(lockKey);
    if (!runner) {
      runner = createMutex();
      this.locks.set(lockKey, runner);
    }
    return runner;
  }

  getSeedPath(namespace: string, key: string): string {
    validatePathSegment(namespace, 'namespace');
    validatePathSegment(key, 'key');
    const seedPath = resolve(this.rootDir, namespace, key);
    const rel = relative(this.rootDir, seedPath);
    if (rel.length === 0 || rel.startsWith('..') || isAbsolute(rel)) {
      throw new Error(`Seed path escapes cache root: ${namespace}/${key}`);
    }
    return seedPath;
  }

  async hasSeed(namespace: string, key: string): Promise<boolean> {
    const seedPath = this.getSeedPath(namespace, key);
    if (!(await assertCanonicalRealDir(seedPath))) return false;
    try {
      return (await readdir(seedPath)).length > 0;
    } catch {
      return false;
    }
  }

  async promoteFrom(
    namespace: string,
    key: string,
    sourceDir: string,
    options?: CowSeedPromoteOptions,
  ): Promise<boolean> {
    const seedPath = this.getSeedPath(namespace, key);
    return this.getLock(namespace, key)(async () => {
      const resolvedSource = resolve(sourceDir);
      if (!(await assertCanonicalRealDir(resolvedSource))) return false;
      if ((await readdir(resolvedSource).catch(() => [] as string[])).length === 0) return false;

      const namespaceDir = dirname(seedPath);
      await mkdir(namespaceDir, { recursive: true });
      if (!(await assertCanonicalRealDir(namespaceDir))) return false;

      const tmpDir = join(namespaceDir, `${key}.tmp-${randomUUID()}`);
      let tmpPromoted = false;
      try {
        await mkdir(tmpDir, { recursive: true });
        if (!(await cloneDirCow(resolvedSource, tmpDir, options?.cloneOptions))) return false;
        if (options?.skipSanitize !== true && !(await sanitizeClonedSeedTree(tmpDir))) return false;
        await stripConfinedPaths(tmpDir, options?.stripPaths);

        let oldDir: string | null = null;
        if (await pathExistsLstat(seedPath)) {
          oldDir = join(namespaceDir, `${key}.old-${randomUUID()}`);
          await rename(seedPath, oldDir);
        }
        try {
          await rename(tmpDir, seedPath);
          tmpPromoted = true;
        } catch {
          if (oldDir) await rename(oldDir, seedPath).catch(() => {});
          return false;
        }
        if (oldDir) await removeTree(oldDir);
        return true;
      } finally {
        if (!tmpPromoted) await removeTree(tmpDir);
      }
    });
  }

  async seedTo(
    namespace: string,
    key: string,
    destDir: string,
    options?: CowSeedApplyOptions,
  ): Promise<boolean> {
    const seedPath = this.getSeedPath(namespace, key);
    return this.getLock(namespace, key)(async () => {
      const resolvedDest = resolve(destDir);
      if (!(await assertCanonicalRealDir(seedPath)) || !(await assertCanonicalRealDir(resolvedDest))) return false;
      if ((await readdir(seedPath).catch(() => [] as string[])).length === 0) return false;
      if (options?.skipValidation !== true && (await hasDisallowedSeedEntries(seedPath))) return false;

      const preExistingEntries = new Set(await readdir(resolvedDest));
      if (!(await cloneDirCow(seedPath, resolvedDest, options?.cloneOptions))) {
        await cleanCreatedChildren(resolvedDest, preExistingEntries);
        return false;
      }
      try {
        await stripConfinedPaths(resolvedDest, options?.stripPaths);
      } catch (err) {
        await cleanCreatedChildren(resolvedDest, preExistingEntries);
        throw err;
      }
      return true;
    });
  }

  async removeSeed(namespace: string, key: string): Promise<void> {
    const seedPath = this.getSeedPath(namespace, key);
    return this.getLock(namespace, key)(async () => {
      await makeTreeRemovable(seedPath);
      await rm(seedPath, { recursive: true, force: true });
    });
  }
}
