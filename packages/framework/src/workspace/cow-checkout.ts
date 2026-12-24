/**
 * Shared CoW commit-seed and exact-tree checkout engine used by
 * {@link WorktreePool}, {@link PrivateWorktreePool}, and {@link GitWorktreeProvisioner}.
 *
 * @module workspace/cow-checkout
 */

import { randomUUID } from 'node:crypto';
import { mkdir, rename, rm } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import pLimit from 'p-limit';
import { CowSeedCache, cloneDirCow, makeTreeRemovable } from '../util/cow.js';
import { runGitInCwd, runGitWithGitDir, toGitWorktreeError } from './git-exec.js';
import { GitWorktreeError, type WorktreeCheckoutStrategy } from './types.js';

const OBJECT_ID_PATTERN = /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/i;
const COMMIT_SEED_NAMESPACE = 'commits';
const TREE_SEED_NAMESPACE = 'trees';

const ignore = (): undefined => undefined;

const checkoutSeedLocks = new Map<string, ReturnType<typeof pLimit>>();
const gitDirWorktreeLocks = new Map<string, ReturnType<typeof pLimit>>();

function getCheckoutSeedLock(seedPath: string): ReturnType<typeof pLimit> {
  const key = resolve(seedPath);
  let lock = checkoutSeedLocks.get(key);
  if (!lock) {
    lock = pLimit(1);
    checkoutSeedLocks.set(key, lock);
  }
  return lock;
}

export function getGitDirWorktreeLock(gitDir: string): ReturnType<typeof pLimit> {
  const key = resolve(gitDir);
  let lock = gitDirWorktreeLocks.get(key);
  if (!lock) {
    lock = pLimit(1);
    gitDirWorktreeLocks.set(key, lock);
  }
  return lock;
}

export type WorktreeCheckoutMode =
  | { readonly kind: 'detach' }
  | { readonly kind: 'new-branch'; readonly branchName: string }
  | { readonly kind: 'existing-branch'; readonly branchName: string };

export interface CowWorktreeCheckoutOptions {
  readonly gitDir: string;
  readonly seedCache: CowSeedCache;
  readonly commitRef: string;
  readonly checkoutPath: string;
  readonly mode: WorktreeCheckoutMode;
  readonly strategy?: WorktreeCheckoutStrategy;
  readonly worktreeLock?: ReturnType<typeof pLimit>;
}

export interface CowWorktreeCheckoutResult {
  readonly commitSha: string;
  readonly usedCowCheckout: boolean;
}

function buildWorktreeAddArgs(
  mode: WorktreeCheckoutMode,
  checkoutPath: string,
  commitSha: string,
  noCheckout: boolean,
): string[] {
  const args = ['worktree', 'add'];
  if (mode.kind === 'detach') {
    args.push('--detach');
    if (noCheckout) args.push('--no-checkout');
    args.push('--force', checkoutPath, commitSha);
    return args;
  }
  if (mode.kind === 'new-branch') {
    if (noCheckout) args.push('--no-checkout');
    args.push('-b', mode.branchName, checkoutPath, commitSha);
    return args;
  }
  if (noCheckout) args.push('--no-checkout');
  args.push(checkoutPath, mode.branchName);
  return args;
}

async function ensureCheckoutSeed(
  gitDir: string,
  seedCache: CowSeedCache,
  namespace: typeof COMMIT_SEED_NAMESPACE | typeof TREE_SEED_NAMESPACE,
  oid: string,
): Promise<string> {
  const seedPath = seedCache.getSeedPath(namespace, oid);
  const lock = getCheckoutSeedLock(seedPath);
  return lock(async () => {
    if (await seedCache.hasSeed(namespace, oid)) {
      return seedPath;
    }

    const seedsDir = dirname(seedPath);
    await mkdir(seedsDir, { recursive: true, mode: 0o700 });

    const suffix = randomUUID().slice(0, 8);
    const tmpDir = join(seedsDir, `${oid}.staging-${suffix}`);
    const tmpIndex = join(seedsDir, `${oid}.index-${suffix}`);
    await mkdir(tmpDir, { mode: 0o700 });

    try {
      const populateArgs = namespace === TREE_SEED_NAMESPACE
        ? ['read-tree', '--no-sparse-checkout', '--reset', '-u', oid]
        : ['checkout', '--force', oid, '--', '.'];
      await runGitWithGitDir(
        gitDir,
        [`--work-tree=${tmpDir}`, '-c', 'core.bare=false', ...populateArgs],
        { GIT_INDEX_FILE: tmpIndex },
      );

      if (await seedCache.hasSeed(namespace, oid)) {
        await makeTreeRemovable(tmpDir);
        await rm(tmpDir, { recursive: true, force: true }).catch(ignore);
        return seedPath;
      }

      try {
        await rename(tmpDir, seedPath);
      } catch (renameErr: unknown) {
        if (await seedCache.hasSeed(namespace, oid)) {
          await makeTreeRemovable(tmpDir);
          await rm(tmpDir, { recursive: true, force: true }).catch(ignore);
          return seedPath;
        }
        throw renameErr;
      }

      return seedPath;
    } catch (err: unknown) {
      await makeTreeRemovable(tmpDir);
      await rm(tmpDir, { recursive: true, force: true }).catch(ignore);
      throw err;
    } finally {
      await rm(tmpIndex, { force: true }).catch(ignore);
    }
  }).finally(() => {
    if (!lock.activeCount && !lock.pendingCount && checkoutSeedLocks.get(seedPath) === lock) {
      checkoutSeedLocks.delete(seedPath);
    }
  });
}

