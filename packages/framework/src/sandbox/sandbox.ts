/**
 * Cross-platform sandbox coordinator enforcing filesystem boundaries,
 * network policies, scratch isolation, and driver dispatch.
 *
 * @module sandbox/sandbox
 */

import { randomUUID } from 'node:crypto';
import { mkdir, realpath, rm, stat } from 'node:fs/promises';
import { createServer } from 'node:net';
import { homedir } from 'node:os';
import { delimiter, dirname, join, resolve } from 'node:path';
import { AppContainerDriver } from './drivers/appcontainer.js';
import { BwrapDriver } from './drivers/bwrap.js';
import { DirectDriver } from './drivers/direct.js';
import { SeatbeltDriver } from './drivers/seatbelt.js';
import { validateForwardHostPorts, validateLoopbackListeners } from './loopback.js';
import {
  assertWritableRootsSafe,
  collectGitMarkerReadOnlyPaths,
  collectStrictProtectedEntries,
  createProtectedRootSets,
  expandCanonicalDirs,
  resolveCanonicalMaybeMissing,
  resolveExecutableRealpath,
  resolveWithCanonical,
  SYSTEM_READ_ROOTS,
  validateScratchFiles,
  validateUnixSocketDir,
  type ProtectedRootSets,
} from './policy.js';
import { resolveShellCommand } from './process-runner.js';
import {
  buildConfinedEnv,
  cleanupInvocationScratch,
  createInvocationScratch,
  makeTreeRemovable,
  seedScratchFiles,
} from './scratch.js';
import { configureConfinedToolchain } from './toolchain.js';
import {
  SandboxUnavailableError,
  type ConfinementCheckResult,
  type PreparedSandboxExec,
  type SandboxDriver,
  type SandboxExecRequest,
  type SandboxExecResult,
  type SandboxExecutor,
  type SandboxMechanism,
  type SandboxOptions,
  type SandboxSpawnHandle,
  type SandboxSpawnRequest,
} from './types.js';

export function createPlatformSandboxDriver(
  targetPlatform: NodeJS.Platform = process.platform,
): SandboxDriver {
  if (targetPlatform === 'darwin') return new SeatbeltDriver();
  if (targetPlatform === 'linux') return new BwrapDriver();
  if (targetPlatform === 'win32') return new AppContainerDriver();
  throw new SandboxUnavailableError(`OS confinement is not supported on platform ${targetPlatform}`);
}

export class Sandbox implements SandboxExecutor {
  readonly confined: boolean;
  readonly mechanism: SandboxMechanism;

  private readonly driver: SandboxDriver;
  private readonly protectedRoots: ProtectedRootSets;
  private readonly scratchBaseDir: string;
  private readonly allowedLoopbackPorts: Set<number>;
  private readonly extraReadRoots: readonly string[];
  private readonly extraPath: readonly string[];
  private readonly configureToolchain: boolean;

  constructor(options: SandboxOptions) {
    this.driver = options.driver
      ?? (options.mode === 'disabled' ? new DirectDriver() : createPlatformSandboxDriver());
    this.confined = this.driver.confined;
    this.mechanism = this.driver.mechanism;
    this.protectedRoots = createProtectedRootSets(options.protectedRoots);
    this.scratchBaseDir = resolve(options.scratchBaseDir);
    this.allowedLoopbackPorts = new Set<number>();
    for (const port of options.allowedLoopbackPorts ?? []) {
      this.addAllowedLoopbackPort(port);
    }
    this.extraReadRoots = [...(options.extraReadRoots ?? [])];
    this.extraPath = [...(options.extraPath ?? [])].map((p) => p.replace(/^~(?=\/|$)/, homedir()));
    this.configureToolchain = options.configureToolchain ?? true;
  }

  addAllowedLoopbackPort(port: number): void {
    if (Number.isInteger(port) && port > 0 && port <= 65535) {
      this.allowedLoopbackPorts.add(port);
    }
  }

