/**
 * Copy-on-Write (CoW) filesystem primitives and atomic seed cache.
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
import pLimit, { type LimitFunction } from 'p-limit';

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
  /** Timeout in ms for the OS copy command (default: 30_000). */
  readonly timeoutMs?: number;
  /**
   * Linux reflink policy:
   * - `'auto'` (default): `--reflink=auto`
   * - `'always'`: `--reflink=always` (fails cleanly with `false` if FS lacks reflinks)
   */
  readonly linuxReflink?: 'auto' | 'always';
  /**
   * Optional allow-fallback-copy mode (default: false).
   * When false (default), returns `false` if OS CoW clone is unavailable or fails.
   */
  readonly fallbackToCopy?: boolean;
}

export interface CacheKeyInput {
  readonly toolchainVersion: string;
  readonly lockfileHashes: Readonly<Record<string, string>>;
  readonly buildProfile: string;
}

export interface CowSeedPromoteOptions {
  /** Relative paths stripped from the cloned seed before atomic publish (e.g. `.cargo-lock`). */
  readonly stripPaths?: readonly string[];
  /** Skip strict symlink/hardlink/mode sanitization (default: false — sanitize by default!).
   * Set to `true` only for trusted Git commit checkouts that may legitimately contain tracked symlinks. */
  readonly skipSanitize?: boolean;
  /** Optional clone options passed to `cloneDirCow`. */
  readonly cloneOptions?: CloneDirCowOptions;
}

export interface CowSeedApplyOptions {
  /** Relative paths stripped from destination after cloning. */
  readonly stripPaths?: readonly string[];
  /** Skip disallowed-entry check on seed dir (default: false; set true for trusted git commit seeds). */
  readonly skipValidation?: boolean;
  /** Optional clone options passed to `cloneDirCow`. */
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
    segment.length === 0 ||
    segment === '.' ||
    segment === '..' ||
    segment.includes('..') ||
    segment.includes('/') ||
    segment.includes('\\') ||
    segment.includes('\0')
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
  if (!stripPaths || stripPaths.length === 0) {
    return;
  }
  const realRoot = await realpath(rootDir);
  for (const relPath of stripPaths) {
    const candidate = assertRelativeWithinRoot(realRoot, relPath, 'stripPath');
    const rel = relative(realRoot, candidate);
    const parts = rel.split(sep);

    // Verify every intermediate ancestor is a real directory (never traverse a symlink).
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
    if (skipEntry) {
      continue;
    }

    try {
      const targetInfo = await lstat(candidate);
      if (!targetInfo.isSymbolicLink() && targetInfo.isDirectory()) {
        await makeTreeRemovable(candidate);
      }
      await rm(candidate, { recursive: true, force: true });
    } catch (err) {
      if (isErrnoException(err) && (err.code === 'ENOENT' || err.code === 'ENOTDIR')) {
        continue;
      }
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
    if (preExistingEntries.has(entry)) {
      continue;
    }
    await removeTree(join(destDir, entry));
  }
}

/**
 * Clone a directory tree using OS Copy-on-Write primitives (`cp -cRP` on macOS APFS,
 * `cp --reflink=<auto|always> -RP --preserve=timestamps` on Linux).
 * Returns `true` on success; on failure (or unsupported platform), falls back to
 * `fs/promises` `cp` only when `options.fallbackToCopy` is `true`, otherwise returns `false`.
 */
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
    const srcStat = await stat(resolvedSrc);
    if (!srcStat.isDirectory()) {
      return false;
    }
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

  // Trailing "/." copies directory contents into resolvedDest without nesting basename(src).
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

  if (osCloneSucceeded) {
    return true;
  }

  if (fallbackToCopy) {
    try {
      await cp(resolvedSrc, resolvedDest, { recursive: true, preserveTimestamps: true });
      return true;
    } catch {
      // Fall through to cleanup and return false.
    }
  }

  if (createdDest) {
    await removeTree(resolvedDest);
  }
  return false;
}

/**
 * Top-down security and permission normalization for a cloned seed tree.
 * Rejects non-directories, symlinks, special files (FIFOs/sockets/devices),
 * hard-linked regular files (`nlink > 1`), and special permission bits (`0o7000`).
 * Normalizes directories to `0o700` and regular files to `0o700` (if owner-executable)
 * or `0o600`.
 */
