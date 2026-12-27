import { afterEach, describe, expect, it } from 'vitest';
import { mkdir, mkdtemp, readdir, readFile, realpath, rm, stat, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  canonicalPath,
  CowSeedCache,
  GitWorktreeError,
  makeTreeRemovable,
  runGitInCwd,
  runGitStatusCode,
  runGitWithGitDir,
  WorktreeManager,
} from '@cadre-dev/workspace';
import { toGitWorktreeError } from '../src/git.js';

const tempDirs: string[] = [];
async function makeTempDir(prefix = 'cadre-wt-test-'): Promise<string> {
  const dir = await realpath(await mkdtemp(join(tmpdir(), prefix)));
  tempDirs.push(dir);
  return dir;
}

async function initRepo(dir: string): Promise<string> {
  await mkdir(dir, { recursive: true });
  await runGitInCwd(dir, ['init', '-b', 'main']);
  await writeFile(join(dir, 'README.md'), 'hello\n');
  await runGitInCwd(dir, ['add', '.']);
  await runGitInCwd(dir, ['commit', '-m', 'init'], {
    GIT_AUTHOR_NAME: 'Test',
    GIT_AUTHOR_EMAIL: 'test@local',
    GIT_COMMITTER_NAME: 'Test',
    GIT_COMMITTER_EMAIL: 'test@local',
  });
  const { stdout } = await runGitInCwd(dir, ['rev-parse', 'HEAD']);
  return stdout.trim();
}

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await makeTreeRemovable(dir);
    await rm(dir, { recursive: true, force: true }).catch(() => undefined);
  }
});

describe('workspace/git helpers', () => {
  it('wraps failing git commands in GitWorktreeError and resolves canonical paths', async () => {
    const dir = await makeTempDir();
    await expect(runGitInCwd(dir, ['rev-parse', 'HEAD'])).rejects.toThrow(GitWorktreeError);
    await expect(runGitWithGitDir(join(dir, 'missing.git'), ['rev-parse', 'HEAD'])).rejects.toThrow(GitWorktreeError);
    expect(await runGitStatusCode(dir, ['rev-parse', 'HEAD'])).not.toBe(0);

    const existing = new GitWorktreeError('msg', 'cmd', 128, 'err');
    expect(toGitWorktreeError('cmd', existing)).toBe(existing);
    expect(toGitWorktreeError('cmd', new Error('boom')).exitCode).toBeNull();

    expect(await canonicalPath(join(dir, 'nonexistent'))).toBe(join(dir, 'nonexistent'));
  });
});

