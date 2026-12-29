/**
 * Linux bubblewrap (`bwrap`) confinement driver.
 *
 * @module sandbox/drivers/bwrap
 */

import { constants } from 'node:fs';
import { access, lstat, realpath } from 'node:fs/promises';
import { buildLinuxLoopbackBootstrap } from '../loopback.js';
import { isInside, isPathInside } from '../policy.js';
import { runProcess } from '../process-runner.js';
import {
  SandboxUnavailableError,
  type LinuxBwrapArgsInput,
  type PreparedSandboxExec,
  type SandboxCapabilities,
  type SandboxDriver,
  type SandboxExecResult,
} from '../types.js';
import {
  buildBwrapForwardBootstrapArgs,
  openHostPortForwarders,
  resolveBwrapForwardBootstrapPath,
} from './bwrap-forward.js';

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
  readonly capabilities: SandboxCapabilities = Object.freeze({
    loopback: true,
    forwardHostPorts: true,
    loopbackListeners: true,
  });

  async checkAvailable(): Promise<void> {
    try {
      await access('/usr/bin/bwrap', constants.X_OK);
    } catch {
      throw new SandboxUnavailableError('Linux confinement requires /usr/bin/bwrap');
    }
  }

  async exec(prepared: PreparedSandboxExec): Promise<SandboxExecResult> {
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
    if (forwardPorts.length > 0 && prepared.listeners.length > 0) {
      throw new SandboxUnavailableError(
        'BwrapDriver cannot combine loopback listeners and forwardHostPorts in one invocation',
      );
    }

    await using forwarders = forwardPorts.length > 0
      ? await openHostPortForwarders(forwardPorts)
      : undefined;

    let bwrapCmd = prepared.targetCommand;
    let bwrapTargetArgs: readonly string[] = prepared.targetArgs;
    if (forwarders) {
      const bootstrapPath = await realpath(resolveBwrapForwardBootstrapPath());
      existingReadOnly.push(forwarders.socketDir, bootstrapPath);
      bwrapCmd = process.execPath;
      bwrapTargetArgs = buildBwrapForwardBootstrapArgs(
        bootstrapPath,
        forwarders.socketDir,
        forwarders.ports,
        prepared.targetCommand,
        prepared.targetArgs,
      );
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
      writableDirs: prepared.writableDirs,
      readOnlyPaths: existingReadOnly,
    });

    return await runProcess({
      command: '/usr/bin/bwrap',
      args: [...bwrapArgs, bwrapCmd, ...bwrapTargetArgs],
      cwd: prepared.cwd,
      env: prepared.env,
      stdin: prepared.request.stdin,
      timeout: prepared.request.timeout,
      onOutput: prepared.request.onOutput,
      maxBuffer: prepared.request.maxBuffer,
      signal: prepared.request.signal,
    });
  }
}