async function cleanupFailedWorktree(
  gitDir: string,
  checkoutPath: string,
  mode: WorktreeCheckoutMode,
  lock: ReturnType<typeof pLimit>,
): Promise<void> {
  await makeTreeRemovable(checkoutPath).catch(ignore);
  await lock(async () => {
    await runGitWithGitDir(gitDir, ['worktree', 'remove', '--force', checkoutPath]).catch(ignore);
    if (mode.kind === 'new-branch') {
      await runGitWithGitDir(gitDir, ['branch', '-D', mode.branchName]).catch(ignore);
    }
  });
  await rm(checkoutPath, { recursive: true, force: true }).catch(ignore);
}

async function resolveCommit(options: Pick<CowWorktreeCheckoutOptions, 'gitDir' | 'commitRef'>): Promise<string> {
  const args = [
    'rev-parse',
    '--verify',
    '--end-of-options',
    `${options.commitRef}^{commit}`,
  ];
  const { stdout: resolvedOut } = await runGitWithGitDir(options.gitDir, args);
  const commitSha = resolvedOut.trim();
  if (!OBJECT_ID_PATTERN.test(commitSha)) {
    throw new GitWorktreeError(
      `Resolved invalid commit SHA "${commitSha}" for ref "${options.commitRef}".`,
      `git --git-dir=${options.gitDir} ${args.join(' ')}`,
      null,
      '',
    );
  }
  return commitSha;
}

/**
 * Shared CoW commit-seed checkout engine used by {@link WorktreePool},
 * {@link PrivateWorktreePool}, and {@link GitWorktreeProvisioner}.
 */
