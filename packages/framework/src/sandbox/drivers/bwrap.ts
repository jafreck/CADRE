/**
 * Linux bubblewrap (`bwrap`) confinement driver.
 *
 * @module sandbox/drivers/bwrap
 */

import { constants } from 'node:fs';
import { access, lstat } from 'node:fs/promises';
import { join } from 'node:path';
import {
  buildLinuxHostPortForwardBootstrap,
  buildLinuxLoopbackBootstrap,
  openHostPortForwarders,
  type HostPortForwarderSet,
} from '../loopback.js';
import { isInside, isPathInside } from '../policy.js';
import { runProcess, spawnManagedProcess } from '../process-runner.js';
import {
  SandboxUnavailableError,
  type LinuxBwrapArgsInput,
  type PreparedSandboxExec,
  type SandboxDriver,
  type SandboxExecResult,
  type SandboxSpawnHandle,
  type SandboxSpawnStdio,
} from '../types.js';

export function buildLinuxBwrapArgs(input: LinuxBwrapArgsInput): string[] {
  const args: string[] = [
    '--unshare-all',
    '--unshare-user',
    '--disable-userns',
    '--die-with-parent',
    '--new-session',
    '--cap-drop',
    'ALL',
  ];
  if (input.online) {
    args.push('--share-net');
  }
  for (const r of input.readRoots) {
    if (!isInside('/dev', r)) {
      args.push('--ro-bind', r, r);
    }
  }
  args.push('--proc', '/proc', '--dev', '/dev');
  for (const w of input.writableDirs) {
    args.push('--bind', w, w);
  }
  for (const ro of input.readOnlyPaths) {
    args.push('--ro-bind', ro, ro);
  }
  args.push('--chdir', input.cwd, '--');
  return args;
}

export class BwrapDriver implements SandboxDriver {
  readonly mechanism = 'bwrap' as const;
  readonly confined = true;

  async checkAvailable(): Promise<void> {
    try {
      await access('/usr/bin/bwrap', constants.X_OK);
    } catch {
      throw new SandboxUnavailableError('Linux confinement requires /usr/bin/bwrap');
    }
  }

  private async prepareLaunch(prepared: PreparedSandboxExec): Promise<{
    readonly args: string[];
    readonly forwarders?: HostPortForwarderSet;
  }> {
    const nestedReadOnly = [...new Set([
      ...prepared.readOnlyPaths,
      ...prepared.strictDenyWriteRoots.filter((denied) =>
        prepared.writableDirs.some((w) => denied !== w && isPathInside(w, denied)),
      ),
    ])];
    const existingReadOnly: string[] = [];
    for (const ro of nestedReadOnly) {
      if (await lstat(ro).then(() => true, () => false)) {
        existingReadOnly.push(ro);
      }
    }

    const forwardPorts = prepared.forwardHostPorts ?? [];
    let forwarders: HostPortForwarderSet | undefined;
    let writableDirs = prepared.writableDirs;
    let bwrapCmd = prepared.targetCommand;
    let bwrapTargetArgs: readonly string[] = prepared.targetArgs;

    if (forwardPorts.length > 0) {
      const socketDir = join(prepared.invocationDir, 'fwd-sockets');
      forwarders = await openHostPortForwarders(forwardPorts, socketDir);
      writableDirs = [...prepared.writableDirs, socketDir];
      bwrapCmd = process.execPath;
      bwrapTargetArgs = [
        '-e',
        buildLinuxHostPortForwardBootstrap(
          socketDir,
          forwarders.ports,
          prepared.targetCommand,
          prepared.targetArgs,
        ),
      ];
    } else if (prepared.listeners.length > 0) {
      bwrapCmd = process.execPath;
      bwrapTargetArgs = [
        '-e',
        buildLinuxLoopbackBootstrap(prepared.listeners, prepared.targetCommand, prepared.targetArgs),
      ];
    }

    const bwrapArgs = buildLinuxBwrapArgs({
      online: prepared.request.network.mode === 'online',
      cwd: prepared.cwd,
      readRoots: prepared.readRoots,
      writableDirs,
      readOnlyPaths: existingReadOnly,
    });

    return {
      args: [...bwrapArgs, bwrapCmd, ...bwrapTargetArgs],
      forwarders,
    };
  }

  async exec(prepared: PreparedSandboxExec): Promise<SandboxExecResult> {
    const launch = await this.prepareLaunch(prepared);
    try {
      return await runProcess({
        command: '/usr/bin/bwrap',
        args: launch.args,
        cwd: prepared.cwd,
        env: prepared.env,
        stdin: prepared.request.stdin,
        timeout: prepared.request.timeout,
        onOutput: prepared.request.onOutput,
        maxBuffer: prepared.request.maxBuffer,
        signal: prepared.request.signal,
      });
    } finally {
      await launch.forwarders?.close();
    }
  }

  async spawn(
    prepared: PreparedSandboxExec,
    options?: { readonly stdio?: SandboxSpawnStdio },
  ): Promise<SandboxSpawnHandle> {
    const launch = await this.prepareLaunch(prepared);
    try {
      return spawnManagedProcess({
        command: '/usr/bin/bwrap',
        args: launch.args,
        cwd: prepared.cwd,
        env: prepared.env,
        stdio: options?.stdio,
        onDispose: async () => {
          await launch.forwarders?.close();
        },
      });
    } catch (error) {
      await launch.forwarders?.close();
      throw error;
    }
  }
}
