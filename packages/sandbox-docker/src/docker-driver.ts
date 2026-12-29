/**
 * Docker container `SandboxDriver` plugging directly into `@cadre-dev/framework/sandbox`.
 *
 * Supports network isolation (`--network none` vs `bridge`), read-only/writable
 * bind mounts, resource limits, streaming stdout/stderr, stdin, 3-axis timeouts,
 * and AbortSignal cancellation via `runProcess`.
 *
 * @module sandbox-docker/docker-driver
 */

import { randomUUID } from 'node:crypto';
import { lstat } from 'node:fs/promises';
import { isAbsolute, relative, resolve, sep } from 'node:path';
import {
  runProcess,
  SandboxUnavailableError,
  type PreparedSandboxExec,
  type ProcessRunRequest,
  type SandboxCapabilities,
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
  /** Node.js binary invoked inside the container during `Sandbox.verify()` (defaults to `'node'`). */
  readonly nodeCommand?: string;
  /** Optional container resource limits. */
  readonly resources?: DockerResourceLimits;
  /** Additional extra arguments inserted into `docker run`. */
  readonly extraRunArgs?: readonly string[];
  /** Injectable process runner for deterministic testing. */
  readonly processRunner?: (request: ProcessRunRequest) => Promise<SandboxExecResult>;
}

function isInsidePath(root: string, candidate: string): boolean {
  const rel = relative(root, candidate);
  return rel === '' || (rel !== '..' && !rel.startsWith(`..${sep}`) && !isAbsolute(rel));
}

export class DockerSandboxDriver implements SandboxDriver {
  readonly mechanism = 'docker' as const;
  readonly confined = true;
  readonly capabilities: SandboxCapabilities = Object.freeze({
    loopback: true,
    forwardHostPorts: false,
    loopbackListeners: false,
  });
  readonly nodeExecutable: string;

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
    this.nodeExecutable = options.nodeCommand?.trim() || 'node';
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

  buildRunArgs(
    prepared: PreparedSandboxExec,
    options?: { readonly containerName?: string; readonly nestedReadOnly?: readonly string[] },
  ): string[] {
    const args: string[] = ['run', '--rm', '--init', '-i'];
    if (options?.containerName) {
      args.push('--name', options.containerName);
    }
    args.push('--network', prepared.request.network.mode === 'online' ? 'bridge' : 'none');

    if (this.resources) {
      if (this.resources.cpuShares !== undefined) args.push('--cpu-shares', String(this.resources.cpuShares));
      if (this.resources.memoryMb !== undefined) args.push('--memory', `${this.resources.memoryMb}m`);
      if (this.resources.pidsLimit !== undefined) args.push('--pids-limit', String(this.resources.pidsLimit));
      for (const u of this.resources.ulimits ?? []) {
        args.push('--ulimit', `${u.type}=${u.soft}:${u.hard}`);
      }
    }

    const mountedRw = new Set<string>();
    const mountedRo = new Set<string>();
    for (const dir of prepared.requestedWritable) {
      const resolved = resolve(dir);
      if (!mountedRw.has(resolved)) {
        args.push('-v', `${resolved}:${resolved}:rw`);
        mountedRw.add(resolved);
      }
    }
    if (prepared.scratchDir) {
      const resolvedScratch = resolve(prepared.scratchDir);
      if (!mountedRw.has(resolvedScratch)) {
        args.push('-v', `${resolvedScratch}:${resolvedScratch}:rw`);
        mountedRw.add(resolvedScratch);
      }
    }

    const readOnlyOverlays = [
      ...prepared.readOnlyPaths,
      ...(options?.nestedReadOnly ?? []),
    ];
    for (const ro of readOnlyOverlays) {
      const resolved = resolve(ro);
      if (!mountedRo.has(resolved)) {
        args.push('-v', `${resolved}:${resolved}:ro`);
        mountedRo.add(resolved);
      }
    }

    const explicitReads = prepared.explicitReadRoots.length > 0
      ? prepared.explicitReadRoots
      : (prepared.request.readableRoots ?? []).map((p) => resolve(p));
    for (const dir of explicitReads) {
      const resolved = resolve(dir);
      if (!mountedRw.has(resolved) && !mountedRo.has(resolved)) {
        args.push('-v', `${resolved}:${resolved}:ro`);
        mountedRo.add(resolved);
      }
    }

    args.push('-w', prepared.cwd);
    for (const [key, value] of Object.entries(prepared.env)) {
      if (value !== undefined && key !== 'PATH') {
        // Pass `-e KEY` without `=VALUE` so values are inherited from the docker CLI env
        // instead of leaking credentials into host process argv / `ps`.
        args.push('-e', key);
      }
    }
    if (this.extraRunArgs.length > 0) args.push(...this.extraRunArgs);

    args.push(this.image, prepared.targetCommand, ...prepared.targetArgs);
    return args;
  }

  async exec(prepared: PreparedSandboxExec): Promise<SandboxExecResult> {
    if (prepared.listeners.length > 0) {
      throw new SandboxUnavailableError(
        'DockerSandboxDriver does not support loopback listener handoff',
      );
    }
    if ((prepared.forwardHostPorts?.length ?? 0) > 0) {
      throw new SandboxUnavailableError(
        'DockerSandboxDriver does not support loopback host port forwarding',
      );
    }

    const nestedCandidates = prepared.strictDenyWriteRoots.filter((denied) =>
      prepared.requestedWritable.some((w) => denied !== w && isInsidePath(w, denied)),
    );
    const nestedReadOnly: string[] = [];
    for (const candidate of nestedCandidates) {
      if (await lstat(candidate).then(() => true, () => false)) {
        nestedReadOnly.push(candidate);
      }
    }

    const containerName = `cadre-sbx-${randomUUID().replace(/-/g, '').slice(0, 12)}`;
    const childEnv: NodeJS.ProcessEnv = { ...process.env };
    for (const [key, value] of Object.entries(prepared.env)) {
      if (value !== undefined && key !== 'PATH') {
        childEnv[key] = value;
      }
    }

    const res = await this.runner({
      command: this.dockerCommand,
      args: this.buildRunArgs(prepared, { containerName, nestedReadOnly }),
      cwd: prepared.cwd,
      env: childEnv,
      stdin: prepared.request.stdin,
      timeout: prepared.request.timeout,
      onOutput: prepared.request.onOutput,
      maxBuffer: prepared.request.maxBuffer,
      signal: prepared.request.signal,
    });

    if (res.timedOut || res.cancelled) {
      await this.removeContainer(containerName, prepared.cwd);
    }

    return res;
  }

  private async removeContainer(containerName: string, cwd: string): Promise<void> {
    const deadline = Date.now() + 5_000;
    for (let attempt = 0; attempt < 20; attempt++) {
      const rmRes = await this.runner({
        command: this.dockerCommand,
        args: ['rm', '-f', containerName],
        cwd,
        env: process.env,
        timeout: { totalMs: 5_000 },
      }).catch(() => undefined);
      if (!rmRes || rmRes.exitCode === 0) return;
      const stderr = rmRes.stderr.toLowerCase();
      if (stderr.includes('no such container')) return;
      if (!stderr.includes('already in progress') || Date.now() >= deadline) return;
      await new Promise((resolveDelay) => setTimeout(resolveDelay, 100));
    }
  }
}