export async function sanitizeClonedSeedTree(root: string): Promise<boolean> {
  try {
    const rootInfo = await lstat(root);
    if (rootInfo.isSymbolicLink() || !rootInfo.isDirectory()) {
      return false;
    }
    if ((rootInfo.mode & 0o7000) !== 0) {
      return false;
    }
    await chmod(root, 0o700);

    const dirStack: string[] = [root];
    while (dirStack.length > 0) {
      const currentDir = dirStack.pop()!;
      const entries = await readdir(currentDir);
      for (const entry of entries) {
        const entryPath = join(currentDir, entry);
        const info = await lstat(entryPath);
        if (info.isSymbolicLink()) {
          return false;
        }
        if ((info.mode & 0o7000) !== 0) {
          return false;
        }
        if (info.isDirectory()) {
          await chmod(entryPath, 0o700);
          dirStack.push(entryPath);
        } else if (info.isFile()) {
          if (info.nlink > 1) {
            return false;
          }
          const targetMode = (info.mode & 0o100) !== 0 ? 0o700 : 0o600;
          await chmod(entryPath, targetMode);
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

/**
 * Read-only recursive check returning `true` if any entry is a symlink, special file,
 * hard link (`nlink > 1`), has special permission bits (`0o7000`), or is a directory
 * missing `0o700` owner permissions (or if `root` is unreadable / not a directory).
 */
export async function hasDisallowedSeedEntries(root: string): Promise<boolean> {
  try {
    const rootInfo = await lstat(root);
    if (rootInfo.isSymbolicLink() || !rootInfo.isDirectory()) {
      return true;
    }
    if ((rootInfo.mode & 0o7000) !== 0 || (rootInfo.mode & 0o700) !== 0o700) {
      return true;
    }

    const dirStack: string[] = [root];
    while (dirStack.length > 0) {
      const currentDir = dirStack.pop()!;
      const entries = await readdir(currentDir);
      for (const entry of entries) {
        const entryPath = join(currentDir, entry);
        const info = await lstat(entryPath);
        if (info.isSymbolicLink()) {
          return true;
        }
        if ((info.mode & 0o7000) !== 0) {
          return true;
        }
        if (info.isDirectory()) {
          if ((info.mode & 0o700) !== 0o700) {
            return true;
          }
          dirStack.push(entryPath);
        } else if (info.isFile()) {
          if (info.nlink > 1) {
            return true;
          }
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

/**
 * Recursively `chmod(dir, 0o700)` on non-symlink directories so read-only subtrees
 * can always be deleted cleanly with `rm -rf`.
 */
export async function makeTreeRemovable(root: string): Promise<void> {
  let rootInfo;
  try {
    rootInfo = await lstat(root);
  } catch {
    return;
  }
  if (rootInfo.isSymbolicLink()) {
    return;
  }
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
    const entries = await readdir(currentDir).catch(() => [] as string[]);
    for (const entry of entries) {
      const entryPath = join(currentDir, entry);
      try {
        const info = await lstat(entryPath);
        if (info.isSymbolicLink()) continue;
        if (info.isDirectory()) {
          dirStack.push(entryPath);
        } else if (info.isFile() && (info.mode & 0o200) === 0) {
          await chmod(entryPath, info.mode | 0o200).catch(() => {});
        }
      } catch {
        // Ignore entries that disappeared or cannot be inspected.
      }
    }
  }
}

/**
 * Returns `true` iff `dir` exists, is a real directory (not a symlink),
 * and `realpath(dir) === dir`.
 */
export async function assertCanonicalRealDir(dir: string): Promise<boolean> {
  try {
    const info = await lstat(dir);
    if (info.isSymbolicLink() || !info.isDirectory()) {
      return false;
    }
    const real = await realpath(dir);
    return real === dir;
  } catch {
    return false;
  }
}

/**
 * Compute a deterministic SHA-256 hex digest from `{ toolchainVersion, lockfileHashes (sorted keys), buildProfile }`.
 */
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

/**
 * SHA-256 hash each existing lockfile relative to `worktreeDir` (missing files are omitted).
 */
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
      if (isErrnoException(err) && (err.code === 'ENOENT' || err.code === 'ENOTDIR')) {
        continue;
      }
      throw err;
    }
  }
  return result;
}

/**
 * Atomic, per-key-serialized Copy-on-Write seed cache for build artifacts and workspace trees.
 */
export class CowSeedCache {
  readonly rootDir: string;
  private readonly locks = new Map<string, LimitFunction>();

  constructor(rootDir: string) {
    this.rootDir = resolve(rootDir);
  }

  private getLock(namespace: string, key: string): LimitFunction {
    const lockKey = `${namespace}\0${key}`;
    let limit = this.locks.get(lockKey);
    if (!limit) {
      limit = pLimit(1);
      this.locks.set(lockKey, limit);
    }
    return limit;
  }

  /**
   * Resolve the seed directory path for `(namespace, key)`, rejecting path traversal
   * or path separators in either segment.
   */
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

  /**
   * Returns `true` iff a non-empty canonical real seed directory exists for `(namespace, key)`.
   */
  async hasSeed(namespace: string, key: string): Promise<boolean> {
    const seedPath = this.getSeedPath(namespace, key);
    if (!(await assertCanonicalRealDir(seedPath))) {
      return false;
    }
    try {
      const entries = await readdir(seedPath);
      return entries.length > 0;
    } catch {
      return false;
    }
  }

  /**
   * Atomically promote `sourceDir` into the seed cache under `(namespace, key)`.
   */
  async promoteFrom(
    namespace: string,
    key: string,
    sourceDir: string,
    options?: CowSeedPromoteOptions,
  ): Promise<boolean> {
    const seedPath = this.getSeedPath(namespace, key);
    return this.getLock(namespace, key)(async () => {
      const resolvedSource = resolve(sourceDir);
      if (!(await assertCanonicalRealDir(resolvedSource))) {
        return false;
      }

      const sourceEntries = await readdir(resolvedSource).catch(() => [] as string[]);
      if (sourceEntries.length === 0) {
        return false;
      }

      const namespaceDir = dirname(seedPath);
      await mkdir(namespaceDir, { recursive: true });
      if (!(await assertCanonicalRealDir(namespaceDir))) {
        return false;
      }

      const tmpDir = join(namespaceDir, `${key}.tmp-${randomUUID()}`);
      let tmpPromoted = false;
      try {
        await mkdir(tmpDir, { recursive: true });
        const cloned = await cloneDirCow(resolvedSource, tmpDir, options?.cloneOptions);
        if (!cloned) {
          return false;
        }

        if (options?.skipSanitize !== true) {
          const sanitized = await sanitizeClonedSeedTree(tmpDir);
          if (!sanitized) {
            return false;
          }
        }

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
          if (oldDir) {
            await rename(oldDir, seedPath).catch(() => {});
          }
          return false;
        }

        if (oldDir) {
          await removeTree(oldDir);
        }
        return true;
      } finally {
        if (!tmpPromoted) {
          await removeTree(tmpDir);
        }
      }
    });
  }

  /**
   * Clone a cached seed for `(namespace, key)` into `destDir`.
   */
  async seedTo(
    namespace: string,
    key: string,
    destDir: string,
    options?: CowSeedApplyOptions,
  ): Promise<boolean> {
    const seedPath = this.getSeedPath(namespace, key);
    return this.getLock(namespace, key)(async () => {
      const resolvedDest = resolve(destDir);
      if (!(await assertCanonicalRealDir(seedPath))) {
        return false;
      }
      if (!(await assertCanonicalRealDir(resolvedDest))) {
        return false;
      }

      const seedEntries = await readdir(seedPath).catch(() => [] as string[]);
      if (seedEntries.length === 0) {
        return false;
      }

      if (options?.skipValidation !== true) {
        if (await hasDisallowedSeedEntries(seedPath)) {
          return false;
        }
      }

      const preExistingEntries = new Set(await readdir(resolvedDest));
      const cloned = await cloneDirCow(seedPath, resolvedDest, options?.cloneOptions);
      if (!cloned) {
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

  /**
   * Remove a cached seed for `(namespace, key)`, normalizing directory modes first
   * so read-only trees are always deleted cleanly.
   */
  async removeSeed(namespace: string, key: string): Promise<void> {
    const seedPath = this.getSeedPath(namespace, key);
    return this.getLock(namespace, key)(async () => {
      await makeTreeRemovable(seedPath);
      await rm(seedPath, { recursive: true, force: true });
    });
  }
}