  addReadOnlyRoot(dir: string): void {
    if (dir) this.protectedRoots.readOnlyRoots.add(resolve(dir));
  }

  addDeniedWriteRoot(dir: string): void {
    if (dir) this.protectedRoots.deniedWriteRoots.add(resolve(dir));
  }

  addDefaultDenyParentRoot(dir: string): void {
    if (dir) this.protectedRoots.defaultDenyParentRoots.add(resolve(dir));
  }

  /**
   * Behaviorally verify that the active driver enforces filesystem and offline
   * network isolation. Throws `SandboxUnavailableError` when confined mode fails.
   */
  async verify(): Promise<ConfinementCheckResult> {
    await this.driver.checkAvailable();
    if (!this.confined) {
      return { ok: true, confined: false, platform: process.platform, mechanism: this.mechanism };
    }

    const probeRoot = join(this.scratchBaseDir, `preflight-${randomUUID()}`);
    const allowedDir = join(probeRoot, 'allowed');
    const forbiddenDir = join(probeRoot, 'forbidden');
    await mkdir(allowedDir, { recursive: true, mode: 0o700 });
    await mkdir(forbiddenDir, { recursive: true, mode: 0o700 });

    const server = createServer((socket) => {
      socket.on('error', () => undefined);
      socket.destroy();
    });
    let listeningPort = 0;
    try {
      await new Promise<void>((res, rej) => {
        server.once('error', rej);
        server.listen(0, '127.0.0.1', () => {
          const addr = server.address();
          if (addr && typeof addr === 'object') listeningPort = addr.port;
          res();
        });
      });

      const nodeExe = this.driver.nodeExecutable ?? process.execPath;
      const probeTimeoutMs = 30_000;
      const positiveFile = join(allowedDir, 'probe-ok.txt');
      const posRes = await this.exec({
        command: nodeExe,
        args: ['-e', `require('node:fs').writeFileSync(${JSON.stringify(positiveFile)}, 'ok')`],
        cwd: allowedDir,
        network: { mode: 'none' },
        writableRoots: [allowedDir],
        timeout: { totalMs: probeTimeoutMs },
      });
      if (posRes.exitCode !== 0) {
        throw new SandboxUnavailableError(
          `Sandbox confinement check positive write failed (exit ${posRes.exitCode}): ${posRes.stderr.trim()}`,
        );
      }

      const forbiddenFile = join(forbiddenDir, 'probe-denied.txt');
      const negFsRes = await this.exec({
        command: nodeExe,
        args: ['-e', `require('node:fs').writeFileSync(${JSON.stringify(forbiddenFile)}, 'nope')`],
        cwd: allowedDir,
        network: { mode: 'none' },
        writableRoots: [allowedDir],
        readableRoots: [forbiddenDir],
        timeout: { totalMs: probeTimeoutMs },
      });
      const escapedExists = await stat(forbiddenFile).then(() => true, () => false);
      if (negFsRes.exitCode === 0 || escapedExists) {
        throw new SandboxUnavailableError(
          'Sandbox confinement check failed: confined process wrote outside allowed writableRoots',
        );
      }

      const netScript = [
        `const net = require('node:net');`,
        `const s = net.connect({ host: '127.0.0.1', port: ${listeningPort} });`,
        `s.on('connect', () => { s.destroy(); process.exit(0); });`,
        `s.on('error', () => { process.exit(42); });`,
        `setTimeout(() => process.exit(43), 3000);`,
      ].join(' ');
      const negNetRes = await this.exec({
        command: nodeExe,
        args: ['-e', netScript],
        cwd: allowedDir,
        network: { mode: 'none' },
        writableRoots: [allowedDir],
        timeout: { totalMs: probeTimeoutMs },
      });
      if (negNetRes.exitCode === 0) {
        throw new SandboxUnavailableError(
          'Sandbox confinement check failed: offline process opened a network connection',
        );
      }

      return { ok: true, confined: true, platform: process.platform, mechanism: this.mechanism };
    } finally {
      await new Promise<void>((res) => server.close(() => res()));
      await makeTreeRemovable(probeRoot);
      await rm(probeRoot, { recursive: true, force: true }).catch(() => undefined);
    }
  }