export async function checkoutWorktreeWithCowSeed(
  options: CowWorktreeCheckoutOptions,
): Promise<CowWorktreeCheckoutResult> {
  const strategy = options.strategy ?? 'auto';
  const lock = options.worktreeLock ?? getGitDirWorktreeLock(options.gitDir);
  const commitSha = await resolveCommit(options);

  if (strategy === 'git-worktree') {
    await lock(() =>
      runGitWithGitDir(
        options.gitDir,
        buildWorktreeAddArgs(options.mode, options.checkoutPath, commitSha, false),
      ),
    );
    return { commitSha, usedCowCheckout: false };
  }

  const { stdout: lsTreeOut } = await runGitWithGitDir(options.gitDir, [
    'ls-tree',
    '--name-only',
    commitSha,
  ]);
  const isEmptyTree = lsTreeOut.trim().length === 0;

  let seedCommitDir: string | null = null;
  if (!isEmptyTree) {
    try {
      seedCommitDir = await ensureCheckoutSeed(options.gitDir, options.seedCache, COMMIT_SEED_NAMESPACE, commitSha);
    } catch (err: unknown) {
      if (strategy === 'cow-seed') {
        throw toGitWorktreeError(`ensureCommitSeed(${commitSha})`, err);
      }
      await lock(() =>
        runGitWithGitDir(
          options.gitDir,
          buildWorktreeAddArgs(options.mode, options.checkoutPath, commitSha, false),
        ),
      );
      return { commitSha, usedCowCheckout: false };
    }
  }

  await lock(() =>
    runGitWithGitDir(
      options.gitDir,
      buildWorktreeAddArgs(options.mode, options.checkoutPath, commitSha, true),
    ),
  );

  if (isEmptyTree) {
    await runGitInCwd(options.checkoutPath, ['reset', '--mixed', 'HEAD']);
    return { commitSha, usedCowCheckout: true };
  }

  let cowSucceeded = false;
  let failureDetail = 'CoW clone returned false (filesystem may not support CoW reflinks/clones).';
  try {
    const cloned = await cloneDirCow(seedCommitDir!, options.checkoutPath);
    if (cloned) {
      await runGitInCwd(options.checkoutPath, ['reset', '--mixed', 'HEAD']);
      // Ignored files count too: a pristine checkout contains exactly the commit's tree.
      const { stdout: statusOut } = await runGitInCwd(options.checkoutPath, [
        'status',
        '--porcelain',
        '--ignored',
      ]);
      if (statusOut.trim().length === 0) {
        cowSucceeded = true;
      } else {
        failureDetail = `Worktree status was not clean after CoW checkout: ${statusOut.trim()}`;
      }
    }
  } catch (err: unknown) {
    failureDetail = err instanceof Error ? err.message : String(err);
  }

  if (cowSucceeded) {
    return { commitSha, usedCowCheckout: true };
  }

  if (strategy === 'cow-seed') {
    await cleanupFailedWorktree(options.gitDir, options.checkoutPath, options.mode, lock);
    throw new GitWorktreeError(
      `CoW worktree checkout failed for commit ${commitSha}: ${failureDetail}`,
      'cloneDirCow',
      null,
      failureDetail,
    );
  }

  // Graceful fallback in 'auto' mode: populate files via standard git checkout.
  await runGitInCwd(options.checkoutPath, ['checkout', '--force', 'HEAD', '--', '.']);
  await runGitInCwd(options.checkoutPath, ['clean', '-fdx']);
  return { commitSha, usedCowCheckout: false };
}

export async function checkoutDetachedTree(
  options: Omit<CowWorktreeCheckoutOptions, 'mode'>,
  initialTreeOid: string,
): Promise<CowWorktreeCheckoutResult> {
  if (!OBJECT_ID_PATTERN.test(initialTreeOid)) {
    throw new GitWorktreeError('initialTreeOid must be a full Git tree object ID.', 'checkoutDetachedTree', null, '');
  }
  const treeOid = initialTreeOid.toLowerCase();
  const { gitDir, checkoutPath, seedCache } = options;
  const { stdout: treeType } = await runGitWithGitDir(gitDir, ['cat-file', '-t', treeOid]);
  if (treeType.trim() !== 'tree') {
    throw new GitWorktreeError(`Object ${treeOid} is not a Git tree.`, 'cat-file', null, '');
  }

  const strategy = options.strategy ?? 'auto';
  const lock = options.worktreeLock ?? getGitDirWorktreeLock(gitDir);
  const commitSha = await resolveCommit(options);
  const mode = { kind: 'detach' } as const;
  const add = () => lock(() => runGitWithGitDir(gitDir, buildWorktreeAddArgs(mode, checkoutPath, commitSha, true)));
  const seed = strategy === 'git-worktree'
    ? undefined
    : await ensureCheckoutSeed(gitDir, seedCache, TREE_SEED_NAMESPACE, treeOid);
  await add();

  if (seed !== undefined) {
    if (await cloneDirCow(seed, checkoutPath)) {
      await runGitInCwd(checkoutPath, ['read-tree', '--no-sparse-checkout', treeOid]);
      await runGitInCwd(checkoutPath, ['update-index', '--refresh']);
      const { stdout: untracked } = await runGitInCwd(checkoutPath, ['ls-files', '--others', '-z']);
      if (untracked.length !== 0) {
        throw new GitWorktreeError(`Checkout seed for tree ${treeOid} contains untracked files.`, 'ls-files', null, '');
      }
      return { commitSha, usedCowCheckout: true };
    }

    if (strategy === 'cow-seed') {
      throw new GitWorktreeError(`CoW checkout failed for tree ${treeOid}.`, 'cloneDirCow', null, '');
    }
    // A failed clone may have written some files. Recreate the disposable lease before the fallback.
    await makeTreeRemovable(checkoutPath);
    await lock(() => runGitWithGitDir(gitDir, ['worktree', 'remove', '--force', checkoutPath]));
    await add();
  }

  await runGitInCwd(checkoutPath, ['read-tree', '--no-sparse-checkout', '--reset', '-u', treeOid]);
  return { commitSha, usedCowCheckout: false };
}
