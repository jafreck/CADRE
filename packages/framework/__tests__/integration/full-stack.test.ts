import { afterEach, describe, expect, it } from 'vitest';
import { createServer } from 'node:http';
import { mkdir, mkdtemp, readdir, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  getTrackedProcessCount,
  isProcessGroupAlive,
  Sandbox,
} from '@cadre-dev/framework/sandbox';
import {
  AgentRunner,
  antigravity,
  claude,
  copilot,
  CostEstimator,
  deepseek,
  FileAgentLogSink,
  type AgentEvent,
} from '@cadre-dev/framework/agent';
import {
  agentTask,
  chain,
  defineGraph,
  Scheduler,
  task,
  type GraphCheckpoint,
  type GraphCheckpointAdapter,
} from '@cadre-dev/framework/graph';
import { makeTreeRemovable, runGitInCwd, WorktreeManager } from '@cadre-dev/workspace';
import { createFakeCliShim } from '../fixtures/create-fake-cli-shim.js';

const tempDirs: string[] = [];
async function makeTempDir(prefix = 'cadre-fullstack-'): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await makeTreeRemovable(dir);
    await rm(dir, { recursive: true, force: true }).catch(() => undefined);
  }
});

async function initGitRepo(dir: string): Promise<string> {
  await mkdir(dir, { recursive: true });
  await runGitInCwd(dir, ['init', '-b', 'main']);
  await writeFile(join(dir, 'README.md'), 'initial\n', 'utf8');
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

describe('Full-stack fake-CLI integration (Graph + AgentRunner + Sandbox + Workspace)', () => {
  it('runs Claude, Copilot (with receipt file), and DeepSeek (with --patch) through real subprocesses and streaming logs', async () => {
    const dir = await makeTempDir();
    const binDir = join(dir, 'bin');
    const logDir = join(dir, 'logs');
    await mkdir(binDir, { recursive: true });

    const claudeBin = await createFakeCliShim(binDir, 'fake-claude');
    const copilotBin = await createFakeCliShim(binDir, 'fake-copilot');
    const dshBin = await createFakeCliShim(binDir, 'fake-dsh');

    const sandbox = new Sandbox({ mode: 'disabled', scratchBaseDir: join(dir, 'scratch') });
    const runner = new AgentRunner({
      sandbox,
      adapters: {
        claude: claude({ cliCommand: claudeBin, promptTransport: 'stdin' }),
        copilot: copilot({ cliCommand: copilotBin, resolveAuthToken: async () => 'gh-tok' }),
        deepseek: deepseek({ cliCommand: dshBin, model: 'deepseek-reasoner' }),
      },
      logSink: new FileAgentLogSink(logDir),
      costEstimator: new CostEstimator(),
    });

    // 1. Claude with real stdin + chunked stream-json UTF-8
    const claudeEvents: AgentEvent[] = [];
    const claudeRes = await runner.run({
      adapter: 'claude',
      cwd: dir,
      prompt: 'Analyze repo',
      env: { FAKE_CLI_MODE: 'claude' },
      onEvent: (e) => claudeEvents.push(e),
    });
    expect(claudeRes.ok).toBe(true);
    expect(claudeRes.text).toBe('claude-ok:Analyze repo🚀');
    expect(claudeRes.costUsd).toBe(0.0123);
    expect(claudeRes.usage).toMatchObject({ input: 150, freshInput: 120, cachedInput: 30, output: 45, status: 'complete' });
    expect(claudeEvents.map((e) => e.type)).toEqual(['thinking', 'tool_start', 'tool_end', 'text', 'usage']);

    // 2. Copilot with real --usage-output-file receipt creation + reconciliation
    const copilotRes = await runner.run({
      adapter: 'copilot',
      cwd: dir,
      prompt: 'Inspect code',
      env: { FAKE_CLI_MODE: 'copilot' },
    });
    expect(copilotRes.ok).toBe(true);
    expect(copilotRes.text).toBe('copilot-ok');
    expect(copilotRes.usage).toMatchObject({ input: 200, cachedInput: 50, output: 40, model: 'gpt-5', status: 'complete' });
    expect(copilotRes.providerMeta).toEqual({ premiumRequests: 2 });
    expect(copilotRes.costUsd).toBeGreaterThan(0);

    // 3. DeepSeek with real ephemeral --patch file read by child process + cleaned up after exit
    const dshRes = await runner.run({
      adapter: 'deepseek',
      cwd: dir,
      prompt: 'Patch bug',
      tools: { shell: false, write: false },
      env: { FAKE_CLI_MODE: 'deepseek' },
    });
    expect(dshRes.ok).toBe(true);
    expect(dshRes.text).toContain('dsh-ok:patch=');
    expect(dshRes.text).toContain('stdin=Patch bug');
    expect(dshRes.usage).toMatchObject({ input: 100, freshInput: 90, cachedInput: 10, output: 25, reasoning: 5, status: 'complete' });

    // 4. Antigravity unconfined parity: ephemeral isolated HOME seeds hooks, MCP, and auth token
    const agyBin = await createFakeCliShim(binDir, 'fake-agy-unconfined');
    const agyRunner = new AgentRunner({
      sandbox,
      adapters: {
        antigravity: antigravity({
          cliCommand: agyBin,
          resolveAuth: async () => ({ unifiedSession: true, tokenJson: '{"access":"ok"}' }),
        }),
      },
      logSink: new FileAgentLogSink(logDir),
    });
    const agyRes = await agyRunner.run({
      cwd: dir,
      prompt: 'Check unconfined',
      tools: { shell: false },
      mcpServers: { local: { transport: 'http', url: 'http://127.0.0.1:9123/mcp' } },
      env: { FAKE_CLI_MODE: 'antigravity' },
    });
    expect(agyRes.ok).toBe(true);
    expect(agyRes.text).toBe('agy-ok:hooks=true:mcp=true:token=true');
    expect(agyRes.observedModel).toBe('gemini-3-pro');

    // Live log sink persisted both .log and .meta.json files for all 4 runs
    const logFiles = await readdir(logDir);
    expect(logFiles.filter((f) => f.endsWith('.log')).length).toBe(4);
    expect(logFiles.filter((f) => f.endsWith('.meta.json')).length).toBe(4);
  });

  it('connects to a real local HTTP MCP server through AgentRunner loopback port extraction', async (ctx) => {
    const dir = await makeTempDir();
    const binDir = join(dir, 'bin');
    await mkdir(binDir, { recursive: true });
    const claudeBin = await createFakeCliShim(binDir, 'fake-claude-mcp');

    const mcpServer = createServer((req, res) => {
      res.writeHead(200, { 'content-type': 'text/plain' });
      res.end(`MCP_REACHED:${req.url}`);
    });
    await new Promise<void>((r) => mcpServer.listen(0, '127.0.0.1', () => r()));
    const port = (mcpServer.address() as { port: number }).port;
    const mcpUrl = `http://127.0.0.1:${port}/mcp`;

    // Verify whether the host environment itself allows loopback HTTP connections
    const hostAllowsLoopback = await new Promise<boolean>((resolve) => {
      import('node:http').then(({ get }) => {
        const req = get(mcpUrl, (res) => {
          res.resume();
          resolve(true);
        });
        req.on('error', () => resolve(false));
      });
    });

    try {
      if (!hostAllowsLoopback) {
        if (process.env['CADRE_REQUIRE_CONFINEMENT'] === '1') {
          throw new Error('Host environment blocked loopback HTTP while CADRE_REQUIRE_CONFINEMENT=1');
        }
        ctx.skip();
        return;
      }

      // Use real OS confinement on POSIX when available (Windows AppContainer isolates host loopback)
      const preferredSandbox = new Sandbox({ scratchBaseDir: join(dir, 'scratch'), extraReadRoots: [binDir] });
      const health = process.platform !== 'win32'
        ? await preferredSandbox.checkHealth()
        : { ok: false, confined: false, platform: process.platform, mechanism: 'direct' as const };
      const sandbox = health.ok
        ? preferredSandbox
        : new Sandbox({ mode: 'disabled', scratchBaseDir: join(dir, 'scratch') });

      const runner = new AgentRunner({
        sandbox,
        adapters: { claude: claude({ cliCommand: claudeBin }) },
      });
      const res = await runner.run({
        cwd: dir,
        prompt: 'Call MCP',
        mcpServers: { local: { transport: 'http', url: mcpUrl } },
        env: { FAKE_CLI_MODE: 'claude', FAKE_CLI_SCENARIO: 'mcp-http-probe', FAKE_MCP_URL: mcpUrl },
      });
      expect(res.ok).toBe(true);
      expect(res.text).toBe('MCP_REACHED:/mcp');

      // When real OS confinement is active, also verify Antigravity seeds hooks/MCP/token into scratch HOME
      if (health.ok) {
        const agyBin = await createFakeCliShim(binDir, 'fake-agy');
        const agyRunner = new AgentRunner({
          sandbox,
          adapters: {
            agy: antigravity({
              cliCommand: agyBin,
              resolveAuth: async () => ({ unifiedSession: true, tokenJson: '{"access":"ok"}' }),
            }),
          },
        });
        const agyRes = await agyRunner.run({
          cwd: dir,
          prompt: 'Verify scratch home',
          tools: { shell: false },
          mcpServers: { local: { transport: 'http', url: mcpUrl } },
          env: { FAKE_CLI_MODE: 'antigravity' },
        });
        expect(agyRes.ok).toBe(true);
        expect(agyRes.text).toBe('agy-ok:hooks=true:mcp=true:token=true');
      }
    } finally {
      await new Promise<void>((r) => mcpServer.close(() => r()));
    }
  });

  it('orchestrates Graph agentTask retry after 429, edits real Git worktree, commits, and resumes from checkpoint', async () => {
    const root = await makeTempDir();
    const repoDir = join(root, 'repo');
    const stateDir = join(root, 'state');
    const binDir = join(root, 'bin');
    await mkdir(binDir, { recursive: true });
    const headSha = await initGitRepo(repoDir);
    const claudeBin = await createFakeCliShim(binDir, 'fake-claude-retry');
    const counterFile = join(root, 'attempts.txt');

    const wtManager = new WorktreeManager({ gitDir: repoDir, stateDir, runId: 'int-run' });
    const session = await wtManager.prepareBranch({ branchName: 'feat/full-stack', baseRef: headSha });

    const sandbox = new Sandbox({ mode: 'disabled', scratchBaseDir: join(root, 'scratch') });
    const runner = new AgentRunner({
      sandbox,
      adapters: { claude: claude({ cliCommand: claudeBin }) },
      rateLimitGate: 'per-adapter',
    });

    let savedCheckpoint: GraphCheckpoint | null = null;
    const checkpoint: GraphCheckpointAdapter = {
      load: () => savedCheckpoint,
      save: (snap) => { savedCheckpoint = snap; },
    };

    let failFinalize = true;
    let agentRuns = 0;

    const buildGraph = () => {
      const edit = agentTask({
        id: 'edit-worktree',
        runner,
        retry: { maxAttempts: 1, maxInfraRetries: 2, baseDelayMs: 10 },
        request: () => {
          agentRuns += 1;
          return {
            cwd: session.worktreePath,
            prompt: 'Write feature file',
            env: {
              FAKE_CLI_MODE: 'claude',
              FAKE_CLI_SCENARIO: 'rate-limit-then-ok',
              FAKE_COUNTER_FILE: counterFile,
              FAKE_WRITE_FILE: join(session.worktreePath, 'feature.ts'),
              FAKE_WRITE_CONTENT: 'export const ready = true;\n',
            },
          };
        },
        mapResult: (r) => r.text,
      });

      const commit = task({
        id: 'commit-work',
        dependsOn: [edit],
        run: async () => wtManager.commitChanges(session.worktreePath, 'feat: add feature'),
      });

      const publish = task({
        id: 'publish',
        dependsOn: [commit],
        run: (ctx) => {
          if (failFinalize) throw new Error('network-blip');
          return { sha: ctx.output(commit), summary: ctx.output(edit) };
        },
      });

      return defineGraph('issue-pipeline', chain([edit, commit, publish]));
    };

    const scheduler = new Scheduler({ concurrency: 2 });

    // Run 1: edit hits 429 -> infra retries -> succeeds -> commits -> publish fails
    await expect(scheduler.run(buildGraph(), {}, { checkpoint })).rejects.toThrow('network-blip');
    expect(agentRuns).toBe(2); // 1 failed 429 + 1 succeeded retry
    expect(await readFile(join(session.worktreePath, 'feature.ts'), 'utf8')).toBe('export const ready = true;\n');

    // Run 2: resume from checkpoint -> neither edit nor commit re-runs!
    failFinalize = false;
    const resumed = await scheduler.run(buildGraph(), {}, { checkpoint });
    expect(resumed.status).toBe('completed');
    expect(agentRuns).toBe(2); // Unchanged!
    const pubOut = resumed.rootOutputs['publish'] as { sha: string; summary: string };
    expect(pubOut.sha).toMatch(/^[0-9a-f]{40}$/);
    expect(pubOut.summary).toContain('claude-ok:');

    await wtManager.remove(session.worktreePath);
    await wtManager.dispose();
  });

  it('tears down spawned grandchild process groups cleanly on AbortSignal cancellation', async () => {
    const dir = await makeTempDir();
    const binDir = join(dir, 'bin');
    await mkdir(binDir, { recursive: true });
    const hangBin = await createFakeCliShim(binDir, 'fake-hang');
    const pidFile = join(dir, 'grandchild.pid');

    const sandbox = new Sandbox({ mode: 'disabled', scratchBaseDir: join(dir, 'scratch') });
    const runner = new AgentRunner({
      sandbox,
      adapters: { claude: claude({ cliCommand: hangBin }) },
    });

    const ac = new AbortController();
    const baselineTracked = getTrackedProcessCount();
    const res = await runner.run({
      cwd: dir,
      prompt: 'hang',
      signal: ac.signal,
      env: {
        FAKE_CLI_MODE: 'claude',
        FAKE_CLI_SCENARIO: 'spawn-grandchild-hang',
        FAKE_PID_FILE: pidFile,
      },
      onEvent: (ev) => {
        if (ev.type === 'raw' && ev.text.includes('READY')) {
          ac.abort();
        }
      },
    });

    expect(res.ok).toBe(false);
    expect(res.status).toBe('cancelled');
    expect(getTrackedProcessCount()).toBe(baselineTracked);

    if (process.platform !== 'win32') {
      const grandchildPid = Number((await readFile(pidFile, 'utf8')).trim());
      expect(grandchildPid).toBeGreaterThan(0);
      // Wait briefly for SIGTERM/SIGKILL to reap process group
      await new Promise((r) => setTimeout(r, 150));
      let alive = false;
      try {
        process.kill(grandchildPid, 0);
        alive = true;
      } catch {
        alive = false;
      }
      expect(alive).toBe(false);
      expect(isProcessGroupAlive(grandchildPid)).toBe(false);
    }
  });
});
