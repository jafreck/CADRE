/**
 * macOS Seatbelt (`sandbox-exec`) confinement driver.
 *
 * @module sandbox/drivers/seatbelt
 */

import { constants } from 'node:fs';
import { access } from 'node:fs/promises';
import { openLoopbackListeners } from '../loopback.js';
import { runProcess, spawnManagedProcess } from '../process-runner.js';
import {
  SandboxUnavailableError,
  type MacSeatbeltProfileInput,
  type PreparedSandboxExec,
  type SandboxDriver,
  type SandboxExecResult,
  type SandboxSpawnHandle,
  type SandboxSpawnStdio,
} from '../types.js';

export function buildMacSeatbeltProfile(input: MacSeatbeltProfileInput): string {
  const subpathList = (entries: readonly string[]): string =>
    entries.map((p) => `(subpath ${JSON.stringify(p)})`).join(' ');
  const literalList = (entries: readonly string[]): string =>
    entries.map((p) => `(literal ${JSON.stringify(p)})`).join(' ');

  const rules: string[] = [
    '(version 1)',
    '(deny default)',
    '(allow process-exec process-fork sysctl-read file-read-metadata)',
    '(allow file-read* (literal "/"))',
    '(allow signal (target same-sandbox))',
  ];

  if (input.readRoots.length > 0) {
    rules.push(`(allow file-read* file-map-executable ${subpathList(input.readRoots)})`);
  }

  if (input.defaultDenyParentRoots.length > 0) {
    rules.push(`(deny file-write* ${subpathList(input.defaultDenyParentRoots)})`);
  }

  if (input.writableDirs.length > 0) {
    rules.push(`(allow file-read* file-map-executable file-write* ${subpathList(input.writableDirs)})`);
  }

  rules.push('(allow file-write-data (literal "/dev/null"))');
  rules.push('(allow pseudo-tty)');
  rules.push('(allow file-read-data file-write-data file-ioctl (literal "/dev/ptmx"))');
  rules.push(
    '(allow file-read-data file-write-data file-ioctl (require-all (regex #"^/dev/ttys[0-9]+$") (extension "com.apple.sandbox.pty")))',
  );
  rules.push('(deny file-link)');
  if (input.writableDirs.length > 0) {
    rules.push(`(allow file-link ${subpathList(input.writableDirs)})`);
  }

  const denySubpaths = [...input.strictDenyWriteRoots, ...input.readOnlyPaths];
  const denyLiterals = [...input.writableDirs];
  if (denySubpaths.length > 0 || denyLiterals.length > 0) {
    const parts: string[] = [];
    if (denyLiterals.length > 0) parts.push(literalList(denyLiterals));
    if (denySubpaths.length > 0) parts.push(subpathList(denySubpaths));
    rules.push(`(deny file-write* ${parts.join(' ')})`);
  }
  if (denySubpaths.length > 0) {
    rules.push(`(deny file-link ${subpathList(denySubpaths)})`);
  }

  const isValidPort = (port: number): boolean =>
    Number.isInteger(port) && port > 0 && port <= 65535;
  const listenerPorts = (input.loopbackListenerPorts ?? []).filter(isValidPort);

  if (input.network.mode === 'online') {
    const validPorts = input.allowedLoopbackPorts.filter(isValidPort);
    const outboundPorts = [...new Set([...validPorts, ...listenerPorts])];
    const outboundTargets = [
      '(remote tcp "*:443")',
      ...(input.allowLocalLoopback
        ? ['(remote tcp "localhost:*")']
        : outboundPorts.map((port) => `(remote tcp "localhost:${port}")`)),
      '(literal "/private/var/run/mDNSResponder")',
    ];
    rules.push(
      `(allow network-outbound ${outboundTargets.join(' ')})`,
      ...(input.allowLocalLoopback
        ? [
            '(allow network-bind (local tcp "localhost:*"))',
            '(allow network-inbound (local tcp "localhost:*"))',
          ]
        : listenerPorts.length > 0
          ? [`(allow network-inbound ${listenerPorts.map((port) => `(local tcp "localhost:${port}")`).join(' ')})`]
          : []),
      '(allow mach-lookup (global-name "com.apple.dnssd.service") (global-name "com.apple.trustd.agent") (global-name "com.apple.SecurityServer"))',
    );
  } else if (input.network.mode === 'loopback') {
    rules.push(
      '(deny network*)',
      '(allow network-bind (local ip "localhost:*"))',
      '(allow network-inbound (local ip "localhost:*"))',
      '(allow network-outbound (remote ip "localhost:*"))',
    );
  } else {
    rules.push('(deny network*)');
    if (listenerPorts.length > 0) {
      rules.push(
        `(allow network-outbound ${listenerPorts.map((port) => `(remote tcp "localhost:${port}")`).join(' ')})`,
        `(allow network-inbound ${listenerPorts.map((port) => `(local tcp "localhost:${port}")`).join(' ')})`,
      );
    }
  }

  if (input.unixSocketDir !== undefined) {
    const socketPaths = `(subpath ${JSON.stringify(input.unixSocketDir)})`;
    rules.push(
      '(allow system-socket (socket-domain AF_UNIX))',
      `(allow network-bind (local unix-socket ${socketPaths}))`,
      `(allow network-outbound (remote unix-socket ${socketPaths}))`,
    );
  }

  return rules.join('\n');
}

