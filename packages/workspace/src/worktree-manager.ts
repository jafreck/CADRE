/**
 * Unified Git worktree manager consolidating detached leases, branch-backed
 * sessions, and single-commit private checkouts with CoW commit-seed acceleration.
 *
 * @module workspace/worktree-manager
 */

import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { lstat, mkdir, mkdtemp, readdir, readFile, realpath, rename, rm, rmdir, writeFile } from 'node:fs/promises';
import { basename, dirname, join, resolve } from 'node:path';
import { CowSeedCache, cloneDirCow, makeTreeRemovable } from './cow.js';
import {
  canonicalPath,
  GitWorktreeError,
  runGitInCwd,
  runGitStatusCode,
  runGitWithGitDir,
} from './git.js';
import { createMutex, type SerialRunner } from './mutex.js';

export type WorktreeCheckoutStrategy = 'auto' | 'cow-seed' | 'git-worktree';

export interface WorkspaceCacheSeedSpec {
  readonly envVar: string;
  readonly seedSubdir: string;
  readonly lockfiles: readonly string[];
  readonly stripPaths?: readonly string[];
}

export interface WorktreeManagerOptions {
  /** Path to the source Git repository (`.git` dir or repo root). */
  readonly gitDir: string;
  /** Run-owned scratch/state directory where worktrees and CoW seeds are stored. */
  readonly stateDir: string;
  /** Run identifier isolating this run's worktrees from sibling runs. */
  readonly runId?: string;
  readonly checkoutStrategy?: WorktreeCheckoutStrategy;
  readonly commitAuthorName?: string;
  readonly commitAuthorEmail?: string;
}

export interface DetachedLeaseOptions {
  readonly leaseId?: string;
  readonly cacheSeed?: WorkspaceCacheSeedSpec;
  readonly cacheKey?: string;
}

export interface WorktreeLease {
  readonly leaseId: string;
  readonly path: string;
  readonly leaseRoot: string;
  readonly baseCommit: string;
  readonly cacheDir?: string;
  readonly env: Readonly<Record<string, string>>;
  readonly usedCowCheckout: boolean;
  release(): Promise<void>;
}

export interface BranchWorktreeOptions {
  readonly branchName: string;
  readonly baseRef?: string;
  readonly worktreePath?: string;
  readonly resume?: boolean;
}

export interface BranchWorktreeSession {
  readonly branchName: string;
  readonly worktreePath: string;
  readonly baseCommitSha: string;
  readonly usedCowCheckout: boolean;
}

export interface PrivateWorktree {
  readonly path: string;
  readonly usedCowCheckout: boolean;
  validate(): Promise<void>;
}

export interface PruneOrphansOptions {
  /** Also remove `branch-*` worktree directories under `runWorktreesDir` (default: `false`, preserving resumable branch sessions). */
  readonly includeBranches?: boolean;
}

export interface WorktreeDisposeOptions {
  /** Also remove persistent CoW seed caches (`checkout-seeds/` and `cache-seeds/`) under `stateDir` (default: `false`). */
  readonly removeSeeds?: boolean;
}

const COMMIT_SEED_NAMESPACE = 'commits';
const seedLocks = new Map<string, SerialRunner>();
const gitDirLocks = new Map<string, SerialRunner>();

function getLock(map: Map<string, SerialRunner>, key: string): SerialRunner {
  const resolved = resolve(key);
  let lock = map.get(resolved);
  if (!lock) {
    lock = createMutex();
    map.set(resolved, lock);
  }
  return lock;
}

async function safeRemove(dir: string): Promise<void> {
  try {
    await rm(dir, { recursive: true, force: true });
  } catch {
    await makeTreeRemovable(dir);
    await rm(dir, { recursive: true, force: true }).catch(() => undefined);
  }
}

