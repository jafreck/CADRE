/**
 * Branch-backed Git worktree provisioner with CoW commit-seed checkout
 * acceleration and CoW build-cache seeding.
 *
 * Also hosts the shared internal CoW commit-seed checkout engine used by both
 * {@link GitWorktreeProvisioner} and {@link WorktreePool}.
 *
 * @module workspace/git-worktree-provisioner
 */

import * as childProcess from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { lstat, mkdir, readFile, realpath, rename, rm } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { promisify } from 'node:util';
import pLimit from 'p-limit';
import { CowSeedCache, cloneDirCow, makeTreeRemovable } from '../util/cow.js';
import { ensureDir, exists } from '../util/fs.js';
import {
  GitWorktreeError,
  type GitWorktreeDiffEntry,
  type GitWorktreeSession,
  type PrepareGitWorktreeOptions,
  type WorktreeCheckoutStrategy,
} from './types.js';

function execFileAsync(
  file: string,
  args: readonly string[],
  options: childProcess.ExecFileOptionsWithStringEncoding,
): Promise<{ stdout: string; stderr: string }> {
  return promisify(childProcess.execFile)(file, args, options);
}

const GIT_MAX_BUFFER_BYTES = 64 * 1024 * 1024;
const OBJECT_ID_PATTERN = /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/i;
const COMMIT_SEED_NAMESPACE = 'commits';
const TREE_SEED_NAMESPACE = 'trees';
const DEFAULT_COMMIT_AUTHOR_NAME = 'CADRE';
const DEFAULT_COMMIT_AUTHOR_EMAIL = 'cadre@local';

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

function getGitDirWorktreeLock(gitDir: string): ReturnType<typeof pLimit> {
  const key = resolve(gitDir);
  let lock = gitDirWorktreeLocks.get(key);
  if (!lock) {
    lock = pLimit(1);
    gitDirWorktreeLocks.set(key, lock);
  }
  return lock;
}

function createIsolatedGitEnv(extra?: Record<string, string>): NodeJS.ProcessEnv {
  return {
    ...process.env,
    GIT_CONFIG_GLOBAL: process.platform === 'win32' ? 'NUL' : '/dev/null',
    GIT_CONFIG_NOSYSTEM: '1',
    GIT_OPTIONAL_LOCKS: '0',
    GIT_TERMINAL_PROMPT: '0',
    ...extra,
  };
}

interface GitResult {
  stdout: string;
  stderr: string;
}

function toGitWorktreeError(command: string, err: unknown): GitWorktreeError {
  if (err instanceof GitWorktreeError) {
    return err;
  }
  const execErr = err as {
    code?: number | string;
    stderr?: string;
    message?: string;
  };
  const exitCode = typeof execErr.code === 'number' ? execErr.code : null;
  const stderr = typeof execErr.stderr === 'string' ? execErr.stderr.trim() : '';
  const detail = stderr || execErr.message || 'Unknown git failure';
  return new GitWorktreeError(`Git command failed (${command}): ${detail}`, command, exitCode, stderr);
}

async function runGitInCwd(
  cwd: string,
  args: readonly string[],
  extraEnv?: Record<string, string>,
): Promise<GitResult> {
  const command = `git -C ${cwd} ${args.join(' ')}`;
  try {
    const result = await execFileAsync('git', ['-C', cwd, ...args], {
      maxBuffer: GIT_MAX_BUFFER_BYTES,
      encoding: 'utf8',
      env: createIsolatedGitEnv(extraEnv),
    });
    return {
      stdout: result.stdout,
      stderr: result.stderr,
    };
  } catch (err: unknown) {
    throw toGitWorktreeError(command, err);
  }
}

async function runGitWithGitDir(
  gitDir: string,
  args: readonly string[],
  extraEnv?: Record<string, string>,
): Promise<GitResult> {
  const command = `git --git-dir=${gitDir} ${args.join(' ')}`;
  try {
    const result = await execFileAsync('git', [`--git-dir=${gitDir}`, ...args], {
      maxBuffer: GIT_MAX_BUFFER_BYTES,
      encoding: 'utf8',
      env: createIsolatedGitEnv(extraEnv),
    });
    return {
      stdout: result.stdout,
      stderr: result.stderr,
    };
  } catch (err: unknown) {
    throw toGitWorktreeError(command, err);
  }
}