  async checkHealth(): Promise<ConfinementCheckResult> {
    try {
      return await this.verify();
    } catch (err) {
      return {
        ok: false,
        confined: this.confined,
        platform: process.platform,
        mechanism: this.mechanism,
        reason: err instanceof Error ? err.message : String(err),
      };
    }
  }

  private async prepareExecution(request: SandboxExecRequest): Promise<{
    readonly prepared: PreparedSandboxExec;
    readonly cleanup: () => Promise<void>;
  }> {
    const cwd = resolve(request.cwd);
    const requestedWritable = (request.writableRoots ?? [cwd]).map((p) => resolve(p));
    const requestedReadable = (request.readableRoots ?? []).map((p) => resolve(p));
    const listeners = request.network.mode === 'loopback' ? [] : (request.network.listeners ?? []);
    validateLoopbackListeners(listeners);
    const forwardHostPorts = request.network.mode === 'loopback'
      ? validateForwardHostPorts(request.network.forwardHostPorts)
      : [];
    const scratchFileEntries = validateScratchFiles(request.scratchFiles);
    const unixSocketDir = await validateUnixSocketDir(request.unixSocketDir, requestedWritable);

    await assertWritableRootsSafe(requestedWritable, this.protectedRoots);

    const resolvedShell = request.shell
      ? resolveShellCommand(
          request.command,
          process.platform,
          process.env['ComSpec'] ?? process.env['COMSPEC'],
          typeof request.shell === 'string' ? request.shell : undefined,
        )
      : undefined;
    const targetCommand = resolvedShell ? resolvedShell.command : request.command;
    const targetArgs = resolvedShell ? [...resolvedShell.args] : [...(request.args ?? [])];

    const allowedLoopbackPorts = request.network.mode === 'online'
      ? [...new Set([
          ...this.allowedLoopbackPorts,
          ...(request.network.allowedLoopbackPorts ?? []),
        ])]
      : [];
    const allowLocalLoopback = request.network.mode === 'online'
      && request.network.allowLocalLoopback === true;

    if (!this.confined) {
      await this.driver.checkAvailable();
      return {
        prepared: {
          request,
          cwd,
          targetCommand,
          targetArgs,
          readRoots: [],
          explicitReadRoots: [],
          writableDirs: requestedWritable,
          requestedWritable,
          readOnlyPaths: [],
          strictDenyWriteRoots: [],
          defaultDenyParentRoots: [],
          env: {},
          extraPath: this.extraPath,
          invocationDir: '',
          scratchDir: '',
          homeDir: '',
          allowedLoopbackPorts,
          allowLocalLoopback,
          forwardHostPorts,
          unixSocketDir,
          listeners,
        },
        cleanup: async () => undefined,
      };
    }

    await this.driver.checkAvailable();
    const scratch = await createInvocationScratch(this.scratchBaseDir);
    let cleaned = false;
    const cleanup = async (): Promise<void> => {
      if (cleaned) return;
      cleaned = true;
      await cleanupInvocationScratch(scratch.invocationDir);
    };

    try {
      const writableDirs = await expandCanonicalDirs([...requestedWritable, scratch.scratchDir]);
      const readOnlyPaths = await collectGitMarkerReadOnlyPaths(requestedWritable);
      const env = buildConfinedEnv(scratch, this.extraPath, request.env);

      const toolchainReadRoots: string[] = [];
      if (this.configureToolchain) {
        await configureConfinedToolchain(
          env,
          scratch.cargoHomeDir,
          toolchainReadRoots,
          request.network.mode === 'online',
        );
      }

      await seedScratchFiles(scratch.homeDir, scratchFileEntries);

      const resolvedCmd = !request.shell
        ? await resolveExecutableRealpath(request.command, (env['PATH'] ?? '').split(delimiter))
        : undefined;
      const realNodeExec = await realpath(process.execPath);
      const nodePrefix = dirname(dirname(realNodeExec));
      const commandText = request.shell
        ? request.command
        : [request.command, ...(request.args ?? [])].join(' ');
      const needsNodePrefix =
        this.mechanism !== 'appcontainer' || /\b(?:npm|npx|corepack)(?:\.(?:cmd|bat|exe))?\b/i.test(commandText);
      const resolvedCmdIsNode =
        resolvedCmd !== undefined
        && this.mechanism === 'appcontainer'
        && !needsNodePrefix
        && resolvedCmd.toLowerCase() === realNodeExec.toLowerCase();

      const explicitReadRoots = await resolveWithCanonical([
        ...this.protectedRoots.readOnlyRoots,
        ...this.extraReadRoots,
        ...requestedReadable,
      ]);

      const readRoots = await resolveWithCanonical([
        ...SYSTEM_READ_ROOTS,
        ...(needsNodePrefix ? [nodePrefix] : []),
        process.execPath,
        realNodeExec,
        ...(resolvedCmd ? (resolvedCmdIsNode ? [resolvedCmd] : [resolvedCmd, dirname(resolvedCmd)]) : []),
        ...toolchainReadRoots,
        ...explicitReadRoots,
        ...requestedWritable,
        cwd,
      ]);

      const strictDenySet = new Set<string>();
      for (const entry of collectStrictProtectedEntries(this.protectedRoots)) {
        for (const variant of await resolveCanonicalMaybeMissing(entry.path)) {
          strictDenySet.add(variant);
        }
      }
      const defaultDenySet = new Set<string>();
      for (const parentRoot of this.protectedRoots.defaultDenyParentRoots) {
        for (const variant of await resolveCanonicalMaybeMissing(parentRoot)) {
          defaultDenySet.add(variant);
        }
      }

      return {
        prepared: {
          request,
          cwd,
          targetCommand,
          targetArgs,
          readRoots,
          explicitReadRoots,
          writableDirs,
          requestedWritable,
          readOnlyPaths,
          strictDenyWriteRoots: [...strictDenySet],
          defaultDenyParentRoots: [...defaultDenySet],
          env,
          extraPath: this.extraPath,
          invocationDir: scratch.invocationDir,
          scratchDir: scratch.scratchDir,
          homeDir: scratch.homeDir,
          allowedLoopbackPorts,
          allowLocalLoopback,
          forwardHostPorts,
          unixSocketDir,
          listeners,
        },
        cleanup,
      };
    } catch (error) {
      await cleanup();
      throw error;
    }
  }

