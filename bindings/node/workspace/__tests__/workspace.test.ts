import { execFile } from 'node:child_process';
import {
  chmod,
  lstat,
  mkdir,
  mkdtemp,
  readFile,
  realpath,
  rm,
  symlink,
  writeFile,
} from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { afterEach, describe, expect, it } from 'vitest';
import {
  FsPolicy,
  Sandbox,
  ToolchainPresets,
} from '@cadre-dev/framework/sandbox';
import {
  CowFs,
  GitWorkspace,
  SeedCache,
  WorkspaceError,
} from '@cadre-dev/workspace';

const execFileAsync = promisify(execFile);
const REQUIRE_CONFINEMENT = process.env.CADRE_REQUIRE_CONFINEMENT === '1';

const tempDirs: string[] = [];

async function makeTempDir(prefix: string): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), prefix));
  const canon = await realpath(dir);
  tempDirs.push(canon);
  return canon;
}

async function runGit(cwd: string, args: string[]): Promise<string> {
  const { stdout } = await execFileAsync('git', args, {
    cwd,
    env: {
      ...process.env,
      GIT_AUTHOR_NAME: 'CADRE Test',
      GIT_AUTHOR_EMAIL: 'test@cadre.dev',
      GIT_COMMITTER_NAME: 'CADRE Test',
      GIT_COMMITTER_EMAIL: 'test@cadre.dev',
    },
  });
  return stdout.trim();
}

async function initTestRepo(repoDir: string): Promise<{ firstCommit: string; headCommit: string }> {
  await mkdir(repoDir, { recursive: true });
  await runGit(repoDir, ['init', '-b', 'main']);
  await writeFile(join(repoDir, 'README.md'), '# hello cadre\n');
  await writeFile(join(repoDir, 'package-lock.json'), '{"lockfileVersion":3}\n');
  await runGit(repoDir, ['add', '.']);
  await runGit(repoDir, ['commit', '-m', 'initial commit']);
  const firstCommit = await runGit(repoDir, ['rev-parse', 'HEAD']);

  await writeFile(join(repoDir, 'app.txt'), 'v2\n');
  await runGit(repoDir, ['add', '.']);
  await runGit(repoDir, ['commit', '-m', 'second commit']);
  const headCommit = await runGit(repoDir, ['rev-parse', 'HEAD']);
  return { firstCommit, headCommit };
}

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await CowFs.makeTreeRemovable(dir).catch(() => {});
    await rm(dir, { recursive: true, force: true }).catch(() => {});
  }
});

