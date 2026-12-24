import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import {
  chmod,
  lstat,
  mkdir,
  readFile,
  readlink,
  readdir,
  rm,
  symlink,
  writeFile,
} from 'node:fs/promises';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { afterAll, afterEach, describe, expect, it, vi } from 'vitest';
import {
  CowSeedCache,
  GitWorktreeError,
  GitWorktreeProvisioner,
  PrivateWorktreePool,
  WorktreePool,
  cloneDirCow,
  computeCacheSeedKey,
  hashLockfiles,
  makeTreeRemovable,
  sanitizeClonedSeedTree,
  type WorkspaceCacheSeedSpec,
} from '@cadre-dev/framework/workspace';

const execFileAsync = promisify(execFile);

const SCRATCH_ROOT = join(process.cwd(), '.cadre', 'workspace-tests');
const createdDirs: string[] = [];

const IS_APFS_MACOS = process.platform === 'darwin';

async function makeTempDir(label: string): Promise<string> {
  const dir = join(SCRATCH_ROOT, `${label}-${randomUUID().slice(0, 8)}`);
  await mkdir(dir, { recursive: true });
  createdDirs.push(dir);
  return dir;
}

async function git(cwd: string, args: readonly string[]): Promise<string> {
  const { stdout } = await execFileAsync('git', ['-C', cwd, ...args], {
    encoding: 'utf8',
    env: {
      ...process.env,
      GIT_CONFIG_GLOBAL: '/dev/null',
      GIT_CONFIG_NOSYSTEM: '1',
      GIT_TERMINAL_PROMPT: '0',
    },
  });
  return stdout.trim();
}