describe('WorktreeManager', () => {
  it('acquires detached leases with build cache hydration, supports concurrent leases, and cleans up on failure', async () => {
    const root = await makeTempDir();
    const repoDir = join(root, 'repo');
    const stateDir = join(root, 'state');
    const headSha = await initRepo(repoDir);

    // Pre-populate a build cache seed under <stateDir>/cache-seeds
    const seedSrc = join(root, 'seed-src');
    await mkdir(seedSrc, { recursive: true });
    await writeFile(join(seedSrc, 'deps.bin'), 'cached-artifact');
    const seedCache = new CowSeedCache(join(stateDir, 'cache-seeds'));
    await seedCache.promoteFrom('cargo', 'key-1', seedSrc, { cloneOptions: { fallbackToCopy: true } });

    const manager = new WorktreeManager({ gitDir: repoDir, stateDir, runId: 'det-run' });

    // Invalid leaseId rejected
    await expect(manager.acquireDetached(headSha, { leaseId: '../bad' })).rejects.toThrow(/Invalid worktree leaseId/);

    // Nonexistent commit fails cleanly and leaves no active lease
    await expect(manager.acquireDetached('0000000000000000000000000000000000000000')).rejects.toThrow(GitWorktreeError);

    // Concurrent detached leases with cacheSeed
    const [l1, l2] = await Promise.all([
      manager.acquireDetached(headSha, {
        leaseId: 'lease-a',
        cacheKey: 'key-1',
        cacheSeed: { envVar: 'CARGO_TARGET_DIR', seedSubdir: 'cargo', lockfiles: [] },
      }),
      manager.acquireDetached(headSha, { leaseId: 'lease-b' }),
    ]);

    expect(l1.cacheDir).toBeDefined();
    expect(l1.env['CARGO_TARGET_DIR']).toBe(l1.cacheDir);
    if (process.platform !== 'win32') {
      expect(await readFile(join(l1.cacheDir!, 'deps.bin'), 'utf8')).toBe('cached-artifact');
    }
    expect(await readFile(join(l2.path, 'README.md'), 'utf8')).toBe('hello\n');

    // dispose() preserves runWorktreesDir while leases are active
    await manager.dispose();
    expect(await stat(l1.path).then(() => true, () => false)).toBe(true);

    // release() is idempotent
    await l1.release();
    await l1.release();
    await l2.release();

    await manager[Symbol.asyncDispose]();
    expect(await stat(manager.runWorktreesDir).then(() => true, () => false)).toBe(false);
  });

  it('prepares branches (new, resume, re-checkout existing), commits with excludePaths, and returns null when clean', async () => {
    const root = await makeTempDir();
    const repoDir = join(root, 'repo');
    const stateDir = join(root, 'state');
    const headSha = await initRepo(repoDir);

    const manager = new WorktreeManager({
      gitDir: repoDir,
      stateDir,
      runId: 'branch-run',
      checkoutStrategy: 'git-worktree',
    });

    const session = await manager.prepareBranch({ branchName: 'feat/test', baseRef: headSha });
    expect(session.usedCowCheckout).toBe(false);

    // Clean worktree -> commitChanges returns null
    expect(await manager.commitChanges(session.worktreePath, 'empty')).toBeNull();

    // Commit with excludePaths leaves excluded file unstaged
    await writeFile(join(session.worktreePath, 'keep.txt'), 'kept\n');
    await writeFile(join(session.worktreePath, 'skip.txt'), 'skipped\n');
    const sha = await manager.commitChanges(session.worktreePath, 'add kept', ['skip.txt']);
    expect(sha).toMatch(/^[0-9a-f]{40}$/);

    // Resume existing branch worktree
    const resumed = await manager.prepareBranch({
      branchName: 'feat/test',
      worktreePath: session.worktreePath,
      resume: true,
    });
    expect(resumed.baseCommitSha).toBe(sha);

    // Non-resume on existing branch + existing dir re-provisions cleanly
    const rechecked = await manager.prepareBranch({
      branchName: 'feat/test',
      worktreePath: session.worktreePath,
      resume: false,
    });
    expect(rechecked.branchName).toBe('feat/test');

    await manager.remove(session.worktreePath);
    await manager.dispose();
  });

  it('isolates private repos, auto-validates .git pointer tampering, prunes orphans, and cleans temp index/dispose dirs (#584)', async () => {
    const root = await makeTempDir();
    const repoDir = join(root, 'repo');
    const stateDir = join(root, 'state');
    const headSha = await initRepo(repoDir);

    const manager = new WorktreeManager({ gitDir: repoDir, stateDir, runId: 'priv-run' });

    const text = await manager.withPrivate(headSha, async (wt) => {
      await wt.validate();
      return readFile(join(wt.path, 'README.md'), 'utf8');
    });
    expect(text).toBe('hello\n');

    // No temp .index-* files leaked under checkout-seeds/commits
    const commitSeedsDir = join(stateDir, 'checkout-seeds', 'commits');
    const seedEntries = await readdir(commitSeedsDir).catch(() => [] as string[]);
    expect(seedEntries.some((e) => e.startsWith('.index-'))).toBe(false);

    // Auto-validation detects .git pointer tampering even when callback does NOT call wt.validate()
    await expect(
      manager.withPrivate(headSha, async (wt) => {
        const dotGit = join(wt.path, '.git');
        await rm(dotGit, { force: true });
        await writeFile(dotGit, 'gitdir: /evil\n');
        return 'sneaky';
      }),
    ).rejects.toThrow(GitWorktreeError);

    // Auto-validation also throws GitWorktreeError when .git pointer is deleted
    await expect(
      manager.withPrivate(headSha, async (wt) => {
        await rm(join(wt.path, '.git'), { force: true });
      }),
    ).rejects.toThrow(GitWorktreeError);

    // Crash-recovery pruneOrphans() removes leftover private-* and orphan leases while preserving active leases and branch-* sessions
    const activeLease = await manager.acquireDetached(headSha, { leaseId: 'active-lease' });
    const branchSession = await manager.prepareBranch({ branchName: 'feat/keep-me', baseRef: headSha });
    const orphanPrivate = join(manager.runWorktreesDir, 'private-crashed-123');
    const orphanLease = join(manager.runWorktreesDir, 'lease-crashed-456');
    await mkdir(orphanPrivate, { recursive: true });
    await mkdir(orphanLease, { recursive: true });

    const pruned = await manager.pruneOrphans();
    expect(pruned.sort()).toEqual([orphanLease, orphanPrivate].sort());
    expect(await stat(orphanPrivate).then(() => true, () => false)).toBe(false);
    expect(await stat(orphanLease).then(() => true, () => false)).toBe(false);
    expect(await stat(activeLease.path).then(() => true, () => false)).toBe(true);
    expect(await stat(branchSession.worktreePath).then(() => true, () => false)).toBe(true);

    // Default dispose() preserves seeds; dispose({ removeSeeds: true }) cleans entire stateDir
    await activeLease.release();
    await manager.remove(branchSession.worktreePath);
    await manager.dispose();
    expect(await stat(join(stateDir, 'worktrees')).then(() => true, () => false)).toBe(false);
    expect(await stat(join(stateDir, 'checkout-seeds')).then(() => true, () => false)).toBe(true);

    await manager.dispose({ removeSeeds: true });
    expect(await stat(stateDir).then(() => true, () => false)).toBe(false);
  });
});
