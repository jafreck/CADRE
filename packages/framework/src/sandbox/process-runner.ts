/**
 * Unified subprocess runner with detached process-group teardown,
 * three-axis monotonic timeouts, abort handling, and Windows `.cmd` unwrapping.
 *
 * @module sandbox/process-runner
 */

import { execFile, spawn, type ChildProcess } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { platform } from 'node:os';
import { dirname } from 'node:path';
import { StringDecoder } from 'node:string_decoder';
import { ThreeAxisTimeoutController } from './timeout.js';
import type { SandboxExecResult, SandboxOutputControls, TimeoutAxis, TimeoutPolicy } from './types.js';

/**
 * File descriptor transferred to a spawned child at stdio slot `3 + index`.
 *
 * When `[Symbol.dispose]` is present, `runProcess()` invokes it synchronously
 * immediately after `spawn()` duplicates the FD into the child (and also if
 * `runProcess()` aborts or fails before spawning), guaranteeing the parent
 * releases its copy of the descriptor instead of competing with the child.
 */
export interface InheritedFd extends Partial<Disposable> {
  readonly fd: number;
}

export interface ProcessRunRequest {
  readonly command: string;
  readonly args?: readonly string[];
  readonly cwd: string;
  readonly env: NodeJS.ProcessEnv;
  readonly stdin?: string;
  readonly timeout?: TimeoutPolicy;
  readonly onOutput?: (chunk: string, stream: 'stdout' | 'stderr', controls?: SandboxOutputControls) => void;
  readonly maxBuffer?: number;
  readonly signal?: AbortSignal;
  readonly inheritedFds?: readonly InheritedFd[];
  readonly killGraceMs?: number;
}

export class ProcessExecutionError extends Error {
  readonly command: string;
  readonly args: readonly string[];
  readonly exitCode: number;
  readonly signal?: string;
  readonly timedOut: boolean;
  readonly cancelled: boolean;
  readonly cancelReason?: unknown;
  readonly durationMs: number;
  readonly stdout: string;
  readonly stderr: string;
  readonly result: SandboxExecResult;

  constructor(command: string, args: readonly string[], result: SandboxExecResult, message?: string) {
    const cancelDetail = result.cancelReason instanceof Error
      ? result.cancelReason.message
      : typeof result.cancelReason === 'string' && result.cancelReason.trim().length > 0
        ? result.cancelReason.trim()
        : undefined;
    const reason = result.cancelled
      ? cancelDetail
        ? `cancelled (${cancelDetail})`
        : 'cancelled'
      : result.timedOut
        ? `timed out after ${result.durationMs}ms${result.timeoutAxis ? ` (${result.timeoutAxis})` : ''}`
        : result.signal
          ? `terminated by signal ${result.signal}`
          : `exited with code ${result.exitCode}`;
    const detail = result.stderr.trim();
    super(
      message ??
        `Command "${command}${args.length ? ` ${args.join(' ')}` : ''}" ${reason}${detail ? `: ${detail.slice(0, 500)}` : ''}`,
    );
    this.name = 'ProcessExecutionError';
    this.command = command;
    this.args = [...args];
    this.exitCode = result.exitCode;
    this.signal = result.signal;
    this.timedOut = result.timedOut;
    this.cancelled = result.cancelled;
    this.cancelReason = result.cancelReason;
    this.durationMs = result.durationMs;
    this.stdout = result.stdout;
    this.stderr = result.stderr;
    this.result = result;
  }
}

export function isProcessGroupAlive(pgid: number): boolean {
  if (platform() === 'win32') return false;
  try {
    process.kill(-pgid, 0);
    return true;
  } catch {
    return false;
  }
}

export function stripVSCodeEnv(
  env: Record<string, string | undefined>,
): Record<string, string | undefined> {
  const cleaned: Record<string, string | undefined> = {};
  for (const [key, value] of Object.entries(env)) {
    if (
      key.startsWith('VSCODE_')
      || key === 'ELECTRON_RUN_AS_NODE'
      || key === 'TERM_PROGRAM'
      || key === 'TERM_PROGRAM_VERSION'
      || key === 'COLORTERM'
    ) {
      continue;
    }
    cleaned[key] = value;
  }
  return cleaned;
}

