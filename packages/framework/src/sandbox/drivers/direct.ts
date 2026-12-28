/**
 * Explicit unconfined host execution driver (`mode: 'disabled'`).
 *
 * Uses the same unified `ProcessRunner` (3-axis monotonic timeouts, abort
 * signal handling, process-tree teardown) without OS confinement.
 *
 * @module sandbox/drivers/direct
 */

import { delimiter } from 'node:path';
import { runProcess, spawnManagedProcess, stripVSCodeEnv } from '../process-runner.js';
import {
  SandboxUnavailableError,
  type PreparedSandboxExec,
  type SandboxDriver,
  type SandboxExecResult,
  type SandboxSpawnHandle,
  type SandboxSpawnStdio,
} from '../types.js';

export class DirectDriver implements SandboxDriver {
  readonly mechanism = 'direct' as const;
  readonly confined = false;

  async checkAvailable(): Promise<void> {
    // Always available on the host.
  }

  private buildEnv(prepared: PreparedSandboxExec): NodeJS.ProcessEnv {
    if (prepared.listeners.length > 0) {
      throw new SandboxUnavailableError('Loopback listener handoff requires OS confinement');
    }
    const env: NodeJS.ProcessEnv = stripVSCodeEnv(process.env);
    if (prepared.extraPath.length > 0) {
      const existing = (env['PATH'] ?? '').split(delimiter).filter(Boolean);
      env['PATH'] = [...new Set([...prepared.extraPath.filter(Boolean), ...existing])].join(delimiter);
    }
    if (prepared.request.env) {
      for (const [k, v] of Object.entries(prepared.request.env)) {
        if (v === undefined) delete env[k];
        else env[k] = v;
      }
    }
    delete env['NODE_V8_COVERAGE'];
    return env;
  }

  async exec(prepared: PreparedSandboxExec): Promise<SandboxExecResult> {
    const env = this.buildEnv(prepared);
    return runProcess({
      command: prepared.targetCommand,
      args: prepared.targetArgs,
      cwd: prepared.cwd,
      env,
      stdin: prepared.request.stdin,
      timeout: prepared.request.timeout,
      onOutput: prepared.request.onOutput,
      maxBuffer: prepared.request.maxBuffer,
      signal: prepared.request.signal,
    });
  }

  async spawn(
    prepared: PreparedSandboxExec,
    options?: { readonly stdio?: SandboxSpawnStdio },
  ): Promise<SandboxSpawnHandle> {
    const env = this.buildEnv(prepared);
    return spawnManagedProcess({
      command: prepared.targetCommand,
      args: prepared.targetArgs,
      cwd: prepared.cwd,
      env,
      stdio: options?.stdio,
    });
  }
}