  async exec(request: SandboxExecRequest): Promise<SandboxExecResult> {
    if (request.signal?.aborted) {
      return {
        exitCode: 130,
        stdout: '',
        stderr: 'Aborted before start',
        durationMs: 0,
        timedOut: false,
        cancelled: true,
      };
    }

    const { prepared, cleanup } = await this.prepareExecution(request);
    try {
      return await this.driver.exec(prepared);
    } finally {
      await cleanup();
    }
  }

  async spawn(request: SandboxSpawnRequest): Promise<SandboxSpawnHandle> {
    if (!this.driver.spawn) {
      throw new SandboxUnavailableError(
        `Sandbox driver ${this.mechanism} does not support long-running spawn()`,
      );
    }
    const { prepared, cleanup } = await this.prepareExecution(request);
    try {
      const handle = await this.driver.spawn(prepared, { stdio: request.stdio });
      const dispose = async (): Promise<void> => {
        try {
          await handle.dispose();
        } finally {
          await cleanup();
        }
      };
      return {
        child: handle.child,
        exitPromise: handle.exitPromise,
        kill: (signal) => handle.kill(signal),
        dispose,
        [Symbol.asyncDispose]: dispose,
      };
    } catch (error) {
      await cleanup();
      throw error;
    }
  }
}
