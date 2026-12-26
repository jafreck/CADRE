import { describe, expect, it, afterEach } from 'vitest';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { makeTreeRemovable, runGitInCwd, WorktreeManager } from '@cadre-dev/workspace';

const tempDirs: string[] = [];
async function makeTempDir(prefix = 'cadre-wt-test-'): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), prefix));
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

describe('WorktreeManager', () => {
  it('acquires and releases detached leases, prepares branches, commits, and isolates private repos', async () => {
    const root = await makeTempDir();
    const repoDir = join(root, 'repo');
    const stateDir = join(root, 'state');
    const headSha = await initRepo(repoDir);

    const manager = new WorktreeManager({ gitDir: repoDir, stateDir, runId: 'test-run' });

    // 1. Detached lease
    const lease = await manager.acquireDetached(headSha);
    expect(lease.baseCommit).toBe(headSha);
    expect(await readFile(join(lease.path, 'README.md'), 'utf8')).toBe('hello\n');
    await lease.release();

    // 2. Branch worktree + commit + resume
    const session = await manager.prepareBranch({ branchName: 'feat/test', baseRef: headSha });
    expect(session.branchName).toBe('feat/test');
    await writeFile(join(session.worktreePath, 'added.txt'), 'new file\n');
    const committedSha = await manager.commitChanges(session.worktreePath, 'add file');
    expect(committedSha).toBeTruthy();

    const resumed = await manager.prepareBranch({
      branchName: 'feat/test',
      worktreePath: session.worktreePath,
      resume: true,
    });
    expect(resumed.baseCommitSha).toBe(committedSha);
    await manager.remove(session.worktreePath);

    // 3. Single-commit private repository isolation
    const privateResult = await manager.withPrivate(headSha, async (wt) => {
      await wt.validate();
      return readFile(join(wt.path, 'README.md'), 'utf8');
    });
    expect(privateResult).toBe('hello\n');

    await manager.dispose();
  });
});