async function createTestRepo(
  label: string,
  options?: { empty?: boolean; withSymlink?: boolean },
): Promise<{ repoRoot: string; gitDir: string; headSha: string }> {
  const root = await makeTempDir(label);
  const repoRoot = join(root, 'repo');
  await mkdir(repoRoot, { recursive: true });

  await git(repoRoot, ['init', '-b', 'main']);
  await git(repoRoot, ['config', 'user.name', 'Test User']);
  await git(repoRoot, ['config', 'user.email', 'test@example.com']);
  await git(repoRoot, ['config', 'commit.gpgsign', 'false']);

  if (options?.empty) {
    await git(repoRoot, ['commit', '--allow-empty', '-m', 'Empty initial commit']);
  } else {
    await mkdir(join(repoRoot, 'src', 'nested'), { recursive: true });
    await writeFile(join(repoRoot, 'README.md'), '# Sample Repo\nline 2\n', 'utf8');
    await writeFile(join(repoRoot, '.gitignore'), 'dist/\n', 'utf8');
    await writeFile(join(repoRoot, 'src', 'nested', 'app.ts'), 'export const value = 1;\n', 'utf8');
    await writeFile(join(repoRoot, 'script.sh'), '#!/bin/sh\necho hi\n', 'utf8');
    await chmod(join(repoRoot, 'script.sh'), 0o755);

    if (options?.withSymlink) {
      await symlink('README.md', join(repoRoot, 'README-link.md'));
    }

    await git(repoRoot, ['add', '-A']);
    await git(repoRoot, ['commit', '-m', 'Initial commit']);
  }

  const headSha = await git(repoRoot, ['rev-parse', 'HEAD']);
  return {
    repoRoot,
    gitDir: join(repoRoot, '.git'),
    headSha,
  };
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

describe('@cadre-dev/framework/workspace barrel exports', () => {
  it('re-exports CoW filesystem utilities alongside workspace classes', async () => {
    expect(typeof CowSeedCache).toBe('function');
    expect(typeof computeCacheSeedKey).toBe('function');
    expect(typeof hashLockfiles).toBe('function');
    expect(typeof sanitizeClonedSeedTree).toBe('function');
    expect(typeof cloneDirCow).toBe('function');
    expect(typeof makeTreeRemovable).toBe('function');

    const key = computeCacheSeedKey({
      toolchainVersion: '1.80.0',
      lockfileHashes: { 'Cargo.lock': 'abc123' },
      buildProfile: 'debug',
    });
    expect(key).toMatch(/^[0-9a-f]{64}$/);
  });
});

describe('GitWorktreeProvisioner', () => {
  it('creates a CoW-seeded worktree in auto mode, keeps git status clean, and isolates edits from seed & primary repo', async () => {
    const { repoRoot, headSha } = await createTestRepo('prov-cow-auto', { withSymlink: true });
    const baseDir = await makeTempDir('prov-base');
    const seedBaseDir = join(baseDir, '.cow-seeds');
    const provisioner = new GitWorktreeProvisioner();

    const session = await provisioner.prepareWorktree({
      repoRoot,
      runId: 'run-1',
      baseDir,
      branchPrefix: 'cadre',
      strategy: 'auto',
      seedBaseDir,
    });

    expect(session.runId).toBe('run-1');
    expect(session.branchName).toBe('cadre/run-1');
    expect(session.baseCommitSha).toBe(headSha);
    if (IS_APFS_MACOS) {
      expect(session.usedCowCheckout).toBe(true);
    }

    // Linked worktree has clean git status and matching tracked content, dotfiles, executable bit, and symlinks.
    const status = await git(session.worktreePath, ['status', '--porcelain']);
    expect(status).toBe('');
    expect(await readFile(join(session.worktreePath, 'README.md'), 'utf8')).toBe(
      '# Sample Repo\nline 2\n',
    );
    expect(await readFile(join(session.worktreePath, '.gitignore'), 'utf8')).toBe('dist/\n');
    expect(await readFile(join(session.worktreePath, 'src', 'nested', 'app.ts'), 'utf8')).toBe(
      'export const value = 1;\n',
    );
    const linkStat = await lstat(join(session.worktreePath, 'README-link.md'));
    expect(linkStat.isSymbolicLink()).toBe(true);
    expect(await readlink(join(session.worktreePath, 'README-link.md'))).toBe('README.md');

    // Editing inside the worktree must NOT mutate the cached commit seed or the primary repo.
    await writeFile(join(session.worktreePath, 'README.md'), '# Mutated in worktree\n', 'utf8');
    const seedCommitDir = join(seedBaseDir, 'commits', headSha);
    expect(await readFile(join(seedCommitDir, 'README.md'), 'utf8')).toBe(
      '# Sample Repo\nline 2\n',
    );
    expect(await readFile(join(repoRoot, 'README.md'), 'utf8')).toBe('# Sample Repo\nline 2\n');

    // Second worktree from the same commit reuses the warm commit seed.
    const session2 = await provisioner.prepareWorktree({
      repoRoot,
      runId: 'run-2',
      baseDir,
      branchPrefix: 'cadre',
      strategy: 'auto',
      seedBaseDir,
    });
    if (IS_APFS_MACOS) {
      expect(session2.usedCowCheckout).toBe(true);
    }
    expect(await git(session2.worktreePath, ['status', '--porcelain'])).toBe('');
    expect(await readFile(join(session2.worktreePath, 'README.md'), 'utf8')).toBe(
      '# Sample Repo\nline 2\n',
    );

    await provisioner.removeWorktree(session, true);
    await provisioner.removeWorktree(session2, true);
  });

  it.runIf(IS_APFS_MACOS)('rejects a seed with extra ignored files and falls back to an exact checkout', async () => {
    const { repoRoot, headSha } = await createTestRepo('prov-cow-ignored');
    const baseDir = await makeTempDir('prov-cow-ignored-base');
    const seedBaseDir = join(baseDir, '.cow-seeds');
    const provisioner = new GitWorktreeProvisioner();
    const prepare = (runId: string, strategy: 'auto' | 'cow-seed') => provisioner.prepareWorktree({
      repoRoot, runId, baseDir, branchPrefix: 'cadre', strategy, seedBaseDir,
    });

    const seeded = await prepare('seeded', 'auto');
    expect(seeded.usedCowCheckout).toBe(true);
    await mkdir(join(seedBaseDir, 'commits', headSha, 'dist'));
    await writeFile(join(seedBaseDir, 'commits', headSha, 'dist', 'stale.js'), 'stale\n', 'utf8');

    await expect(prepare('strict', 'cow-seed')).rejects.toThrow(/dist\//);
    const fallback = await prepare('fallback', 'auto');
    expect(fallback.usedCowCheckout).toBe(false);
    await expect(lstat(join(fallback.worktreePath, 'dist'))).rejects.toThrow();
    expect(await git(fallback.worktreePath, ['status', '--porcelain', '--ignored'])).toBe('');

    await provisioner.removeWorktree(seeded, true);
    await provisioner.removeWorktree(fallback, true);
  });

  it('supports strategy: "git-worktree" without creating commit seeds', async () => {
    const { repoRoot, headSha } = await createTestRepo('prov-git-wt');
    const baseDir = await makeTempDir('prov-git-wt-base');
    const seedBaseDir = join(baseDir, '.cow-seeds');
    const provisioner = new GitWorktreeProvisioner();

    const session = await provisioner.prepareWorktree({
      repoRoot,
      runId: 'run-std',
      baseDir,
      branchPrefix: 'std',
      strategy: 'git-worktree',
      seedBaseDir,
    });

    expect(session.usedCowCheckout).toBe(false);
    expect(session.baseCommitSha).toBe(headSha);
    expect(await git(session.worktreePath, ['status', '--porcelain'])).toBe('');
    await expect(lstat(seedBaseDir)).rejects.toThrow();

    await provisioner.removeWorktree(session, true);
  });

  it('supports strategy: "cow-seed" and default CADRE commit author', async () => {
    const { repoRoot, headSha } = await createTestRepo('prov-cow-explicit');
    const baseDir = await makeTempDir('prov-cow-explicit-base');
    const provisioner = new GitWorktreeProvisioner();

    const session = await provisioner.prepareWorktree({
      repoRoot,
      runId: 'run-explicit-cow',
      baseDir,
      branchPrefix: 'cadre',
      strategy: 'cow-seed',
    });

    expect(session.baseCommitSha).toBe(headSha);
    if (IS_APFS_MACOS) {
      expect(session.usedCowCheckout).toBe(true);
    }
    expect(await git(session.worktreePath, ['status', '--porcelain'])).toBe('');

    await writeFile(join(session.worktreePath, 'added.txt'), 'hello\n', 'utf8');
    const sha = await provisioner.snapshotCheckpointCommit(session, 'Default author commit');
    expect(sha).toMatch(/^[0-9a-f]{40}$/);
    expect(await git(session.worktreePath, ['log', '-1', '--format=%an <%ae>'])).toBe(
      'Agent <agent@local>',
    );

    const customProvisioner = new GitWorktreeProvisioner({
      defaultCommitAuthorName: 'Custom Bot',
      defaultCommitAuthorEmail: 'bot@example.com',
    });
    await writeFile(join(session.worktreePath, 'added2.txt'), 'world\n', 'utf8');
    await customProvisioner.snapshotCheckpointCommit(session, 'Custom default author commit');
    expect(await git(session.worktreePath, ['log', '-1', '--format=%an <%ae>'])).toBe(
      'Custom Bot <bot@example.com>',
    );

    await provisioner.removeWorktree(session, true);
  });

  it('handles empty-tree commits gracefully during CoW checkout', async () => {
    const { repoRoot, headSha } = await createTestRepo('prov-empty', { empty: true });
    const baseDir = await makeTempDir('prov-empty-base');
    const provisioner = new GitWorktreeProvisioner();

    const session = await provisioner.prepareWorktree({
      repoRoot,
      runId: 'run-empty',
      baseDir,
      branchPrefix: 'cadre',
      strategy: 'auto',
    });

    expect(session.baseCommitSha).toBe(headSha);
    expect(await git(session.worktreePath, ['status', '--porcelain'])).toBe('');
    await provisioner.removeWorktree(session, true);
  });

  it('supports resume: true both by reattaching to an existing worktree and by recreating from an existing branch', async () => {
    const { repoRoot } = await createTestRepo('prov-resume');
    const baseDir = await makeTempDir('prov-resume-base');
    const provisioner = new GitWorktreeProvisioner();

    const initial = await provisioner.prepareWorktree({
      repoRoot,
      runId: 'run-resume',
      baseDir,
      branchPrefix: 'cadre',
      commitAuthorName: 'Custom Bot',
      commitAuthorEmail: 'bot@cadre.local',
    });

    await writeFile(join(initial.worktreePath, 'notes.txt'), 'checkpoint 1\n', 'utf8');
    const cp1 = await provisioner.snapshotCheckpointCommit(initial, 'Checkpoint 1');
    expect(cp1).toMatch(/^[0-9a-f]{40}$/);

    // Verify author configured on prepareWorktree was used.
    const authorLine = await git(initial.worktreePath, ['log', '-1', '--format=%an <%ae>']);
    expect(authorLine).toBe('Custom Bot <bot@cadre.local>');

    // 1. Resume while worktree path still exists -> reattach directly.
    const reattached = await provisioner.prepareWorktree({
      repoRoot,
      runId: 'run-resume',
      baseDir,
      branchPrefix: 'cadre',
      resume: true,
    });
    expect(reattached.worktreePath).toBe(initial.worktreePath);
    expect(reattached.branchName).toBe('cadre/run-resume');
    expect(reattached.usedCowCheckout).toBe(false);
    expect(await readFile(join(reattached.worktreePath, 'notes.txt'), 'utf8')).toBe(
      'checkpoint 1\n',
    );

    // 2. Remove worktree while keeping branch, then resume -> recreates from existing branch!
    await provisioner.removeWorktree(reattached, false);
    const recreated = await provisioner.prepareWorktree({
      repoRoot,
      runId: 'run-resume',
      baseDir,
      branchPrefix: 'cadre',
      resume: true,
      strategy: 'auto',
    });
    expect(recreated.branchName).toBe('cadre/run-resume');
    if (IS_APFS_MACOS) {
      expect(recreated.usedCowCheckout).toBe(true);
    }
    expect(await readFile(join(recreated.worktreePath, 'notes.txt'), 'utf8')).toBe(
      'checkpoint 1\n',
    );
    expect(await git(recreated.worktreePath, ['rev-parse', 'HEAD'])).toBe(cp1);

    await provisioner.removeWorktree(recreated, true);

    // 3. Resume on a non-worktree directory throws GitWorktreeError.
    const bogusDir = join(baseDir, 'run-bogus');
    await mkdir(bogusDir, { recursive: true });
    await expect(
      provisioner.prepareWorktree({
        repoRoot,
        runId: 'run-bogus',
        baseDir,
        branchPrefix: 'cadre',
        resume: true,
      }),
    ).rejects.toBeInstanceOf(GitWorktreeError);
  });

  it('supports snapshotCheckpointCommit, collectDiffSummary (committed + unstaged + untracked), rollbackToCommit, and removeWorktree', async () => {
    const { repoRoot, headSha } = await createTestRepo('prov-lifecycle');
    const baseDir = await makeTempDir('prov-lifecycle-base');
    const provisioner = new GitWorktreeProvisioner();

    const session = await provisioner.prepareWorktree({
      repoRoot,
      runId: 'run-life',
      baseDir,
      branchPrefix: 'cadre',
    });

    // Clean worktree returns null checkpoint.
    expect(await provisioner.snapshotCheckpointCommit(session, 'No-op')).toBeNull();

    // Committed change.
    await writeFile(join(session.worktreePath, 'README.md'), '# Sample Repo\nline 2 updated\nline 3\n', 'utf8');
    const cpSha = await provisioner.snapshotCheckpointCommit(session, 'Update README', {
      name: 'Override Author',
      email: 'override@local',
    });
    expect(cpSha).toBeTruthy();
    expect(await git(session.worktreePath, ['log', '-1', '--format=%an <%ae>'])).toBe(
      'Override Author <override@local>',
    );

    // Unstaged modification + untracked file.
    await writeFile(
      join(session.worktreePath, 'src', 'nested', 'app.ts'),
      'export const value = 42;\nexport const extra = true;\n',
      'utf8',
    );
    await writeFile(join(session.worktreePath, 'untracked.txt'), 'alpha\nbeta\n', 'utf8');

    const diffEntries = await provisioner.collectDiffSummary(session);
    expect(diffEntries.map((e) => e.path)).toEqual([
      'README.md',
      'src/nested/app.ts',
      'untracked.txt',
    ]);

    const readmeDiff = diffEntries.find((e) => e.path === 'README.md')!;
    expect(readmeDiff.addedLines).toBe(2);
    expect(readmeDiff.deletedLines).toBe(1);
    expect(readmeDiff.addedContent).toBe('line 2 updated\nline 3');

    const appDiff = diffEntries.find((e) => e.path === 'src/nested/app.ts')!;
    expect(appDiff.addedLines).toBe(2);
    expect(appDiff.deletedLines).toBe(1);

    const untrackedDiff = diffEntries.find((e) => e.path === 'untracked.txt')!;
    expect(untrackedDiff.addedLines).toBe(2);
    expect(untrackedDiff.deletedLines).toBe(0);
    expect(untrackedDiff.addedContent).toBe('alpha\nbeta\n');

    // Primary repo must still be completely untouched.
    expect(await git(repoRoot, ['rev-parse', 'HEAD'])).toBe(headSha);
    expect(await git(repoRoot, ['status', '--porcelain'])).toBe('');

    // Rollback to baseCommitSha restores files and removes untracked files.
    await provisioner.rollbackToCommit(session, session.baseCommitSha);
    expect(await git(session.worktreePath, ['rev-parse', 'HEAD'])).toBe(headSha);
    expect(await git(session.worktreePath, ['status', '--porcelain'])).toBe('');
    await expect(lstat(join(session.worktreePath, 'untracked.txt'))).rejects.toThrow();

    // Even with a read-only nested directory inside the worktree, removeWorktree cleans it up.
    const readonlyDir = join(session.worktreePath, 'ro-dir');
    await mkdir(readonlyDir, { recursive: true });
    await writeFile(join(readonlyDir, 'locked.txt'), 'locked', 'utf8');
    await chmod(readonlyDir, 0o500);

    await provisioner.removeWorktree(session, true);
    await expect(lstat(session.worktreePath)).rejects.toThrow();

    // Branch was deleted.
    const branches = await git(repoRoot, ['branch', '--list', session.branchName]);
    expect(branches).toBe('');

    // Refuses to remove primary repoRoot.
    await expect(
      provisioner.removeWorktree({
        ...session,
        worktreePath: session.repoRoot,
      }),
    ).rejects.toBeInstanceOf(GitWorktreeError);
  });

  it('promotes and seeds CoW build caches while stripping lockfiles', async () => {
    const root = await makeTempDir('prov-build-cache');
    const seedRootDir = join(root, 'seeds');
    const sourceDir = join(root, 'source-cache');
    const destDir = join(root, 'dest-cache');
    await mkdir(join(sourceDir, 'deps'), { recursive: true });
    await mkdir(destDir, { recursive: true });

    await writeFile(join(sourceDir, 'deps', 'artifact.rlib'), 'compiled-bytes', 'utf8');
    await writeFile(join(sourceDir, '.cargo-lock'), 'lock', 'utf8');

    const provisioner = new GitWorktreeProvisioner();
    const promoted = await provisioner.promoteBuildCache(
      seedRootDir,
      'cargo-target',
      'key-abc',
      sourceDir,
      ['.cargo-lock'],
    );
    if (IS_APFS_MACOS) {
      expect(promoted).toBe(true);
    }

    const seeded = await provisioner.seedBuildCache(
      seedRootDir,
      'cargo-target',
      'key-abc',
      destDir,
      ['.cargo-lock'],
    );
    if (IS_APFS_MACOS) {
      expect(seeded).toBe(true);
      expect(await readFile(join(destDir, 'deps', 'artifact.rlib'), 'utf8')).toBe('compiled-bytes');
      await expect(lstat(join(destDir, '.cargo-lock'))).rejects.toThrow();

      // Mutating destDir does not affect the seed.
      await writeFile(join(destDir, 'deps', 'artifact.rlib'), 'mutated', 'utf8');
      const seedArtifact = join(seedRootDir, 'cargo-target', 'key-abc', 'deps', 'artifact.rlib');
      expect(await readFile(seedArtifact, 'utf8')).toBe('compiled-bytes');
    }
  });
});

describe('PrivateWorktreePool', () => {
  it('shares a warm seed but never refs, writable files or parent history, and retires superseded bases', async () => {
    const { repoRoot, gitDir, headSha } = await createTestRepo('private');
    const stateDir = await makeTempDir('private-state');
    const first = { commit: headSha, tree: await git(repoRoot, ['rev-parse', 'HEAD^{tree}']) };
    await git(repoRoot, ['commit', '--allow-empty', '-m', 'Second']);
    const second = { commit: await git(repoRoot, ['rev-parse', 'HEAD']), tree: first.tree };
    const pool = await PrivateWorktreePool.open({ gitDir, stateDir });
    const poolRoot = async () => join(stateDir, (await readdir(stateDir)).find(name => name.startsWith('cadre-pool-'))!);
    const seeds = async () => (await readdir(await poolRoot())).filter(name => name.startsWith('seed-'));
    await pool.checkout(second, async a => {
      if (IS_APFS_MACOS) expect(a.usedCowCheckout).toBe(true);
      await expect(git(a.path, ['cat-file', '-t', headSha])).rejects.toThrow();
      await git(a.path, ['update-ref', 'refs/heads/private', second.commit]);
      await writeFile(join(a.path, 'README.md'), 'edited');
      await pool.checkout(second, async b => {
        expect(b.path).not.toBe(a.path);
        expect(await git(b.path, ['branch', '--list', 'private'])).toBe('');
        expect(await readFile(join(b.path, 'README.md'), 'utf8')).toContain('Sample Repo');
        expect(await seeds()).toHaveLength(1);
      });
      await pool.checkout(first, async () => {
        expect(await seeds()).toHaveLength(2);
      });
      expect(await readFile(join(a.path, 'README.md'), 'utf8')).toBe('edited');
    });
    expect(await git(repoRoot, ['branch', '--list', 'private'])).toBe('');
    const warm = await seeds();
    expect(warm).toHaveLength(1);
    const seed = join(await poolRoot(), warm[0], 'commits', first.commit);
    const before = await lstat(seed);
    await pool.checkout(first, async () => {
      expect((await lstat(seed)).ino).toBe(before.ino);
    });
    await pool.dispose();
    await expect(readdir(stateDir)).rejects.toMatchObject({ code: 'ENOENT' });
  });

  it('cleans up failed transfers and callbacks, rejects tampered metadata and drains on close', async () => {
    const { repoRoot, gitDir, headSha } = await createTestRepo('private-close');
    const stateDir = await makeTempDir('private-close-state');
    const rev = { commit: headSha, tree: await git(repoRoot, ['rev-parse', 'HEAD^{tree}']) };
    const pool = await PrivateWorktreePool.open({ gitDir, stateDir });
    const poolRoot = async () => join(stateDir, (await readdir(stateDir)).find(name => name.startsWith('cadre-pool-'))!);
    vi.stubEnv('GIT_INDEX_FILE', join(gitDir, 'index'));
    try {
      await expect(pool.checkout(rev, async () => {})).rejects.toThrow(/GIT_INDEX_FILE/);
    } finally {
      vi.unstubAllEnvs();
    }
    await expect(pool.checkout({ ...rev, commit: '0'.repeat(40) }, async () => {})).rejects.toThrow();
    await expect(pool.checkout({ ...rev, tree: headSha }, async () => {})).rejects.toThrow(/index/);
    await expect(pool.checkout(rev, async ({ path }) => {
      await writeFile(join(path, '.git'), 'gitdir: missing\n');
    })).rejects.toThrow(/lease metadata/);
    await expect(pool.checkout(rev, async () => { throw new Error('stopped'); })).rejects.toThrow('stopped');
    expect((await readdir(await poolRoot())).some(name => name.startsWith('lease-'))).toBe(false);
    const pending = pool.checkout(rev, async ({ path }) => readFile(join(path, 'README.md'), 'utf8'));
    const closed = pool.dispose();
    await expect(pool.checkout(rev, async () => {})).rejects.toThrow(/closed/);
    await expect(pending).resolves.toContain('Sample Repo');
    await closed;
    await pool.dispose();
    await expect(readdir(stateDir)).rejects.toMatchObject({ code: 'ENOENT' });
  });

  it('scopes crash recovery to pool directories and does not follow a redirected scratch root', async () => {
    const stateDir = await makeTempDir('private-crash');
    const other = await makeTempDir('private-unrelated');
    const marker = join(other, 'cadre-pool-abc123');
    await mkdir(marker);
    const orphan = join(stateDir, 'cadre-pool-abc123', 'lease-leftover');
    await mkdir(orphan, { recursive: true });
    await mkdir(join(stateDir, 'unrelated'));
    await symlink(other, join(stateDir, 'cadre-pool-xyz123'));
    const { gitDir } = await createTestRepo('private-live');
    const live = await PrivateWorktreePool.open({ gitDir, stateDir });
    const active = (await readdir(stateDir)).filter(name => /^cadre-pool-[a-zA-Z0-9]{6}$/.test(name) && name !== 'cadre-pool-xyz123');
    expect(active).toHaveLength(1);
    const liveDirectory = join(stateDir, active[0]);
    const second = await PrivateWorktreePool.open({ gitDir, stateDir });
    const remaining = await readdir(stateDir);
    expect(remaining).toContain('cadre-pool-xyz123');
    expect(remaining).toContain('unrelated');
    expect(remaining.filter(name => /^cadre-pool-[a-zA-Z0-9]{6}$/.test(name))).toHaveLength(3);
    await second.dispose();
    expect((await lstat(liveDirectory)).isDirectory()).toBe(true);
    await live.dispose();
    expect((await readdir(stateDir)).sort()).toEqual(['cadre-pool-xyz123', 'unrelated']);
    await symlink(other, join(stateDir, 'redirected'));
    await expect(PrivateWorktreePool.open({ gitDir, stateDir: join(stateDir, 'redirected') })).rejects.toThrow(/Invalid workspace/);
    expect((await lstat(marker)).isDirectory()).toBe(true);
    await expect(readdir(orphan)).rejects.toMatchObject({ code: 'ENOENT' });
  });
});

describe('WorktreePool', () => {
  it('acquires a CoW detached worktree lease with clean git status and releases both checkout and git admin dir', async () => {
    const { gitDir, headSha } = await createTestRepo('pool-acquire');
    const stateDir = await makeTempDir('pool-state');

    const pool = new WorktreePool({
      gitDir,
      stateDir,
      runId: 'run-pool-1',
    });

    expect(pool.checkoutStrategy).toBe('auto');

    const lease = await pool.acquire(headSha, { leaseId: 'lease-alpha' });
    expect(lease.leaseId).toBe('lease-alpha');
    expect(lease.baseCommit).toBe(headSha);
    if (IS_APFS_MACOS) {
      expect(lease.usedCowCheckout).toBe(true);
    }

    expect(await git(lease.path, ['status', '--porcelain'])).toBe('');
    expect(await git(lease.path, ['rev-parse', 'HEAD'])).toBe(headSha);
    expect(await readFile(join(lease.path, 'README.md'), 'utf8')).toBe('# Sample Repo\nline 2\n');

    // Release cleans up lease dir and matching <gitDir>/worktrees admin entry (and is idempotent).
    await lease.release();
    await lease.release();

    await expect(lstat(lease.leaseRoot)).rejects.toThrow();
    const remainingAdmin = await readdir(join(gitDir, 'worktrees')).catch(() => []);
    expect(remainingAdmin).toEqual([]);
  });

  it('supports checkoutStrategy: "git-worktree" and rejects invalid leaseId', async () => {
    const { gitDir, headSha } = await createTestRepo('pool-std');
    const stateDir = await makeTempDir('pool-std-state');

    const pool = new WorktreePool({
      gitDir,
      stateDir,
      runId: 'run-std',
      checkoutStrategy: 'git-worktree',
    });

    await expect(pool.acquire(headSha, { leaseId: '../bad' })).rejects.toThrow(
      /Invalid worktree leaseId/,
    );

    const lease = await pool.acquire(headSha);
    expect(lease.usedCowCheckout).toBe(false);
    expect(await git(lease.path, ['status', '--porcelain'])).toBe('');
    await lease.release();
  });

  it.each(['auto', 'git-worktree'] as const)('acquires an exact tree with %s without checking out the base', async (checkoutStrategy) => {
    const { repoRoot, gitDir, headSha } = await createTestRepo('pool-exact-tree', { withSymlink: true });
    const stateDir = await makeTempDir('pool-exact-state');
    await git(repoRoot, ['rm', '-r', 'src']);
    await writeFile(join(repoRoot, 'README.md'), 'Tree-only update\n');
    await git(repoRoot, ['add', 'README.md']);
    const initialTreeOid = await git(repoRoot, ['write-tree']);
    const baseTreeOid = await git(repoRoot, ['rev-parse', 'HEAD^{tree}']);
    await git(repoRoot, ['read-tree', baseTreeOid]);
    const hook = join(gitDir, 'hooks', 'post-checkout');
    await git(repoRoot, ['config', 'core.hooksPath', join(gitDir, 'hooks')]);
    await writeFile(hook, '#!/bin/sh\nmkdir -p dist\nprintf hook > dist/from-hook\n', { mode: 0o755 });

    const pool = new WorktreePool({ gitDir, stateDir, runId: 'run-exact', checkoutStrategy });
    const first = await pool.acquire(headSha, { initialTreeOid });
    try {
      expect(await git(first.path, ['rev-parse', 'HEAD'])).toBe(headSha);
      expect(await git(first.path, ['write-tree'])).toBe(initialTreeOid);
      expect(await git(first.path, ['diff', '--name-only'])).toBe('');
      expect(await git(first.path, ['diff', '--cached', '--name-only'])).toBe('README.md\nsrc/nested/app.ts');
      expect(await readFile(join(first.path, 'README.md'), 'utf8')).toBe('Tree-only update\n');
      expect(await readlink(join(first.path, 'README-link.md'))).toBe('README.md');
      await expect(lstat(join(first.path, 'src'))).rejects.toMatchObject({ code: 'ENOENT' });
      await expect(lstat(join(first.path, 'dist'))).rejects.toMatchObject({ code: 'ENOENT' });
      await expect(lstat(join(stateDir, 'checkout-seeds', 'commits', headSha))).rejects.toMatchObject({ code: 'ENOENT' });

      await writeFile(join(first.path, 'README.md'), 'Private edit\n');
      const second = await pool.acquire(headSha, { initialTreeOid });
      try {
        expect(await readFile(join(second.path, 'README.md'), 'utf8')).toBe('Tree-only update\n');
        if (checkoutStrategy === 'auto' && IS_APFS_MACOS) {
          expect(first.usedCowCheckout).toBe(true);
          expect(second.usedCowCheckout).toBe(true);
        }
      } finally {
        await second.release();
      }
    } finally {
      await first.release();
    }
    expect(await git(repoRoot, ['rev-parse', 'HEAD'])).toBe(headSha);
    expect(await git(repoRoot, ['write-tree'])).toBe(baseTreeOid);
    expect(await readFile(join(repoRoot, 'README.md'), 'utf8')).toBe('Tree-only update\n');
  });

  it('cleans up a rejected exact-tree lease and can then lease an empty tree', async () => {
    const { gitDir, headSha, repoRoot } = await createTestRepo('pool-empty-tree');
    const stateDir = await makeTempDir('pool-empty-tree-state');
    const pool = new WorktreePool({ gitDir, stateDir, runId: 'run-exact-empty' });
    const leaseId = 'retryable';

    await expect(pool.acquire(headSha, { leaseId, initialTreeOid: headSha })).rejects.toThrow('is not a Git tree');
    await expect(lstat(join(pool.runWorktreesDir, leaseId))).rejects.toMatchObject({ code: 'ENOENT' });
    await git(repoRoot, ['rm', '-r', '.']);
    const initialTreeOid = await git(repoRoot, ['write-tree']);
    const lease = await pool.acquire(headSha, { leaseId, initialTreeOid });
    try {
      expect(await readdir(lease.path)).toEqual(['.git']);
      expect(await git(lease.path, ['write-tree'])).toBe(initialTreeOid);
    } finally {
      await lease.release();
    }
  });

  it('promotes a build cache seed and CoW-clones it on subsequent acquire with envVar and stripPaths', async () => {
    const { gitDir, headSha } = await createTestRepo('pool-cache');
    const stateDir = await makeTempDir('pool-cache-state');

    const pool = new WorktreePool({
      gitDir,
      stateDir,
      runId: 'run-cache',
    });

    const cacheSeed: WorkspaceCacheSeedSpec = {
      envVar: 'CARGO_TARGET_DIR',
      seedSubdir: 'cargo-target',
      lockfiles: ['Cargo.lock'],
      stripPaths: ['.cargo-lock'],
    };

    const cacheKey = computeCacheSeedKey({
      toolchainVersion: 'rustc-1.82.0',
      lockfileHashes: { 'Cargo.lock': 'deadbeef' },
      buildProfile: 'test',
    });

    // Warm up a first lease and populate its private cache.
    const lease1 = await pool.acquire(headSha, { cacheSeed, cacheKey });
    expect(lease1.cacheDir).toBeDefined();
    expect(lease1.env['CARGO_TARGET_DIR']).toBe(lease1.cacheDir);

    await mkdir(join(lease1.cacheDir!, 'debug'), { recursive: true });
    await writeFile(join(lease1.cacheDir!, 'debug', 'libapp.rlib'), 'cached-lib', 'utf8');
    await writeFile(join(lease1.cacheDir!, '.cargo-lock'), 'should-be-stripped', 'utf8');

    const promoted = await pool.promoteSeed(lease1.cacheDir!, cacheKey, cacheSeed);
    if (IS_APFS_MACOS) {
      expect(promoted).toBe(true);
    }
    await lease1.release();

    // Acquire a second lease with the same cacheKey -> receives CoW-seeded cache without `.cargo-lock`.
    const lease2 = await pool.acquire(headSha, { cacheSeed, cacheKey });
    expect(lease2.env['CARGO_TARGET_DIR']).toBe(lease2.cacheDir);
    if (IS_APFS_MACOS) {
      expect(await readFile(join(lease2.cacheDir!, 'debug', 'libapp.rlib'), 'utf8')).toBe(
        'cached-lib',
      );
      await expect(lstat(join(lease2.cacheDir!, '.cargo-lock'))).rejects.toThrow();

      // Mutating lease2's cache does not mutate the seed store.
      await writeFile(join(lease2.cacheDir!, 'debug', 'libapp.rlib'), 'lease2-only', 'utf8');
      expect(
        await readFile(
          join(pool.cacheSeedsDir, 'cargo-target', cacheKey, 'debug', 'libapp.rlib'),
          'utf8',
        ),
      ).toBe('cached-lib');
    }
    await lease2.release();
  });

  it('cleanupOrphans removes only inactive leases for this runId without touching active leases, other runs, or operator worktrees', async () => {
    const { repoRoot, gitDir, headSha } = await createTestRepo('pool-orphans');
    const stateDir = await makeTempDir('pool-orphans-state');
    const operatorBase = await makeTempDir('pool-operator-wt');
    const operatorWtPath = join(operatorBase, 'operator-wt');

    // Create an operator worktree outside stateDir.
    await git(repoRoot, ['worktree', 'add', '--detach', operatorWtPath, headSha]);

    // Create a lease belonging to a different run.
    const otherRunPool = new WorktreePool({
      gitDir,
      stateDir,
      runId: 'run-other',
    });
    const otherRunLease = await otherRunPool.acquire(headSha, { leaseId: 'other-lease' });

    // Create an orphaned lease for 'run-target' using a previous pool instance (simulating crash).
    const crashedPool = new WorktreePool({
      gitDir,
      stateDir,
      runId: 'run-target',
    });
    const orphanedLease = await crashedPool.acquire(headSha, { leaseId: 'orphan-1' });

    // Also simulate a second orphan whose checkout dir was manually deleted leaving only its git admin entry.
    const orphanedAdminOnly = await crashedPool.acquire(headSha, { leaseId: 'orphan-admin' });
    await rm(orphanedAdminOnly.leaseRoot, { recursive: true, force: true });

    // Start a fresh pool for 'run-target' with one active lease.
    const currentPool = new WorktreePool({
      gitDir,
      stateDir,
      runId: 'run-target',
    });
    const activeLease = await currentPool.acquire(headSha, { leaseId: 'active-1' });

    const removedCount = await currentPool.cleanupOrphans();
    expect(removedCount).toBeGreaterThanOrEqual(2);

    // Orphaned lease & its admin entry are gone.
    await expect(lstat(orphanedLease.leaseRoot)).rejects.toThrow();

    // Active lease, other run's lease, and operator worktree are all completely intact!
    expect((await lstat(activeLease.path)).isDirectory()).toBe(true);
    expect(await git(activeLease.path, ['status', '--porcelain'])).toBe('');
    expect((await lstat(otherRunLease.path)).isDirectory()).toBe(true);
    expect(await git(otherRunLease.path, ['status', '--porcelain'])).toBe('');
    expect((await lstat(operatorWtPath)).isDirectory()).toBe(true);
    expect(await git(operatorWtPath, ['status', '--porcelain'])).toBe('');

    // Clean up remaining worktrees.
    await activeLease.release();
    await otherRunLease.release();
    await git(repoRoot, ['worktree', 'remove', '--force', operatorWtPath]);
  });

  it('serializes concurrent cold-seed acquire calls and handles symlinked stateDir cleanly', async () => {
    const { gitDir, headSha } = await createTestRepo('pool-concurrent');
    const root = await makeTempDir('pool-concurrent-root');
    const realStateDir = join(root, 'real-state');
    const linkedStateDir = join(root, 'linked-state');
    await mkdir(realStateDir, { recursive: true });
    await symlink(realStateDir, linkedStateDir);

    const pool = new WorktreePool({
      gitDir,
      stateDir: linkedStateDir,
      runId: 'run-conc',
    });

    const leases = await Promise.all([
      pool.acquire(headSha, { leaseId: 'conc-1' }),
      pool.acquire(headSha, { leaseId: 'conc-2' }),
      pool.acquire(headSha, { leaseId: 'conc-3' }),
    ]);

    for (const lease of leases) {
      if (IS_APFS_MACOS) {
        expect(lease.usedCowCheckout).toBe(true);
      }
      expect(await git(lease.path, ['status', '--porcelain'])).toBe('');
      expect(await readFile(join(lease.path, 'README.md'), 'utf8')).toBe(
        '# Sample Repo\nline 2\n',
      );
    }

    // Verify cache promote + seed also works through symlinked stateDir.
    const cacheSeed: WorkspaceCacheSeedSpec = {
      envVar: 'BUILD_CACHE_DIR',
      seedSubdir: 'build',
      lockfiles: [],
      stripPaths: ['.lock'],
    };
    const sourceCache = join(linkedStateDir, 'tmp-src');
    await mkdir(sourceCache, { recursive: true });
    await writeFile(join(sourceCache, 'out.bin'), 'bin-data', 'utf8');
    await writeFile(join(sourceCache, '.lock'), 'lock', 'utf8');

    const promoted = await pool.promoteSeed(sourceCache, 'k1', cacheSeed);
    if (IS_APFS_MACOS) {
      expect(promoted).toBe(true);
      const seededLease = await pool.acquire(headSha, {
        leaseId: 'conc-seeded',
        cacheSeed,
        cacheKey: 'k1',
      });
      expect(await readFile(join(seededLease.cacheDir!, 'out.bin'), 'utf8')).toBe('bin-data');
      await expect(lstat(join(seededLease.cacheDir!, '.lock'))).rejects.toThrow();
      await seededLease.release();
    }

    await Promise.all(leases.map((l) => l.release()));
  });
});
