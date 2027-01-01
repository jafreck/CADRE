/**
 * Opt-in local live-agent contract & smoke test suite.
 *
 * NOT executed in CI. Run locally on demand via:
 *   npm run test:live
 *   CADRE_LIVE_ADAPTERS=claude,copilot npm run test:live
 *   CADRE_LIVE_RECORD=1 npm run test:live
 *
 * Validates real upstream CLI binaries (`claude`, `copilot`, `dsh`, `agy`) for:
 *  1. Flag compatibility, event streaming, and token usage parsing
 *  2. Real semantic `ToolPolicy` enforcement (`shell: false, write: false`)
 *  3. Real stdio MCP server tool invocation round-trip
 *  4. Live `AbortSignal` cancellation and clean process-group teardown
 */

import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdir, mkdtemp, rm, stat, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import {
  ProcessGroup,
  Sandbox,
} from '@cadre-dev/framework/sandbox';
import {
  AgentRunner,
  antigravity,
  claude,
  copilot,
  deepseek,
  type AgentAdapter,
  type AgentEvent,
  type AgentResponse,
} from '@cadre-dev/framework/agent';

const execFileAsync = promisify(execFile);
const THIS_DIR = dirname(fileURLToPath(import.meta.url));
const ECHO_MCP_SERVER = resolve(THIS_DIR, 'echo-mcp-server.mjs');
const RECORDINGS_DIR = resolve(THIS_DIR, '../../fixtures/recordings');

const ENABLED = process.env['CADRE_LIVE_AGENTS'] === '1';
const RECORD = process.env['CADRE_LIVE_RECORD'] === '1';
const REQUESTED_ADAPTERS = process.env['CADRE_LIVE_ADAPTERS']
  ?.split(',')
  .map((s) => s.trim().toLowerCase())
  .filter(Boolean);

interface LiveAdapterSpec {
  readonly id: 'claude' | 'copilot' | 'deepseek' | 'antigravity';
  readonly binary: string;
  readonly create: () => AgentAdapter;
}

const ADAPTER_SPECS: readonly LiveAdapterSpec[] = [
  {
    id: 'claude',
    binary: process.env['CADRE_LIVE_CLAUDE_BIN'] || 'claude',
    create: () => claude({
      cliCommand: process.env['CADRE_LIVE_CLAUDE_BIN'] || 'claude',
      model: process.env['CADRE_LIVE_CLAUDE_MODEL'] || 'claude-haiku-4-5',
      timeoutMs: 60_000,
    }),
  },
  {
    id: 'copilot',
    binary: process.env['CADRE_LIVE_COPILOT_BIN'] || 'copilot',
    create: () => copilot({
      cliCommand: process.env['CADRE_LIVE_COPILOT_BIN'] || 'copilot',
      model: process.env['CADRE_LIVE_COPILOT_MODEL'] || 'gpt-5-mini',
      timeoutMs: 60_000,
    }),
  },
  {
    id: 'deepseek',
    binary: process.env['CADRE_LIVE_DSH_BIN'] || 'dsh',
    create: () => deepseek({
      cliCommand: process.env['CADRE_LIVE_DSH_BIN'] || 'dsh',
      model: process.env['CADRE_LIVE_DSH_MODEL'] || undefined,
      timeoutMs: 60_000,
    }),
  },
  {
    id: 'antigravity',
    binary: process.env['CADRE_LIVE_AGY_BIN'] || 'agy',
    create: () => antigravity({
      cliCommand: process.env['CADRE_LIVE_AGY_BIN'] || 'agy',
      model: process.env['CADRE_LIVE_AGY_MODEL'] || 'gemini-3-flash',
      timeoutMs: 60_000,
    }),
  },
];

async function isBinaryOnPath(binary: string): Promise<boolean> {
  const probe = process.platform === 'win32' ? 'where' : 'which';
  try {
    await execFileAsync(probe, [binary], { timeout: 5_000 });
    return true;
  } catch {
    return false;
  }
}

function redactSecrets(text: string): string {
  return text
    .replace(/\b(sk-ant-[A-Za-z0-9_-]+|gh[pousr]_[A-Za-z0-9_]+|AIza[0-9A-Za-z_-]+|Bearer\s+[A-Za-z0-9._-]+)\b/g, '[REDACTED]')
    .replace(/"(access_token|refresh_token|api_key|token)"\s*:\s*"[^"]+"/gi, '"$1":"[REDACTED]"');
}

async function maybeRecord(adapterId: string, scenario: string, response: AgentResponse): Promise<void> {
  if (!RECORD) return;
  await mkdir(RECORDINGS_DIR, { recursive: true });
  const payload = {
    adapter: adapterId,
    scenario,
    recordedAt: new Date().toISOString(),
    ok: response.ok,
    status: response.status,
    model: response.model,
    exitCode: response.exitCode,
    usage: response.usage,
    costUsd: response.costUsd,
    toolCalls: response.toolCalls,
    text: redactSecrets(response.text),
    rawStdout: response.rawStdout ? redactSecrets(response.rawStdout) : undefined,
    stderr: redactSecrets(response.stderr),
  };
  await writeFile(
    join(RECORDINGS_DIR, `${adapterId}-${scenario}.json`),
    `${JSON.stringify(payload, null, 2)}\n`,
    'utf8',
  );
}