async function runGitStatusCode(cwd: string, args: readonly string[]): Promise<number> {
  try {
    await execFileAsync('git', ['-C', cwd, ...args], {
      maxBuffer: GIT_MAX_BUFFER_BYTES,
      encoding: 'utf8',
      env: createIsolatedGitEnv(),
    });
    return 0;
  } catch (err: unknown) {
    const execErr = err as { code?: number | string };
    return typeof execErr.code === 'number' ? execErr.code : 1;
  }
}

async function canonicalPath(targetPath: string): Promise<string> {
  try {
    return await realpath(targetPath);
  } catch {
    return resolve(targetPath);
  }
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
 * Shared CoW commit-seed checkout engine used by both {@link WorktreePool} and
 * {@link GitWorktreeProvisioner}.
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

function parseWorktreePorcelainPaths(output: string): string[] {
  const paths: string[] = [];
  for (const line of output.split(/\r?\n/)) {
    if (line.startsWith('worktree ')) {
      paths.push(line.slice('worktree '.length).trim());
    }
  }
  return paths;
}

function countContentLines(content: string): number {
  if (content.length === 0) {
    return 0;
  }
  const normalized = content.endsWith('\n')
    ? content.slice(0, content.endsWith('\r\n') ? -2 : -1)
    : content;
  if (normalized.length === 0) {
    return 1;
  }
  return normalized.split(/\r?\n/).length;
}

function parseDiffPathHeader(diffHeaderLine: string): string | null {
  const prefix = 'diff --git ';
  if (!diffHeaderLine.startsWith(prefix)) {
    return null;
  }
  const rest = diffHeaderLine.slice(prefix.length);
  const marker = ' b/';
  const splitIdx = rest.lastIndexOf(marker);
  if (splitIdx === -1) {
    return null;
  }
  return rest.slice(splitIdx + marker.length);
}

function parseUnifiedDiff(diffOutput: string): Map<string, GitWorktreeDiffEntry> {
  const entries = new Map<string, GitWorktreeDiffEntry>();
  if (diffOutput.length === 0) {
    return entries;
  }

  let currentPath: string | null = null;
  let currentAdded = 0;
  let currentDeleted = 0;
  let currentAddedLines: string[] = [];
  let inHunk = false;

  const flush = (): void => {
    if (currentPath === null) {
      return;
    }
    entries.set(currentPath, {
      path: currentPath,
      addedLines: currentAdded,
      deletedLines: currentDeleted,
      addedContent: currentAddedLines.join('\n'),
    });
  };

  for (const line of diffOutput.split(/\r?\n/)) {
    if (line.startsWith('diff --git ')) {
      flush();
      currentPath = parseDiffPathHeader(line);
      currentAdded = 0;
      currentDeleted = 0;
      currentAddedLines = [];
      inHunk = false;
      continue;
    }

    if (currentPath === null) {
      continue;
    }

    if (!inHunk && line.startsWith('+++ b/')) {
      currentPath = line.slice('+++ b/'.length);
      continue;
    }

    if (line.startsWith('@@ ')) {
      inHunk = true;
      continue;
    }

    if (!inHunk) {
      continue;
    }

    if (line.startsWith('+')) {
      currentAdded += 1;
      currentAddedLines.push(line.slice(1));
    } else if (line.startsWith('-')) {
      currentDeleted += 1;
    }
  }

  flush();
  return entries;
}

interface AuthorIdentity {
  readonly name: string;
  readonly email: string;
}

export class GitWorktreeProvisioner {
  private readonly seedCaches = new Map<string, CowSeedCache>();
  private readonly sessionAuthors = new Map<string, AuthorIdentity>();

  async prepareWorktree(options: PrepareGitWorktreeOptions): Promise<GitWorktreeSession> {
    const resolvedRepoRoot = await canonicalPath(resolve(options.repoRoot));
    const resolvedBaseDir = resolve(options.baseDir);
    const cleanPrefix = options.branchPrefix.replace(/\/+$/, '');
    const branchName = cleanPrefix.length > 0 ? `${cleanPrefix}/${options.runId}` : options.runId;
    const worktreePath = resolve(resolvedBaseDir, options.runId);
    const strategy = options.strategy ?? 'auto';
    const seedBaseDir = resolve(options.seedBaseDir ?? join(resolvedBaseDir, '.cow-seeds'));

    const { stdout: headStdout } = await runGitInCwd(resolvedRepoRoot, ['rev-parse', 'HEAD']);
    const repoHeadSha = headStdout.trim();

    const { stdout: gitCommonDirOut } = await runGitInCwd(resolvedRepoRoot, [
      'rev-parse',
      '--git-common-dir',
    ]);
    const gitDir = await canonicalPath(resolve(resolvedRepoRoot, gitCommonDirOut.trim()));

    await ensureDir(resolvedBaseDir);

    const recordAuthor = (canonicalWorktreePath: string): void => {
      if (options.commitAuthorName !== undefined || options.commitAuthorEmail !== undefined) {
        this.sessionAuthors.set(canonicalWorktreePath, {
          name: options.commitAuthorName ?? DEFAULT_COMMIT_AUTHOR_NAME,
          email: options.commitAuthorEmail ?? DEFAULT_COMMIT_AUTHOR_EMAIL,
        });
      }
    };

    const pathExists = await exists(worktreePath);
    if (options.resume && pathExists) {
      const valid = await this.isRegisteredLinkedWorktree(resolvedRepoRoot, worktreePath);
      if (!valid) {
        throw new GitWorktreeError(
          `Cannot resume worktree at "${worktreePath}": path exists but is not a registered git worktree for "${resolvedRepoRoot}".`,
          'git worktree list --porcelain',
          null,
          '',
        );
      }

      const { stdout: currentBranchOut } = await runGitInCwd(worktreePath, [
        'rev-parse',
        '--abbrev-ref',
        'HEAD',
      ]);
      const actualBranch = currentBranchOut.trim();
      const baseCommitSha = await this.resolveMergeBase(worktreePath, repoHeadSha);
      const canonicalWt = await canonicalPath(worktreePath);
      recordAuthor(canonicalWt);

      return {
        runId: options.runId,
        repoRoot: resolvedRepoRoot,
        worktreePath: canonicalWt,
        branchName: actualBranch !== 'HEAD' ? actualBranch : branchName,
        baseCommitSha,
        usedCowCheckout: false,
      };
    }

    const seedCache = await this.getSeedCache(seedBaseDir, strategy !== 'git-worktree');

    if (options.resume && !pathExists) {
      const branchExistsCode = await runGitStatusCode(resolvedRepoRoot, [
        'show-ref',
        '--verify',
        '--quiet',
        `refs/heads/${branchName}`,
      ]);
      if (branchExistsCode === 0) {
        const checkoutResult = await checkoutWorktreeWithCowSeed({
          gitDir,
          seedCache,
          commitRef: `refs/heads/${branchName}`,
          checkoutPath: worktreePath,
          mode: { kind: 'existing-branch', branchName },
          strategy,
        });

        const baseCommitSha = await this.resolveMergeBase(worktreePath, repoHeadSha);
        const canonicalWt = await canonicalPath(worktreePath);
        recordAuthor(canonicalWt);

        return {
          runId: options.runId,
          repoRoot: resolvedRepoRoot,
          worktreePath: canonicalWt,
          branchName,
          baseCommitSha,
          usedCowCheckout: checkoutResult.usedCowCheckout,
        };
      }
    }

    const checkoutResult = await checkoutWorktreeWithCowSeed({
      gitDir,
      seedCache,
      commitRef: repoHeadSha,
      checkoutPath: worktreePath,
      mode: { kind: 'new-branch', branchName },
      strategy,
    });

    const canonicalWt = await canonicalPath(worktreePath);
    recordAuthor(canonicalWt);

    return {
      runId: options.runId,
      repoRoot: resolvedRepoRoot,
      worktreePath: canonicalWt,
      branchName,
      baseCommitSha: repoHeadSha,
      usedCowCheckout: checkoutResult.usedCowCheckout,
    };
  }

  async snapshotCheckpointCommit(
    session: GitWorktreeSession,
    message: string,
    author?: { readonly name?: string; readonly email?: string },
  ): Promise<string | null> {
    await this.assertIsolatedWorktree(session);

    const { stdout: statusOut } = await runGitInCwd(session.worktreePath, ['status', '--porcelain']);
    if (statusOut.trim().length === 0) {
      return null;
    }

    await runGitInCwd(session.worktreePath, ['add', '-A']);

    const diffCachedExit = await runGitStatusCode(session.worktreePath, [
      'diff',
      '--cached',
      '--quiet',
    ]);
    if (diffCachedExit === 0) {
      return null;
    }

    const canonicalWt = await canonicalPath(session.worktreePath);
    const defaultAuthor = this.sessionAuthors.get(canonicalWt);
    const authorName = author?.name ?? defaultAuthor?.name ?? DEFAULT_COMMIT_AUTHOR_NAME;
    const authorEmail = author?.email ?? defaultAuthor?.email ?? DEFAULT_COMMIT_AUTHOR_EMAIL;

    await runGitInCwd(session.worktreePath, [
      '-c',
      `user.name=${authorName}`,
      '-c',
      `user.email=${authorEmail}`,
      '-c',
      'commit.gpgsign=false',
      'commit',
      '-m',
      message,
    ]);

    const { stdout: shaOut } = await runGitInCwd(session.worktreePath, ['rev-parse', 'HEAD']);
    return shaOut.trim();
  }

  async rollbackToCommit(session: GitWorktreeSession, commitSha: string): Promise<void> {
    await this.assertIsolatedWorktree(session);
    await runGitInCwd(session.worktreePath, ['reset', '--hard', commitSha]);
    await runGitInCwd(session.worktreePath, ['clean', '-fd']);
  }

  async collectDiffSummary(
    session: GitWorktreeSession,
    fromRef?: string,
  ): Promise<GitWorktreeDiffEntry[]> {
    await this.assertIsolatedWorktree(session);
    const baseRef = fromRef ?? session.baseCommitSha;

    const { stdout: diffOut } = await runGitInCwd(session.worktreePath, [
      '-c',
      'core.quotepath=false',
      'diff',
      '--unified=0',
      '--no-renames',
      '--no-color',
      '--no-ext-diff',
      baseRef,
    ]);

    const entries = parseUnifiedDiff(diffOut);

    const { stdout: untrackedOut } = await runGitInCwd(session.worktreePath, [
      '-c',
      'core.quotepath=false',
      'ls-files',
      '--others',
      '--exclude-standard',
      '-z',
    ]);

    const untrackedPaths = untrackedOut.split('\0').filter((p) => p.length > 0);
    for (const relPath of untrackedPaths) {
      const fullPath = resolve(session.worktreePath, relPath);
      const rawContent = await readFile(fullPath, 'utf8');
      const lineCount = countContentLines(rawContent);
      const existing = entries.get(relPath);
      if (existing) {
        entries.set(relPath, {
          path: relPath,
          addedLines: existing.addedLines + lineCount,
          deletedLines: existing.deletedLines,
          addedContent:
            existing.addedContent.length > 0
              ? `${existing.addedContent}\n${rawContent}`
              : rawContent,
        });
      } else {
        entries.set(relPath, {
          path: relPath,
          addedLines: lineCount,
          deletedLines: 0,
          addedContent: rawContent,
        });
      }
    }

    return [...entries.values()].sort((a, b) => a.path.localeCompare(b.path));
  }

  async removeWorktree(session: GitWorktreeSession, deleteBranch = false): Promise<void> {
    const resolvedRepo = await canonicalPath(session.repoRoot);
    const resolvedWorktree = await canonicalPath(session.worktreePath);
    if (resolvedRepo === resolvedWorktree) {
      throw new GitWorktreeError(
        `Refusing to remove primary repository root "${resolvedRepo}".`,
        'git worktree remove',
        null,
        '',
      );
    }

    if (await exists(session.worktreePath)) {
      await makeTreeRemovable(session.worktreePath);
      await runGitInCwd(session.repoRoot, ['worktree', 'remove', '--force', session.worktreePath]);
    } else {
      await runGitInCwd(session.repoRoot, ['worktree', 'prune']);
    }

    this.sessionAuthors.delete(resolvedWorktree);

    if (deleteBranch) {
      const branchExistsCode = await runGitStatusCode(session.repoRoot, [
        'show-ref',
        '--verify',
        '--quiet',
        `refs/heads/${session.branchName}`,
      ]);
      if (branchExistsCode === 0) {
        await runGitInCwd(session.repoRoot, ['branch', '-D', session.branchName]);
      }
    }
  }

  async seedBuildCache(
    seedRootDir: string,
    namespace: string,
    cacheKey: string,
    destDir: string,
    stripPaths?: readonly string[],
  ): Promise<boolean> {
    const cache = await this.getSeedCache(seedRootDir, false);
    await ensureDir(destDir);
    const canonicalDest = await canonicalPath(destDir);
    return cache.seedTo(
      namespace,
      cacheKey,
      canonicalDest,
      stripPaths !== undefined ? { stripPaths } : undefined,
    );
  }

  async promoteBuildCache(
    seedRootDir: string,
    namespace: string,
    cacheKey: string,
    sourceDir: string,
    stripPaths?: readonly string[],
  ): Promise<boolean> {
    const cache = await this.getSeedCache(seedRootDir, true);
    const canonicalSource = await canonicalPath(sourceDir);
    return cache.promoteFrom(
      namespace,
      cacheKey,
      canonicalSource,
      stripPaths !== undefined ? { stripPaths } : undefined,
    );
  }

  private async getSeedCache(seedRootDir: string, createIfMissing: boolean): Promise<CowSeedCache> {
    if (createIfMissing) {
      await mkdir(seedRootDir, { recursive: true, mode: 0o700 });
    }
    const key = await canonicalPath(resolve(seedRootDir));
    let cache = this.seedCaches.get(key);
    if (!cache) {
      cache = new CowSeedCache(key);
      this.seedCaches.set(key, cache);
    }
    return cache;
  }

  private async resolveMergeBase(worktreePath: string, repoHeadSha: string): Promise<string> {
    try {
      const { stdout: mergeBaseOut } = await runGitInCwd(worktreePath, [
        'merge-base',
        repoHeadSha,
        'HEAD',
      ]);
      const mergeBase = mergeBaseOut.trim();
      return mergeBase.length > 0 ? mergeBase : repoHeadSha;
    } catch {
      return repoHeadSha;
    }
  }

  private async isRegisteredLinkedWorktree(
    repoRoot: string,
    worktreePath: string,
  ): Promise<boolean> {
    const resolvedRepo = await canonicalPath(repoRoot);
    const resolvedCandidate = await canonicalPath(worktreePath);
    if (resolvedRepo === resolvedCandidate) {
      return false;
    }

    const gitPointerPath = resolve(resolvedCandidate, '.git');
    try {
      const gitStat = await lstat(gitPointerPath);
      if (!gitStat.isFile()) {
        return false;
      }
    } catch {
      return false;
    }

    const { stdout: listOut } = await runGitInCwd(resolvedRepo, [
      'worktree',
      'list',
      '--porcelain',
    ]);
    const registeredPaths = parseWorktreePorcelainPaths(listOut);
    for (const registered of registeredPaths) {
      if ((await canonicalPath(registered)) === resolvedCandidate) {
        return true;
      }
    }
    return false;
  }

  private async assertIsolatedWorktree(session: GitWorktreeSession): Promise<void> {
    const resolvedRepo = await canonicalPath(session.repoRoot);
    const resolvedWorktree = await canonicalPath(session.worktreePath);
    if (resolvedRepo === resolvedWorktree) {
      throw new GitWorktreeError(
        `Refusing to mutate primary repository root "${resolvedRepo}".`,
        'assertIsolatedWorktree',
        null,
        '',
      );
    }

    const gitPointerPath = resolve(resolvedWorktree, '.git');
    try {
      const gitStat = await lstat(gitPointerPath);
      if (!gitStat.isFile()) {
        throw new GitWorktreeError(
          `Path "${resolvedWorktree}" is not a linked git worktree (.git is not a worktree pointer file).`,
          'assertIsolatedWorktree',
          null,
          '',
        );
      }
    } catch (err: unknown) {
      if (err instanceof GitWorktreeError) {
        throw err;
      }
      throw new GitWorktreeError(
        `Worktree path "${resolvedWorktree}" is not a valid git worktree.`,
        'assertIsolatedWorktree',
        null,
        '',
      );
    }
  }
}