function runPrivateGit(cwd: string, args: readonly string[], input?: Buffer): Promise<Buffer> {
  const nullDevice = process.platform === 'win32' ? 'NUL' : '/dev/null';
  const options = [
    '-c', `core.hooksPath=${nullDevice}`,
    '-c', `core.attributesFile=${nullDevice}`,
    '-c', 'core.fsync=all',
    '-c', 'core.fsyncMethod=fsync',
    '-c', 'core.commitGraph=false',
    '-c', 'core.fsmonitor=false',
    '-c', 'maintenance.auto=false',
    '-c', 'gc.auto=0',
  ];
  return new Promise((resolvePromise, rejectPromise) => {
    const child = execFile('git', [...options, ...args], {
      cwd,
      encoding: 'buffer',
      maxBuffer: 512 * 1024 * 1024,
      env: {
        PATH: process.env['PATH'],
        LC_ALL: 'C',
        GIT_CONFIG_NOSYSTEM: '1',
        GIT_CONFIG_GLOBAL: nullDevice,
        GIT_NO_REPLACE_OBJECTS: '1',
        GIT_NO_LAZY_FETCH: '1',
        GIT_TERMINAL_PROMPT: '0',
      },
    }, (error, output) => (error ? rejectPromise(error) : resolvePromise(output)));
    child.stdin?.on('error', (err) => {
      if ((err as NodeJS.ErrnoException).code !== 'EPIPE') rejectPromise(err);
    }).end(input);
  });
}

async function resolveGitDir(inputPath: string): Promise<string> {
  const abs = resolve(inputPath);
  const { stdout } = await runGitInCwd(abs, ['rev-parse', '--absolute-git-dir']);
  return resolve(stdout.trim());
}

export class WorktreeManager implements AsyncDisposable {
  readonly stateDir: string;
  readonly runId: string;
  readonly runWorktreesDir: string;
  readonly strategy: WorktreeCheckoutStrategy;

  private readonly rawGitDir: string;
  private readonly commitAuthorName: string;
  private readonly commitAuthorEmail: string;
  private resolvedGitDir?: string;
  private commitSeedCache?: CowSeedCache;
  private buildCache?: CowSeedCache;
  private readonly activeLeases = new Set<string>();
  private readonly activePrivateDirs = new Set<string>();

  constructor(options: WorktreeManagerOptions) {
    this.rawGitDir = resolve(options.gitDir);
    this.stateDir = resolve(options.stateDir);
    this.runId = options.runId ?? `run-${randomUUID().slice(0, 8)}`;
    this.runWorktreesDir = join(this.stateDir, 'worktrees', this.runId);
    this.strategy = options.checkoutStrategy ?? 'auto';
    this.commitAuthorName = options.commitAuthorName ?? 'CADRE';
    this.commitAuthorEmail = options.commitAuthorEmail ?? 'cadre@local';
  }

  private async getGitDir(): Promise<string> {
    if (!this.resolvedGitDir) {
      this.resolvedGitDir = await resolveGitDir(this.rawGitDir);
    }
    return this.resolvedGitDir;
  }

  private async getCommitSeedCache(): Promise<CowSeedCache> {
    if (!this.commitSeedCache) {
      const dir = join(this.stateDir, 'checkout-seeds');
      await mkdir(dir, { recursive: true, mode: 0o700 });
      this.commitSeedCache = new CowSeedCache(await realpath(dir));
    }
    return this.commitSeedCache;
  }

  private async getBuildCache(): Promise<CowSeedCache> {
    if (!this.buildCache) {
      const dir = join(this.stateDir, 'cache-seeds');
      await mkdir(dir, { recursive: true, mode: 0o700 });
      this.buildCache = new CowSeedCache(await realpath(dir));
    }
    return this.buildCache;
  }

  private async ensureCommitSeed(gitDir: string, commitSha: string): Promise<string> {
    const cache = await this.getCommitSeedCache();
    const seedPath = cache.getSeedPath(COMMIT_SEED_NAMESPACE, commitSha);
    return getLock(seedLocks, seedPath)(async () => {
      if (await cache.hasSeed(COMMIT_SEED_NAMESPACE, commitSha)) return seedPath;

      const stageParent = dirname(seedPath);
      await mkdir(stageParent, { recursive: true, mode: 0o700 });
      const stageDir = join(stageParent, `.stage-${commitSha}-${randomUUID()}`);
      const tempIndexFile = join(stageParent, `.index-${randomUUID()}`);
      await mkdir(stageDir, { recursive: true, mode: 0o700 });
      try {
        await runGitWithGitDir(gitDir, [
          `--work-tree=${stageDir}`,
          'checkout',
          '--force',
          commitSha,
          '--',
          '.',
        ], { GIT_INDEX_FILE: tempIndexFile });
        const promoted = await cache.promoteFrom(COMMIT_SEED_NAMESPACE, commitSha, stageDir, {
          skipSanitize: true,
          cloneOptions: { fallbackToCopy: true },
        });
        if (!promoted) {
          await rename(stageDir, seedPath).catch(() => undefined);
        }
        return seedPath;
      } finally {
        await rm(tempIndexFile, { force: true }).catch(() => undefined);
        await safeRemove(stageDir);
      }
    });
  }