describe('@cadre-dev/workspace (Rust-backed)', () => {
  it('supports CowFs cloneDir, cloneFile, makeTreeRemovable, hashLockfiles, and computeCacheSeedKey', async () => {
    const root = await makeTempDir('cadre-node-ws-cow-');
    const src = join(root, 'src');
    const dest = join(root, 'dest');
    await mkdir(join(src, 'nested'), { recursive: true });
    await writeFile(join(src, 'a.txt'), 'alpha');
    await writeFile(join(src, 'nested', 'b.txt'), 'beta');

    const dirOutcome = await CowFs.cloneDir(src, dest, { reflinkMode: 'auto' });
    expect(typeof dirOutcome.usedCow).toBe('boolean');
    if (process.platform === 'darwin') {
      expect(dirOutcome.usedCow).toBe(true);
      const strictDest = join(root, 'dest-strict-cow');
      const strictOutcome = await CowFs.cloneDir(src, strictDest, { reflinkMode: 'always' });
      expect(strictOutcome.usedCow).toBe(true);
    } else if (process.platform === 'win32') {
      await expect(
        CowFs.cloneDir(src, join(root, 'dest-strict-cow'), { reflinkMode: 'always' }),
      ).rejects.toMatchObject({
        name: 'WorkspaceError',
        code: 'WORKSPACE_COW_FAILED',
      });
    }
    expect(await readFile(join(dest, 'a.txt'), 'utf8')).toBe('alpha');
    expect(await readFile(join(dest, 'nested', 'b.txt'), 'utf8')).toBe('beta');

    // Mutating the clone does not affect source (CoW isolation).
    await writeFile(join(dest, 'a.txt'), 'mutated');
    expect(await readFile(join(src, 'a.txt'), 'utf8')).toBe('alpha');

    // Single-file CoW clone
    const fileDst = join(root, 'single.txt');
    const fileOutcome = await CowFs.cloneFile(join(src, 'a.txt'), fileDst, { reflinkMode: 'auto' });
    expect(typeof fileOutcome.usedCow).toBe('boolean');
    expect(await readFile(fileDst, 'utf8')).toBe('alpha');

    // makeTreeRemovable unlocks read-only files/dirs
    const roDir = join(root, 'readonly-tree');
    await mkdir(roDir, { recursive: true });
    const roFile = join(roDir, 'locked.txt');
    await writeFile(roFile, 'immutable');
    if (process.platform !== 'win32') {
      await chmod(roFile, 0o444);
      await chmod(roDir, 0o555);
    }
    await CowFs.makeTreeRemovable(roDir);
    await rm(roDir, { recursive: true, force: true });

    // Lockfile hashing & deterministic seed key
    await writeFile(join(src, 'Cargo.lock'), 'cargo-lock-content');
    await writeFile(join(src, 'package-lock.json'), 'npm-lock-content');
    const hashes = await CowFs.hashLockfiles(src, ['Cargo.lock', 'package-lock.json', 'missing.lock']);
    expect(Object.keys(hashes).sort()).toEqual(['Cargo.lock', 'package-lock.json']);
    expect(hashes['Cargo.lock']).toMatch(/^[a-f0-9]{64}$/);

    // Escaping lockfile path is rejected with WORKSPACE_SEED_UNSAFE
    await expect(
      CowFs.hashLockfiles(src, ['../escape.lock']),
    ).rejects.toMatchObject({
      name: 'WorkspaceError',
      code: 'WORKSPACE_SEED_UNSAFE',
    });

    const keyA = CowFs.computeCacheSeedKey({
      toolchainVersion: 'node-26',
      lockfileHashes: { 'Cargo.lock': hashes['Cargo.lock'], 'package-lock.json': hashes['package-lock.json'] },
      buildProfile: 'release',
    });
    const keyB = CowFs.computeCacheSeedKey({
      toolchainVersion: 'node-26',
      lockfileHashes: { 'package-lock.json': hashes['package-lock.json'], 'Cargo.lock': hashes['Cargo.lock'] },
      buildProfile: 'release',
    });
    expect(keyA).toBe(keyB);
    expect(keyA).toMatch(/^[a-f0-9]{64}$/);
  });

  it('sanitizes seed trees (rejecting .GIT and escaping symlinks) and promotes/applies seeds', async () => {
    const root = await makeTempDir('cadre-node-ws-seed-');
    const cacheRoot = join(root, 'seeds');
    const cache = new SeedCache(cacheRoot);

    // 1. Disallowed .GIT directory (case-insensitive)
    const badGitTree = join(root, 'bad-git');
    await mkdir(join(badGitTree, '.GIT'), { recursive: true });
    await writeFile(join(badGitTree, '.GIT', 'config'), '[core]');
    expect(await SeedCache.hasDisallowedSeedEntries(badGitTree)).toBe(true);
    await expect(SeedCache.sanitizeClonedSeedTree(badGitTree)).rejects.toMatchObject({
      name: 'WorkspaceError',
      code: 'WORKSPACE_SEED_UNSAFE',
    });

    // 2. Disallowed escaping symlink
    const outsideFile = join(root, 'outside.txt');
    await writeFile(outsideFile, 'secret');
    const badSymTree = join(root, 'bad-symlink');
    await mkdir(badSymTree, { recursive: true });
    let symlinkCreated = false;
    try {
      await symlink(outsideFile, join(badSymTree, 'escape'));
      symlinkCreated = true;
    } catch {
      // Windows without symlink privilege
    }
    if (symlinkCreated) {
      expect(await SeedCache.hasDisallowedSeedEntries(badSymTree)).toBe(true);
      await expect(SeedCache.sanitizeClonedSeedTree(badSymTree)).rejects.toMatchObject({
        name: 'WorkspaceError',
        code: 'WORKSPACE_SEED_UNSAFE',
      });
    }

    // 3. Clean tree promotes and applies cleanly (with stripPaths & pre-existing file preservation)
    const cleanTree = join(root, 'clean-seed');
    await mkdir(join(cleanTree, 'artifacts'), { recursive: true });
    await writeFile(join(cleanTree, 'artifacts', 'lib.o'), 'binary-data');
    await writeFile(join(cleanTree, 'ephemeral.tmp'), 'strip-me');

    expect(await cache.hasSeed('node', 'k1')).toBe(false);
    const promoted = await cache.promoteSeed('node', 'k1', cleanTree, {
      stripPaths: ['ephemeral.tmp'],
    });
    expect(promoted).toBe(true);
    expect(await cache.hasSeed('node', 'k1')).toBe(true);

    const dest = join(root, 'hydrated');
    await mkdir(dest, { recursive: true });
    await writeFile(join(dest, 'keep.txt'), 'preserve-me');

    const applied = await cache.applySeed('node', 'k1', dest);
    expect(applied).toBe(true);
    expect(await readFile(join(dest, 'artifacts', 'lib.o'), 'utf8')).toBe('binary-data');
    expect(await readFile(join(dest, 'keep.txt'), 'utf8')).toBe('preserve-me');
    await expect(lstat(join(dest, 'ephemeral.tmp'))).rejects.toThrow();
  });

  it('supports GitWorkspace detached, branch (commitChanges + resume), isolatedCommit + tamper detection, and pruneOrphans', async () => {
    const root = await makeTempDir('cadre-node-ws-git-');
    const repoDir = join(root, 'repo');
    const stateDir = join(root, 'state');
    const { firstCommit, headCommit } = await initTestRepo(repoDir);

    const ws = new GitWorkspace({
      repoRoot: repoDir,
      stateDir,
      runId: 'test-run',
      checkoutStrategy: 'auto',
      defaultAuthor: { name: 'CADRE Bot', email: 'bot@cadre.dev' },
    });

    // 1. Detached checkout with `await using` automatic cleanup
    let detachedPath = '';
    {
      await using lease = await ws.checkout({
        mode: 'detached',
        commit: firstCommit,
      });
      detachedPath = lease.path;
      expect(lease.baseCommit).toBe(firstCommit);
      expect(lease.mode.mode).toBe('detached');
      expect(await readFile(join(lease.path, 'README.md'), 'utf8')).toBe('# hello cadre\n');
      await expect(lstat(join(lease.path, 'app.txt'))).rejects.toThrow();
      await lease.validate();
    }
    await expect(lstat(detachedPath)).rejects.toThrow();

    // 2. Branch checkout -> modify + commitChanges (with excludePaths) -> persist -> resume
    const branchLease = await ws.checkout({
      mode: 'branch',
      name: 'feat/phase-2-5',
      baseRef: headCommit,
    });
    await writeFile(join(branchLease.path, 'feature.ts'), 'export const ok = true;\n');
    await writeFile(join(branchLease.path, 'ignored.tmp'), 'do-not-commit\n');

    const newCommit = await branchLease.commitChanges('feat: add feature', {
      excludePaths: ['ignored.tmp'],
    });
    expect(newCommit).toMatch(/^[a-f0-9]{40}$/);

    // Verify excluded file was not committed
    const committedFiles = await runGit(repoDir, ['show', '--name-only', '--pretty=format:', newCommit!]);
    expect(committedFiles).toContain('feature.ts');
    expect(committedFiles).not.toContain('ignored.tmp');

    const retainedPath = branchLease.persist();
    expect(branchLease.isReleased).toBe(true);
    expect(await readFile(join(retainedPath, 'feature.ts'), 'utf8')).toBe('export const ok = true;\n');

    // Resume existing branch worktree
    const resumedLease = await ws.checkout({
      mode: 'branch',
      name: 'feat/phase-2-5',
      resume: true,
    });
    expect(resumedLease.baseCommit).toBe(newCommit);
    expect(resumedLease.path).toBe(retainedPath);
    await resumedLease.release();

    // 3. IsolatedCommit checkout + .git tamper detection -> WORKSPACE_TAMPER_DETECTED
    await using isolated = await ws.checkout({
      mode: 'isolatedCommit',
      commit: headCommit,
    });
    expect(isolated.mode.mode).toBe('isolatedCommit');
    expect(isolated.baseCommit).toBe(headCommit);
    // Isolated repo has exactly 1 commit in its history (shallow boundary).
    const logCount = await runGit(isolated.path, ['rev-list', '--count', 'HEAD']);
    expect(logCount).toBe('1');
    await isolated.validate();

    // Tamper with `.git` pointer and verify WORKSPACE_TAMPER_DETECTED
    await writeFile(join(isolated.path, '.git'), 'gitdir: /tmp/evil\n');
    try {
      await isolated.validate();
      expect.unreachable('expected WORKSPACE_TAMPER_DETECTED');
    } catch (err) {
      expect(err).toBeInstanceOf(WorkspaceError);
      expect((err as WorkspaceError).code).toBe('WORKSPACE_TAMPER_DETECTED');
    }

    // 4. Prune orphans preserves active leases and removes stale directories
    const orphanDir = join(ws.worktreesRoot, 'lease-orphaned-deadbeef');
    await mkdir(orphanDir, { recursive: true });
    await writeFile(join(orphanDir, 'stale.txt'), 'old');
    const pruned = await ws.pruneOrphans();
    expect(pruned.some((p) => p.endsWith('lease-orphaned-deadbeef'))).toBe(true);
    await expect(lstat(orphanDir)).rejects.toThrow();

    // 5. Invalid ref & non-repo errors carry stable codes
    await expect(
      ws.checkout({ mode: 'detached', commit: '--flag-injection' }),
    ).rejects.toMatchObject({
      name: 'WorkspaceError',
      code: 'WORKSPACE_INVALID_REF',
    });

    const notRepoDir = join(root, 'not-a-repo');
    await mkdir(notRepoDir, { recursive: true });
    const badWs = new GitWorkspace({ repoRoot: notRepoDir, stateDir });
    await expect(
      badWs.checkout({ mode: 'detached', commit: 'HEAD' }),
    ).rejects.toMatchObject({
      name: 'WorkspaceError',
      code: 'WORKSPACE_NOT_A_REPO',
    });
  });

  it('validates AAMF-style end-to-end consumer workflow (GitWorkspace + CowFs + confined Sandbox)', async () => {
    const root = await makeTempDir('cadre-node-aamf-smoke-');
    const sourceRepo = join(root, 'source');
    const targetRepo = join(root, 'target');
    const stateDir = join(root, 'state');
    await mkdir(sourceRepo, { recursive: true });
    await writeFile(join(sourceRepo, 'legacy.txt'), 'immutable-source\n');
    const { headCommit } = await initTestRepo(targetRepo);
    await mkdir(stateDir, { recursive: true });

    // 1. AAMF opens GitWorkspace, prunes orphans, and acquires a detached checkout
    const workspace = new GitWorkspace({
      repoRoot: targetRepo,
      stateDir: join(stateDir, 'workspaces'),
      runId: 'aamf-run-01',
      checkoutStrategy: 'auto',
    });
    await workspace.pruneOrphans();

    await using lease = await workspace.checkout({
      mode: 'detached',
      commit: headCommit,
    });

    // 2. AAMF clones the checkout into an isolated verification check tree via CowFs
    const checkRoot = join(stateDir, 'checks', 'check-01');
    const checkTree = join(checkRoot, 'tree');
    const scratchDir = join(checkRoot, 'scratch');
    await mkdir(scratchDir, { recursive: true });
    await CowFs.cloneDir(lease.path, checkTree, { reflinkMode: 'auto' });

    // 3. AAMF constructs a confined Sandbox denying writes to stateDir parent, targetRepo, and sourceRepo
    const sandbox = new Sandbox({
      mode: 'auto',
      scratchBaseDir: scratchDir,
      fsPolicy: FsPolicy.defaultDenyParent(stateDir)
        .denyWrite(targetRepo, 'target repository')
        .denyWrite(sourceRepo, 'source repository'),
      presets: [ToolchainPresets.node()],
    });

    const health = await sandbox.checkHealth();
    if (REQUIRE_CONFINEMENT) {
      expect(health.ok).toBe(true);
      expect(health.confined).toBe(true);
    }

    const ac = new AbortController();
    const captured: string[] = [];

    // Execute verification command inside cloned checkTree (writableRoots: [scratchDir, checkTree])
    const checkResult = await sandbox.exec({
      command: process.execPath,
      args: [
        '-e',
        `
          const fs = require('node:fs');
          const path = require('node:path');
          const readme = fs.readFileSync(path.join(process.cwd(), 'README.md'), 'utf8');
          fs.writeFileSync(path.join(process.cwd(), 'verified.ok'), readme.trim());
          console.log('VERIFIED:' + readme.trim());
        `,
      ],
      cwd: checkTree,
      writableRoots: [scratchDir, checkTree],
      readableRoots: [checkRoot],
      network: { mode: 'none' },
      timeout: { totalMs: 15_000 },
      signal: ac.signal,
      onOutput(chunk) {
        captured.push(chunk);
      },
    });

    expect(checkResult.exitCode).toBe(0);
    expect(checkResult.stdout.trim()).toBe('VERIFIED:# hello cadre');
    expect(captured.join('')).toContain('VERIFIED:# hello cadre');
    expect(await readFile(join(checkTree, 'verified.ok'), 'utf8')).toBe('# hello cadre');

    // Policy prevents ever granting sourceRepo as writable
    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-e', 'process.exit(0)'],
        cwd: checkTree,
        writableRoots: [sourceRepo],
      }),
    ).rejects.toMatchObject({
      name: 'SandboxError',
      code: 'SANDBOX_POLICY_DENIED',
    });

    // Real OS confinement blocks writing into sourceRepo even when invoked from checkTree
    if (health.ok && health.confined) {
      const escapeAttempt = await sandbox.exec({
        command: process.execPath,
        args: ['-e', `require('node:fs').writeFileSync(${JSON.stringify(join(sourceRepo, 'pwn.txt'))}, 'bad')`],
        cwd: checkTree,
        writableRoots: [scratchDir, checkTree],
        readableRoots: [checkRoot],
        network: { mode: 'none' },
      });
      expect(escapeAttempt.exitCode).not.toBe(0);
      await expect(lstat(join(sourceRepo, 'pwn.txt'))).rejects.toThrow();
    }

    await lease.release();
    await workspace.dispose({ removeSeeds: true });
  });

  it('keeps repeated persist() idempotent, rejects persist() after release(), and supports await using GitWorkspace', async () => {
    const root = await makeTempDir('cadre-node-ws-persist-dispose-');
    const repoDir = join(root, 'repo');
    const stateDir = join(root, 'state');
    const { headCommit } = await initTestRepo(repoDir);

    let disposedWorktreesRoot = '';
    {
      await using ws = new GitWorkspace({
        repoRoot: repoDir,
        stateDir,
        runId: 'async-dispose-run',
      });
      disposedWorktreesRoot = ws.worktreesRoot;

      // 1. Repeated persist() is idempotent
      const persistLease = await ws.checkout({
        mode: 'detached',
        commit: headCommit,
      });
      const firstPersist = persistLease.persist();
      const secondPersist = persistLease.persist();
      expect(secondPersist).toBe(firstPersist);
      expect(persistLease.isReleased).toBe(true);
      await ws.removeWorktree(firstPersist);

      // 2. persist() after release() fails with WORKSPACE_INVALID_REF
      const releasedLease = await ws.checkout({
        mode: 'detached',
        commit: headCommit,
      });
      await releasedLease.release();
      expect(releasedLease.isReleased).toBe(true);
      try {
        releasedLease.persist();
        expect.unreachable('expected WORKSPACE_INVALID_REF when calling persist() after release()');
      } catch (err) {
        expect(err).toBeInstanceOf(WorkspaceError);
        expect((err as WorkspaceError).code).toBe('WORKSPACE_INVALID_REF');
      }
    }

    // Exiting the `await using ws` block called `ws.dispose()`, cleaning up the run worktrees root.
    await expect(lstat(disposedWorktreesRoot)).rejects.toThrow();
  });
});