function quoteWindowsCmdArg(arg: string): string {
  const escaped = arg.replaceAll('"', '""');
  return arg.length === 0 || /[\s&()<>^|"%!]/.test(escaped) ? `"${escaped}"` : escaped;
}

export function unwrapWindowsCmdWrapper(
  executable: string,
  args: readonly string[],
): { readonly executable: string; readonly args: string[] } | undefined {
  let content: string;
  try {
    content = readFileSync(executable, 'utf8');
  } catch {
    return undefined;
  }
  const lines = content
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0 && line.toLowerCase() !== '@echo off');
  if (lines.length !== 1) return undefined;
  const match = /^"([^"]+)"\s+"([^"]+)"\s+%\*$/.exec(lines[0]!);
  if (!match) return undefined;
  const dir = dirname(executable);
  const expand = (value: string) => value.replaceAll('%~dp0', `${dir}\\`).replaceAll('%dp0%', `${dir}\\`);
  return {
    executable: expand(match[1]!),
    args: [expand(match[2]!), ...args],
  };
}

export function resolveSpawnInvocation(
  executable: string,
  args: readonly string[],
  targetPlatform: NodeJS.Platform = process.platform,
  comSpec: string | undefined = process.env['ComSpec'] ?? process.env['COMSPEC'],
): { readonly executable: string; readonly args: string[]; readonly windowsVerbatimArguments: boolean } {
  if (targetPlatform !== 'win32') {
    return { executable, args: [...args], windowsVerbatimArguments: false };
  }
  const base = executable.toLowerCase();
  if (
    (base === 'cmd.exe' || base.endsWith('\\cmd.exe') || base.endsWith('/cmd.exe'))
    && args.length === 4
    && args[0]?.toLowerCase() === '/d'
    && args[1]?.toLowerCase() === '/s'
    && args[2]?.toLowerCase() === '/c'
  ) {
    return {
      executable,
      args: ['/d', '/s', '/c', `"${args[3]}"`],
      windowsVerbatimArguments: true,
    };
  }
  if (/\.(?:cmd|bat)$/i.test(executable)) {
    const unwrapped = unwrapWindowsCmdWrapper(executable, args);
    if (unwrapped) {
      return { executable: unwrapped.executable, args: unwrapped.args, windowsVerbatimArguments: false };
    }
    const inner = [executable, ...args].map(quoteWindowsCmdArg).join(' ');
    return {
      executable: comSpec || 'cmd.exe',
      args: ['/d', '/s', '/c', `"${inner}"`],
      windowsVerbatimArguments: true,
    };
  }
  return { executable, args: [...args], windowsVerbatimArguments: false };
}

export function resolveShellCommand(
  command: string,
  targetPlatform: NodeJS.Platform = process.platform,
  comSpec: string | undefined = process.env['ComSpec'] ?? process.env['COMSPEC'],
  shellExecutable?: string,
): { readonly command: string; readonly args: readonly string[] } {
  const explicit = shellExecutable?.trim() || undefined;
  if (targetPlatform === 'win32') {
    const exe = explicit ?? (comSpec || 'cmd.exe');
    const isPowerShell = /(?:^|[/\\])(?:pwsh|powershell)(?:\.exe)?$/i.test(exe);
    return {
      command: exe,
      args: isPowerShell ? ['-NoProfile', '-Command', command] : ['/d', '/s', '/c', command],
    };
  }
  return {
    command: explicit ?? '/bin/sh',
    args: ['-c', command],
  };
}

const trackedProcesses = new Set<ChildProcess>();

export function trackProcess(child: ChildProcess): void {
  trackedProcesses.add(child);
  const remove = (): void => {
    trackedProcesses.delete(child);
  };
  child.once('exit', remove);
  child.once('close', remove);
  child.once('error', remove);
}

export function getTrackedProcessCount(): number {
  return trackedProcesses.size;
}

export function killAllTrackedProcesses(): void {
  const useProcessGroup = process.platform !== 'win32';
  for (const child of [...trackedProcesses]) {
    const pid = child.pid;
    if (useProcessGroup && pid !== undefined && pid > 0) {
      try {
        process.kill(-pid, 'SIGTERM');
        continue;
      } catch {
        // Fall back to direct kill
      }
    }
    try {
      child.kill('SIGTERM');
    } catch {
      // Ignore already exited
    }
  }
  trackedProcesses.clear();
}

function collectInheritedFds(fds: readonly InheritedFd[] | undefined): DisposableStack {
  const stack = new DisposableStack();
  for (const entry of fds ?? []) {
    if (typeof entry[Symbol.dispose] === 'function') {
      stack.use(entry as Disposable);
    }
  }
  return stack;
}

export async function runProcess(request: ProcessRunRequest): Promise<SandboxExecResult> {
  if (request.signal?.aborted) {
    collectInheritedFds(request.inheritedFds).dispose();
    return {
      exitCode: 130,
      stdout: '',
      stderr: 'Aborted before start',
      durationMs: 0,
      timedOut: false,
      cancelled: true,
      ...(request.signal.reason !== undefined ? { cancelReason: request.signal.reason } : {}),
    };
  }

  const startedAt = performance.now();
  const useProcessGroup = process.platform !== 'win32';
  const killGraceMs = request.killGraceMs ?? 1500;
  const maxBuffer = request.maxBuffer;

  return new Promise<SandboxExecResult>((resolvePromise, rejectPromise) => {
    let hardTimer: ReturnType<typeof setTimeout> | undefined;

    const sendSig = (target: ChildProcess, sig: NodeJS.Signals): void => {
      const pid = target.pid;
      if (useProcessGroup && pid !== undefined && pid > 0) {
        try {
          process.kill(-pid, sig);
          return;
        } catch {
          // Fall back to direct child kill
        }
      }
      try {
        target.kill(sig);
      } catch {
        // Process already exited
      }
    };

    const killChildTree = (target: ChildProcess): void => {
      sendSig(target, 'SIGTERM');
      if (!useProcessGroup && target.pid !== undefined && target.pid > 0) {
        execFile('taskkill', ['/T', '/F', '/PID', String(target.pid)], () => undefined);
      }
      if (hardTimer) clearTimeout(hardTimer);
      hardTimer = setTimeout(() => {
        sendSig(target, 'SIGKILL');
      }, killGraceMs);
      hardTimer.unref();
    };

    const invocation = resolveSpawnInvocation(
      request.command,
      request.args ?? [],
      process.platform,
      request.env['ComSpec'] ?? request.env['COMSPEC'],
    );
    const stdio: Array<'pipe' | number> = [
      'pipe',
      'pipe',
      'pipe',
      ...(request.inheritedFds?.map(({ fd }) => fd) ?? []),
    ];

    let spawned: ChildProcess | undefined;
    try {
      using _inherited = collectInheritedFds(request.inheritedFds);
      spawned = spawn(invocation.executable, invocation.args, {
        cwd: request.cwd,
        env: request.env,
        detached: useProcessGroup,
        stdio,
        ...(invocation.windowsVerbatimArguments ? { windowsVerbatimArguments: true } : {}),
      });
    } catch (err) {
      if (spawned !== undefined) {
        spawned.on('error', () => undefined);
        spawned.stdin?.on('error', () => undefined);
        spawned.stdin?.destroy();
        killChildTree(spawned);
      }
      rejectPromise(err);
      return;
    }

    const child = spawned;
    trackProcess(child);
    const stdin = child.stdin!;
    const stdout = child.stdout!;
    const stderr = child.stderr!;

    const stdoutChunks: Buffer[] = [];
    const stderrChunks: Buffer[] = [];
    let stdoutBytes = 0;
    let stderrBytes = 0;
    let timedOut = false;
    let timeoutAxis: TimeoutAxis | undefined;
    let cancelled = false;
    let cancelReason: unknown;
    let settled = false;

    const timeoutController = new ThreeAxisTimeoutController({
      inactivityMs: request.timeout?.inactivityMs,
      progressMs: request.timeout?.progressMs,
      totalMs: request.timeout?.totalMs,
      onTimeout: (axis) => {
        if (settled || cancelled) return;
        timedOut = true;
        timeoutAxis = axis;
        killChildTree(child);
      },
    });

    const outputControls: SandboxOutputControls = {
      noteProgress: () => timeoutController.noteProgress(),
    };
    const stdoutDecoder = new StringDecoder('utf8');
    const stderrDecoder = new StringDecoder('utf8');

    const emitDecoded = (text: string, stream: 'stdout' | 'stderr'): void => {
      if (!text) return;
      if (request.timeout?.isProgress?.(text, stream)) {
        timeoutController.noteProgress();
      }
      request.onOutput?.(text, stream, outputControls);
    };

    const appendChunk = (
      chunk: Buffer,
      target: Buffer[],
      currentBytes: number,
    ): number => {
      if (maxBuffer === undefined) {
        target.push(chunk);
        return currentBytes + chunk.length;
      }
      const remaining = maxBuffer - currentBytes;
      if (remaining > 0) {
        target.push(chunk.length <= remaining ? chunk : chunk.subarray(0, remaining));
        return currentBytes + Math.min(chunk.length, remaining);
      }
      return currentBytes;
    };

    stdout.on('data', (chunk: Buffer) => {
      stdoutBytes = appendChunk(chunk, stdoutChunks, stdoutBytes);
      timeoutController.noteActivity();
      if (request.timeout?.isProgress || request.onOutput) {
        emitDecoded(stdoutDecoder.write(chunk), 'stdout');
      }
    });
    stdout.on('end', () => {
      if (request.timeout?.isProgress || request.onOutput) {
        emitDecoded(stdoutDecoder.end(), 'stdout');
      }
    });

    stderr.on('data', (chunk: Buffer) => {
      stderrBytes = appendChunk(chunk, stderrChunks, stderrBytes);
      timeoutController.noteActivity();
      if (request.timeout?.isProgress || request.onOutput) {
        emitDecoded(stderrDecoder.write(chunk), 'stderr');
      }
    });
    stderr.on('end', () => {
      if (request.timeout?.isProgress || request.onOutput) {
        emitDecoded(stderrDecoder.end(), 'stderr');
      }
    });

    const onAbort = (): void => {
      if (settled || timedOut) return;
      cancelled = true;
      cancelReason = request.signal?.reason;
      killChildTree(child);
    };
    request.signal?.addEventListener('abort', onAbort, { once: true });
    if (request.signal?.aborted) {
      onAbort();
    }

    const cleanupListeners = (): void => {
      timeoutController.dispose();
      if (hardTimer) {
        clearTimeout(hardTimer);
        hardTimer = undefined;
      }
      request.signal?.removeEventListener('abort', onAbort);
    };

    child.on('error', (err) => {
      if (settled) return;
      settled = true;
      cleanupListeners();
      rejectPromise(err);
    });

    child.on('close', (code, sig) => {
      if (settled) return;
      settled = true;
      if (
        (timedOut || cancelled)
        && useProcessGroup
        && child.pid !== undefined
        && isProcessGroupAlive(child.pid)
      ) {
        sendSig(child, 'SIGKILL');
      }
      cleanupListeners();
      resolvePromise({
        exitCode: code ?? (timedOut ? 124 : cancelled ? 130 : 1),
        stdout: Buffer.concat(stdoutChunks).toString('utf-8'),
        stderr: Buffer.concat(stderrChunks).toString('utf-8'),
        durationMs: Math.max(0, Math.round(performance.now() - startedAt)),
        timedOut,
        ...(timeoutAxis !== undefined ? { timeoutAxis } : {}),
        cancelled,
        ...(cancelled && cancelReason !== undefined ? { cancelReason } : {}),
        ...(sig ? { signal: sig } : {}),
      });
    });

    stdin.on('error', () => undefined);
    if (request.stdin !== undefined) {
      stdin.end(request.stdin, 'utf-8');
    } else {
      stdin.end();
    }
  });
}