  private async checkoutWorktree(params: {
    readonly gitDir: string;
    readonly commitRef: string;
    readonly checkoutPath: string;
    readonly mode: 'detach' | { readonly newBranch: string } | { readonly existingBranch: string };
  }): Promise<{ readonly commitSha: string; readonly usedCowCheckout: boolean }> {
    const { gitDir, commitRef, checkoutPath, mode } = params;
    const { stdout } = await runGitWithGitDir(gitDir, ['rev-parse', '--verify', `${commitRef}^{commit}`]);
    const commitSha = stdout.trim();
    const lock = getLock(gitDirLocks, gitDir);

    const buildArgs = (noCheckout: boolean): string[] => {
      const args = ['worktree', 'add'];
      if (mode === 'detach') {
        args.push('--detach');
        if (noCheckout) args.push('--no-checkout');
        args.push('--force', checkoutPath, commitSha);
      } else if ('newBranch' in mode) {
        if (noCheckout) args.push('--no-checkout');
        args.push('-b', mode.newBranch, checkoutPath, commitSha);
      } else {
        if (noCheckout) args.push('--no-checkout');
        args.push(checkoutPath, mode.existingBranch);
      }
      return args;
    };

    if (this.strategy !== 'git-worktree') {
      try {
        const seedPath = await this.ensureCommitSeed(gitDir, commitSha);
        await lock(() => runGitWithGitDir(gitDir, buildArgs(true)));
        const cloned = await cloneDirCow(seedPath, checkoutPath, { fallbackToCopy: false });
        if (cloned) {
          await runGitInCwd(checkoutPath, ['reset', '--mixed', '--quiet', commitSha]);
          return { commitSha, usedCowCheckout: true };
        }
        // CoW unavailable on this FS -> populate normal checkout
        await runGitInCwd(checkoutPath, ['checkout', '--force', 'HEAD']);
        return { commitSha, usedCowCheckout: false };
      } catch (err) {
        if (this.strategy === 'cow-seed') throw err;
        await this.removeWorktreeByPath(gitDir, checkoutPath).catch(() => undefined);
      }
    }

    await lock(() => runGitWithGitDir(gitDir, buildArgs(false)));
    return { commitSha, usedCowCheckout: false };
  }

  private async removeWorktreeByPath(gitDir: string, checkoutPath: string): Promise<void> {
    const lock = getLock(gitDirLocks, gitDir);
    await lock(async () => {
      try {
        await runGitWithGitDir(gitDir, ['worktree', 'remove', '--force', checkoutPath]);
      } catch {
        await safeRemove(checkoutPath);
        await runGitWithGitDir(gitDir, ['worktree', 'prune']).catch(() => undefined);
      }
    });
  }

  /**
   * Acquire a disposable detached worktree lease at `baseCommit` under
   * `<stateDir>/worktrees/<runId>/<leaseId>/`.
   */
  async acquireDetached(baseCommit: string, options?: DetachedLeaseOptions): Promise<WorktreeLease> {
    const gitDir = await this.getGitDir();
    const leaseId = options?.leaseId ?? `lease-${randomUUID().slice(0, 12)}`;
    if (!/^[A-Za-z0-9._-]+$/.test(leaseId)) {
      throw new Error(`Invalid worktree leaseId: ${leaseId}`);
    }

    await mkdir(this.runWorktreesDir, { recursive: true, mode: 0o700 });
    const leaseRoot = join(this.runWorktreesDir, leaseId);
    const checkoutPath = join(leaseRoot, `wt-${leaseId}`);
    await mkdir(leaseRoot, { recursive: true, mode: 0o700 });
    this.activeLeases.add(leaseId);

    try {
      const { commitSha, usedCowCheckout } = await this.checkoutWorktree({
        gitDir,
        commitRef: baseCommit,
        checkoutPath,
        mode: 'detach',
      });

      let cacheDir: string | undefined;
      const env: Record<string, string> = {};
      if (options?.cacheSeed && options.cacheKey) {
        cacheDir = join(leaseRoot, 'cache');
        await mkdir(cacheDir, { recursive: true, mode: 0o700 });
        const buildCache = await this.getBuildCache();
        await buildCache.seedTo(options.cacheSeed.seedSubdir, options.cacheKey, cacheDir, {
          stripPaths: options.cacheSeed.stripPaths,
        }).catch(() => false);
        env[options.cacheSeed.envVar] = cacheDir;
      }

      let released = false;
      const release = async (): Promise<void> => {
        if (released) return;
        released = true;
        this.activeLeases.delete(leaseId);
        await this.removeWorktreeByPath(gitDir, checkoutPath);
        await safeRemove(leaseRoot);
      };

      return {
        leaseId,
        path: checkoutPath,
        leaseRoot,
        baseCommit: commitSha,
        ...(cacheDir ? { cacheDir } : {}),
        env,
        usedCowCheckout,
        release,
      };
    } catch (err) {
      this.activeLeases.delete(leaseId);
      await safeRemove(leaseRoot);
      throw err;
    }
  }