export class SeatbeltDriver implements SandboxDriver {
  readonly mechanism = 'seatbelt' as const;
  readonly confined = true;

  async checkAvailable(): Promise<void> {
    try {
      await access('/usr/bin/sandbox-exec', constants.X_OK);
    } catch {
      throw new SandboxUnavailableError('macOS confinement requires /usr/bin/sandbox-exec');
    }
  }

  async exec(prepared: PreparedSandboxExec): Promise<SandboxExecResult> {
    using loopback = await openLoopbackListeners(prepared.listeners);
    const sbpl = buildMacSeatbeltProfile({
      network: prepared.request.network,
      readRoots: prepared.readRoots,
      writableDirs: prepared.writableDirs,
      strictDenyWriteRoots: prepared.strictDenyWriteRoots,
      defaultDenyParentRoots: prepared.defaultDenyParentRoots,
      readOnlyPaths: prepared.readOnlyPaths,
      allowedLoopbackPorts: prepared.allowedLoopbackPorts,
      allowLocalLoopback: prepared.allowLocalLoopback,
      unixSocketDir: prepared.unixSocketDir,
      loopbackListenerPorts: loopback.ports,
    });
    return await runProcess({
      command: '/usr/bin/sandbox-exec',
      args: ['-p', sbpl, prepared.targetCommand, ...prepared.targetArgs],
      cwd: prepared.cwd,
      env: { ...prepared.env, ...loopback.environment },
      stdin: prepared.request.stdin,
      timeout: prepared.request.timeout,
      onOutput: prepared.request.onOutput,
      maxBuffer: prepared.request.maxBuffer,
      signal: prepared.request.signal,
      inheritedFds: loopback.listeners,
    });
  }

  async spawn(
    prepared: PreparedSandboxExec,
    options?: { readonly stdio?: SandboxSpawnStdio },
  ): Promise<SandboxSpawnHandle> {
    const loopback = await openLoopbackListeners(prepared.listeners);
    const sbpl = buildMacSeatbeltProfile({
      network: prepared.request.network,
      readRoots: prepared.readRoots,
      writableDirs: prepared.writableDirs,
      strictDenyWriteRoots: prepared.strictDenyWriteRoots,
      defaultDenyParentRoots: prepared.defaultDenyParentRoots,
      readOnlyPaths: prepared.readOnlyPaths,
      allowedLoopbackPorts: prepared.allowedLoopbackPorts,
      allowLocalLoopback: prepared.allowLocalLoopback,
      unixSocketDir: prepared.unixSocketDir,
      loopbackListenerPorts: loopback.ports,
    });
    try {
      return spawnManagedProcess({
        command: '/usr/bin/sandbox-exec',
        args: ['-p', sbpl, prepared.targetCommand, ...prepared.targetArgs],
        cwd: prepared.cwd,
        env: { ...prepared.env, ...loopback.environment },
        stdio: options?.stdio,
        inheritedFds: loopback.listeners,
        onDispose: () => {
          loopback.close();
        },
      });
    } catch (error) {
      loopback.close();
      throw error;
    }
  }
}
