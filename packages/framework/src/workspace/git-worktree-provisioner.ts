/**
 * Branch-backed Git worktree provisioner with CoW commit-seed checkout
 * acceleration and CoW build-cache seeding.
 *
 * Also hosts the shared internal CoW commit-seed checkout engine used by both
 * {@link GitWorktreeProvisioner} and {@link WorktreePool}.
 *
 * @module workspace/git-worktree-provisioner
 */

import { lstat, mkdir, readFile, rm } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { CowSeedCache, makeTreeRemovable } from '../util/cow.js';
import { ensureDir, exists } from '../util/fs.js';
import {
  checkoutDetachedTree,
  checkoutWorktreeWithCowSeed,
  getGitDirWorktreeLock,
  type CowWorktreeCheckoutOptions,
  type CowWorktreeCheckoutResult,
  type WorktreeCheckoutMode,
} from './cow-checkout.js';
import {
  canonicalPath,
  runGitInCwd,
  runGitStatusCode,
  runGitWithGitDir,
} from './git-exec.js';
import {
  GitWorktreeError,
  type GitWorktreeDiffEntry,
  type GitWorktreeProvisionerOptions,
  type GitWorktreeSession,
  type PrepareGitWorktreeOptions,
  type WorktreeCheckoutStrategy,
} from './types.js';

export {
  checkoutDetachedTree,
  checkoutWorktreeWithCowSeed,
  type CowWorktreeCheckoutOptions,
  type CowWorktreeCheckoutResult,
  type WorktreeCheckoutMode,
};

const DEFAULT_COMMIT_AUTHOR_NAME = 'Agent';
const DEFAULT_COMMIT_AUTHOR_EMAIL = 'agent@local';

const ignore = (): undefined => undefined;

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
  private readonly defaultAuthor: AuthorIdentity;

  constructor(options?: GitWorktreeProvisionerOptions) {
    this.defaultAuthor = {
      name: options?.defaultCommitAuthorName ?? DEFAULT_COMMIT_AUTHOR_NAME,
      email: options?.defaultCommitAuthorEmail ?? DEFAULT_COMMIT_AUTHOR_EMAIL,
    };
  }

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
          name: options.commitAuthorName ?? this.defaultAuthor.name,
          email: options.commitAuthorEmail ?? this.defaultAuthor.email,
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
    const sessionAuthor = this.sessionAuthors.get(canonicalWt);
    const authorName = author?.name ?? sessionAuthor?.name ?? this.defaultAuthor.name;
    const authorEmail = author?.email ?? sessionAuthor?.email ?? this.defaultAuthor.email;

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