  /**
   * Provision (or resume) a branch-backed Git worktree for persistent agent edits.
   */
  async prepareBranch(options: BranchWorktreeOptions): Promise<BranchWorktreeSession> {
    const gitDir = await this.getGitDir();
    const baseRef = options.baseRef ?? 'HEAD';
    const worktreePath = resolve(
      options.worktreePath ?? join(this.runWorktreesDir, `branch-${options.branchName.replace(/[^A-Za-z0-9._-]+/g, '_')}`),
    );
    await mkdir(dirname(worktreePath), { recursive: true, mode: 0o700 });

    const branchExists = (await runGitStatusCode(gitDir, ['show-ref', '--verify', '--quiet', `refs/heads/${options.branchName}`])) === 0;
    const dirExists = await lstat(worktreePath).then((s) => s.isDirectory(), () => false);

    if (options.resume && dirExists && branchExists) {
      const { stdout } = await runGitInCwd(worktreePath, ['rev-parse', 'HEAD']);
      return {
        branchName: options.branchName,
        worktreePath: await canonicalPath(worktreePath),
        baseCommitSha: stdout.trim(),
        usedCowCheckout: false,
      };
    }

    if (dirExists) {
      await this.removeWorktreeByPath(gitDir, worktreePath);
    }

    const { commitSha, usedCowCheckout } = await this.checkoutWorktree({
      gitDir,
      commitRef: baseRef,
      checkoutPath: worktreePath,
      mode: branchExists ? { existingBranch: options.branchName } : { newBranch: options.branchName },
    });

    return {
      branchName: options.branchName,
      worktreePath: await canonicalPath(worktreePath),
      baseCommitSha: commitSha,
      usedCowCheckout,
    };
  }

  /**
   * Run a callback inside an isolated single-commit private Git repository
   * (no refs, alternates, or shared common gitdir with the source repo).
   */
  async withPrivate<T>(commitRef: string, fn: (wt: PrivateWorktree) => Promise<T>): Promise<T> {
    const sourceGitDir = await this.getGitDir();
    const { stdout } = await runGitWithGitDir(sourceGitDir, ['rev-parse', '--verify', `${commitRef}^{commit}`]);
    const commitSha = stdout.trim();

    await mkdir(this.runWorktreesDir, { recursive: true, mode: 0o700 });
    const sandboxRoot = await mkdtemp(join(await realpath(this.runWorktreesDir), 'private-'));
    const privateDirName = basename(sandboxRoot);
    this.activePrivateDirs.add(privateDirName);
    try {
      const privateGitDir = join(sandboxRoot, 'repo.git');
      const format = commitSha.length === 64 ? 'sha256' : 'sha1';
      await runPrivateGit(sandboxRoot, ['init', '--bare', '--quiet', '--template=', `--object-format=${format}`, privateGitDir]);
      await mkdir(join(privateGitDir, 'info'), { recursive: true });
      await writeFile(join(privateGitDir, 'info', 'attributes'), '* -text -eol -filter -ident -working-tree-encoding\n');

      const ids = await runPrivateGit(sandboxRoot, [
        `--git-dir=${sourceGitDir}`,
        'rev-list', '--objects', '--no-walk', '--no-object-names', '--missing=error', commitSha,
      ]);
      await runPrivateGit(sandboxRoot, [
        `--git-dir=${sourceGitDir}`,
        'pack-objects', '--quiet', '--no-reuse-delta', join(privateGitDir, 'objects', 'pack', 'pack'),
      ], ids);
      await writeFile(join(privateGitDir, 'shallow'), `${commitSha}\n`);

      const checkoutPath = join(sandboxRoot, 'checkout');
      const { usedCowCheckout } = await this.checkoutWorktree({
        gitDir: privateGitDir,
        commitRef: commitSha,
        checkoutPath,
        mode: 'detach',
      });
      const expectedGitPointer = await readFile(join(checkoutPath, '.git'), 'utf8');

      const wt: PrivateWorktree = {
        path: checkoutPath,
        usedCowCheckout,
        validate: async () => {
          const dotGit = join(checkoutPath, '.git');
          let actual: string;
          try {
            const st = await lstat(dotGit);
            if (!st.isFile()) {
              throw new GitWorktreeError('Private worktree .git pointer was modified', 'validate', null, '');
            }
            actual = await readFile(dotGit, 'utf8');
          } catch (err) {
            if (err instanceof GitWorktreeError) throw err;
            throw new GitWorktreeError('Private worktree .git pointer was removed or unreadable', 'validate', null, '');
          }
          if (actual !== expectedGitPointer) {
            throw new GitWorktreeError('Private worktree .git pointer was modified', 'validate', null, '');
          }
        },
      };
      const result = await fn(wt);
      await wt.validate();
      return result;
    } finally {
      this.activePrivateDirs.delete(privateDirName);
      await safeRemove(sandboxRoot);
    }
  }

