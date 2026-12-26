/**
 * Docker container `SandboxDriver` plugging directly into `@cadre-dev/framework/sandbox`.
 *
 * Supports network isolation (`--network none` vs `bridge`), read-only/writable
 * bind mounts, resource limits, streaming stdout/stderr, stdin, 3-axis timeouts,
 * and AbortSignal cancellation via `runProcess`.
 *
 * @module sandbox-docker/docker-driver
 */

import {
  runProcess,
  SandboxUnavailableError,
  type PreparedSandboxExec,
  type ProcessRunRequest,
  type SandboxDriver,
  type SandboxExecResult,
} from '@cadre-dev/framework/sandbox';

export interface DockerResourceLimits {
  readonly cpuShares?: number;
  readonly memoryMb?: number;
  readonly pidsLimit?: number;
  readonly ulimits?: readonly { readonly type: string; readonly soft: number; readonly hard: number }[];
}

export interface DockerSandboxDriverOptions {
  /** Docker image used to execute confined commands (e.g., `'node:26-slim'`). */
  readonly image: string;
  /** Docker CLI binary (defaults to `'docker'`). */
  readonly dockerCommand?: string;
  /** Optional container resource limits. */
  readonly resources?: DockerResourceLimits;
  /** Additional extra arguments inserted into `docker run`. */
  readonly extraRunArgs?: readonly string[];
  /** Injectable process runner for deterministic testing. */
  readonly processRunner?: (request: ProcessRunRequest) => Promise<SandboxExecResult>;
}

export class DockerSandboxDriver implements SandboxDriver {
  readonly mechanism = 'docker' as const;
  readonly confined = true;

  private readonly image: string;
  private readonly dockerCommand: string;
  private readonly resources?: DockerResourceLimits;
  private readonly extraRunArgs: readonly string[];
  private readonly runner: (request: ProcessRunRequest) => Promise<SandboxExecResult>;

  constructor(options: DockerSandboxDriverOptions) {
    if (!options.image.trim()) {
      throw new Error('DockerSandboxDriver requires a non-empty image name');
    }
    this.image = options.image.trim();
    this.dockerCommand = options.dockerCommand?.trim() || 'docker';
    this.resources = options.resources;
    this.extraRunArgs = options.extraRunArgs ?? [];
    this.runner = options.processRunner ?? runProcess;
  }

  async checkAvailable(): Promise<void> {
    const res = await this.runner({
      command: this.dockerCommand,
      args: ['info', '--format', '{{.ServerVersion}}'],
      cwd: process.cwd(),
      env: process.env,
      timeout: { totalMs: 10_000 },
    });
    if (res.exitCode !== 0 || res.timedOut) {
      throw new SandboxUnavailableError(
        `Docker daemon unavailable: ${res.stderr.trim() || `exit ${res.exitCode}`}`,
      );
    }
  }

  buildRunArgs(prepared: PreparedSandboxExec): string[] {
    const args: string[] = ['run', '--rm', '--init', '-i'];
    args.push('--network', prepared.request.network.mode === 'none' ? 'none' : 'bridge');

    if (this.resources) {
      if (this.resources.cpuShares !== undefined) args.push('--cpu-shares', String(this.resources.cpuShares));
      if (this.resources.memoryMb !== undefined) args.push('--memory', `${this.resources.memoryMb}m`);
      if (this.resources.pidsLimit !== undefined) args.push('--pids-limit', String(this.resources.pidsLimit));
      for (const u of this.resources.ulimits ?? []) {
        args.push('--ulimit', `${u.type}=${u.soft}:${u.hard}`);
      }
    }

    const mounted = new Set<string>();
    for (const dir of prepared.requestedWritable) {
      args.push('-v', `${dir}:${dir}:rw`);
      mounted.add(dir);
    }
    if (prepared.scratchDir && !mounted.has(prepared.scratchDir)) {
      args.push('-v', `${prepared.scratchDir}:${prepared.scratchDir}:rw`);
      mounted.add(prepared.scratchDir);
    }
    for (const ro of prepared.readOnlyPaths) {
      args.push('-v', `${ro}:${ro}:ro`);
    }
    for (const dir of prepared.request.readableRoots ?? []) {
      if (!mounted.has(dir)) args.push('-v', `${dir}:${dir}:ro`);
    }

    args.push('-w', prepared.cwd);
    for (const [key, value] of Object.entries(prepared.env)) {
      if (value !== undefined && key !== 'PATH') {
        args.push('-e', `${key}=${value}`);
      }
    }
    if (this.extraRunArgs.length > 0) args.push(...this.extraRunArgs);

    args.push(this.image, prepared.targetCommand, ...prepared.targetArgs);
    return args;
  }

  async exec(prepared: PreparedSandboxExec): Promise<SandboxExecResult> {
    return this.runner({
      command: this.dockerCommand,
      args: this.buildRunArgs(prepared),
      cwd: prepared.cwd,
      env: process.env,
      stdin: prepared.request.stdin,
      timeout: prepared.request.timeout,
      onOutput: prepared.request.onOutput,
      maxBuffer: prepared.request.maxBuffer,
      signal: prepared.request.signal,
    });
  }
}