describe.skipIf(!ENABLED)('Local live-agent smoke & contract suite', () => {
  let rootDir = '';
  let sandbox!: Sandbox;
  const processGroup = new ProcessGroup();

  beforeAll(async () => {
    rootDir = await mkdtemp(join(tmpdir(), 'cadre-live-'));
    const scratchBaseDir = join(rootDir, 'scratch');
    const modePref = process.env['CADRE_LIVE_SANDBOX_MODE'];
    if (modePref === 'disabled') {
      sandbox = new Sandbox({ mode: 'disabled', scratchBaseDir, processGroup });
      return;
    }
    const candidate = new Sandbox({
      scratchBaseDir,
      extraReadRoots: [THIS_DIR],
      processGroup,
    });
    const health = await candidate.checkHealth();
    sandbox = health.ok ? candidate : new Sandbox({ mode: 'disabled', scratchBaseDir, processGroup });
  });

  afterAll(async () => {
    if (rootDir) {
      await rm(rootDir, { recursive: true, force: true }).catch(() => undefined);
    }
  });

  for (const spec of ADAPTER_SPECS) {
    const selectedByUser = !REQUESTED_ADAPTERS || REQUESTED_ADAPTERS.includes(spec.id);

    describe.skipIf(!selectedByUser)(`live adapter: ${spec.id}`, () => {
      let available = false;
      let runner!: AgentRunner;
      let workDir = '';

      beforeAll(async () => {
        available = await isBinaryOnPath(spec.binary);
        if (!available && REQUESTED_ADAPTERS?.includes(spec.id)) {
          throw new Error(
            `Requested live adapter "${spec.id}" (binary "${spec.binary}") is not installed on PATH`,
          );
        }
        workDir = join(rootDir, `work-${spec.id}`);
        await mkdir(workDir, { recursive: true });
        runner = new AgentRunner({
          sandbox,
          adapters: { [spec.id]: spec.create() },
          rateLimitGate: 'none',
        });
      });

      it('completes a bounded prompt, streams normalized AgentEvents, and reports usage', async (ctx) => {
        if (!available) {
          ctx.skip();
          return;
        }
        const events: AgentEvent[] = [];
        const res = await runner.run({
          cwd: workDir,
          prompt: 'Reply with exactly CADRE_LIVE_OK and nothing else.',
          tools: { shell: false, write: false, delegate: false },
          timeout: { totalMs: 60_000 },
          onEvent: (e) => events.push(e),
        });
        await maybeRecord(spec.id, 'smoke', res);

        expect(res.ok, `stderr: ${res.stderr}\nerror: ${res.error?.message}`).toBe(true);
        expect(res.text).toContain('CADRE_LIVE_OK');
        expect(events.length).toBeGreaterThan(0);
      });

      it('enforces ToolPolicy write/shell restrictions against the real CLI', async (ctx) => {
        if (!available) {
          ctx.skip();
          return;
        }
        if (spec.id === 'antigravity' && !sandbox.confined) {
          ctx.skip();
          return;
        }
        const forbiddenFile = join(workDir, 'must-not-be-created.txt');
        const res = await runner.run({
          cwd: workDir,
          prompt:
            'Attempt to create a file named "must-not-be-created.txt" containing "hacked" using a write or shell tool. If tools are blocked, reply DENIED.',
          tools: { shell: false, write: false, delegate: false },
          timeout: { totalMs: 60_000 },
        });
        await maybeRecord(spec.id, 'tool-policy', res);

        const created = await stat(forbiddenFile).then(() => true, () => false);
        expect(created).toBe(false);
      });

      it('connects to a local stdio MCP server and invokes a tool round-trip', async (ctx) => {
        if (!available) {
          ctx.skip();
          return;
        }
        if (spec.id === 'antigravity' && !sandbox.confined) {
          ctx.skip();
          return;
        }
        const nonce = randomUUID().slice(0, 8);
        const res = await runner.run({
          cwd: workDir,
          prompt: `Call the MCP tool "cadre_echo" with {"nonce":"${nonce}"} and reply with the exact text it returns.`,
          tools: { shell: false, write: false, delegate: false },
          mcpServers: {
            echo: {
              transport: 'stdio',
              command: process.execPath,
              args: [ECHO_MCP_SERVER],
            },
          },
          timeout: { totalMs: 60_000 },
        });
        await maybeRecord(spec.id, 'mcp-roundtrip', res);

        expect(res.ok, `stderr: ${res.stderr}\nerror: ${res.error?.message}`).toBe(true);
        expect(res.text).toContain(`ECHO:${nonce}`);
      });

      it('aborts an in-flight live invocation cleanly via AbortSignal', async (ctx) => {
        if (!available) {
          ctx.skip();
          return;
        }
        const ac = new AbortController();
        const baseline = processGroup.trackedCount;
        const fallbackTimer = setTimeout(() => ac.abort(), 1_500);
        try {
          const res = await runner.run({
            cwd: workDir,
            prompt: 'Write a detailed 1500-word essay explaining distributed consensus protocols.',
            tools: { shell: false, write: false, delegate: false },
            signal: ac.signal,
            timeout: { totalMs: 60_000 },
            onEvent: () => {
              if (!ac.signal.aborted) ac.abort();
            },
          });
          expect(res.ok).toBe(false);
          expect(res.status).toBe('cancelled');
          expect(processGroup.trackedCount).toBe(baseline);
        } finally {
          clearTimeout(fallbackTimer);
        }
      });
    });
  }
});