  /** Stage and commit all changes in a worktree (excluding optional patterns). */
  async commitChanges(
    worktreePath: string,
    message: string,
    excludePaths: readonly string[] = [],
  ): Promise<string | null> {
    await runGitInCwd(worktreePath, ['add', '-A']);
    for (const rel of excludePaths) {
      await runGitInCwd(worktreePath, ['reset', 'HEAD', '--', rel]).catch(() => undefined);
    }
    const status = await runGitInCwd(worktreePath, ['status', '--porcelain']);
    if (!status.stdout.trim()) return null;
    await runGitInCwd(
      worktreePath,
      ['commit', '-m', message],
      {
        GIT_AUTHOR_NAME: this.commitAuthorName,
        GIT_AUTHOR_EMAIL: this.commitAuthorEmail,
        GIT_COMMITTER_NAME: this.commitAuthorName,
        GIT_COMMITTER_EMAIL: this.commitAuthorEmail,
      },
    );
    const { stdout } = await runGitInCwd(worktreePath, ['rev-parse', 'HEAD']);
    return stdout.trim();
  }

  /** Remove a provisioned worktree directory cleanly. */
  async remove(worktreePath: string): Promise<void> {
    const gitDir = await this.getGitDir();
    await this.removeWorktreeByPath(gitDir, resolve(worktreePath));
  }

  /**
   * Prune orphaned `private-*` and interrupted lease directories left under
   * `runWorktreesDir` after a prior crash (e.g., `SIGKILL`), then run
   * `git worktree prune`. Preserves active leases, active private checkouts,
   * and (by default) resumable `branch-*` directories.
   */
  async pruneOrphans(options?: PruneOrphansOptions): Promise<string[]> {
    let entries: string[];
    try {
      entries = await readdir(this.runWorktreesDir);
    } catch {
      return [];
    }

    const removed: string[] = [];
    for (const name of entries) {
      if (this.activeLeases.has(name) || this.activePrivateDirs.has(name)) continue;
      if (!options?.includeBranches && name.startsWith('branch-')) continue;
      const entryPath = join(this.runWorktreesDir, name);
      await safeRemove(entryPath);
      removed.push(entryPath);
    }

    if (removed.length > 0) {
      try {
        const gitDir = await this.getGitDir();
        await getLock(gitDirLocks, gitDir)(() =>
          runGitWithGitDir(gitDir, ['worktree', 'prune']).catch(() => undefined),
        );
      } catch {
        // Best-effort git metadata prune
      }
      await rmdir(this.runWorktreesDir).catch(() => undefined);
      await rmdir(dirname(this.runWorktreesDir)).catch(() => undefined);
    }
    return removed;
  }

  async dispose(options?: WorktreeDisposeOptions): Promise<void> {
    if (this.activeLeases.size === 0 && this.activePrivateDirs.size === 0) {
      await safeRemove(this.runWorktreesDir);
      await rmdir(dirname(this.runWorktreesDir)).catch(() => undefined);
      if (options?.removeSeeds) {
        await safeRemove(join(this.stateDir, 'checkout-seeds'));
        await safeRemove(join(this.stateDir, 'cache-seeds'));
      }
      await rmdir(this.stateDir).catch(() => undefined);
    }
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.dispose();
  }
}
