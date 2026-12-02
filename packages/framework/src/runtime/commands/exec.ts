import { spawn, type ChildProcess, type SpawnOptions } from 'node:child_process';
import { platform } from 'node:os';

export interface ProcessResult {
  exitCode: number | null;
  stdout: string;
  stderr: string;
  signal: NodeJS.Signals | null;
  timedOut: boolean;
  /** True when the process was terminated because the caller's AbortSignal aborted. */
  cancelled?: boolean;
  /** Elapsed wall-clock time in milliseconds. */
  duration: number;
  /** True when stdout exceeded `maxBuffer` and trailing bytes were dropped from the in-memory buffer. */
  stdoutTruncated?: boolean;
  /** True when stderr exceeded `maxBuffer` and trailing bytes were dropped from the in-memory buffer. */
  stderrTruncated?: boolean;
}

/**
 * Rich error thrown when a spawned process fails (non-zero exit, timeout, or
 * cancellation), preserving full stdout, stderr, exit status, signal, timeout,
 * and cancellation metadata.
 */
export class ProcessExecutionError extends Error {
  readonly command: string;
  readonly args: readonly string[];
  readonly exitCode: number | null;
  readonly signal: NodeJS.Signals | null;
  readonly timedOut: boolean;
  readonly cancelled: boolean;
  readonly duration: number;
  readonly stdout: string;
  readonly stderr: string;
  readonly result: ProcessResult;

  constructor(command: string, args: readonly string[], result: ProcessResult, message?: string) {
    const cancelled = result.cancelled === true;
    const reason = cancelled
      ? 'cancelled'
      : result.timedOut
        ? `timed out after ${result.duration}ms`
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
    this.cancelled = cancelled;
    this.duration = result.duration;
    this.stdout = result.stdout;
    this.stderr = result.stderr;
    this.result = result;
  }
}

/** Assert a ProcessResult succeeded (exitCode === 0, not timedOut, not cancelled), throwing ProcessExecutionError otherwise. */
export function assertProcessSuccess(
  command: string,
  args: readonly string[],
  result: ProcessResult,
): ProcessResult {
  if (result.exitCode !== 0 || result.timedOut || result.cancelled) {
    throw new ProcessExecutionError(command, args, result);
  }
  return result;
}

export interface SpawnOpts {
  cwd?: string;
  env?: Record<string, string | undefined>;
  timeout?: number;
  shell?: string | boolean;
  /** Optional streaming callback invoked with each decoded stdout/stderr chunk. */
  onData?: (chunk: string, stream: 'stdout' | 'stderr') => void;
  /** Optional AbortSignal to cancel the spawned process tree. */
  signal?: AbortSignal;
  /** Maximum bytes to buffer in memory per stream (stdout/stderr). Defaults to unbounded. */
  maxBuffer?: number;
  /** Optional grace period (ms) after 'exit' before forcing completion if child descriptors remain open. */
  exitCloseGraceMs?: number;
  /** Grace period (ms) between SIGTERM and SIGKILL when terminating a process group. Defaults to 5000ms (or 500ms on explicit abort). */
  killGraceMs?: number;
}

/** Check whether a POSIX process group still has any living members. */
export function isProcessGroupAlive(pgid: number): boolean {
  if (platform() === 'win32') return false;
  try {
    process.kill(-pgid, 0);
    return true;
  } catch {
    return false;
  }
}

/** Send a signal to a detached process group, falling back to the single PID. */
function signalProcessGroup(pid: number, sig: NodeJS.Signals): void {
  if (platform() !== 'win32') {
    try {
      process.kill(-pid, sig);
      return;
    } catch {
      // Fall back to direct PID
    }
  }
  try {
    process.kill(pid, sig);
  } catch {
    // Process already exited
  }
}

/**
 * Terminate a detached process group with SIGTERM, escalating to SIGKILL
 * after `graceMs` if any descendant in the group survives.
 */
export async function terminateProcessGroup(pid: number, graceMs = 1_000): Promise<void> {
  signalProcessGroup(pid, 'SIGTERM');
  if (platform() === 'win32') {
    return;
  }

  const deadline = Date.now() + Math.max(0, graceMs);
  while (isProcessGroupAlive(pid) && Date.now() < deadline) {
    await new Promise<void>((r) => setTimeout(r, 25));
  }

  if (isProcessGroupAlive(pid)) {
    signalProcessGroup(pid, 'SIGKILL');
    const killDeadline = Date.now() + 1_000;
    while (isProcessGroupAlive(pid) && Date.now() < killDeadline) {
      await new Promise<void>((r) => setTimeout(r, 25));
    }
  }
}

/**
 * Strip VS Code IPC environment variables to ensure truly headless execution.
 * Pass additionalPrefixes to strip extra keys/prefixes beyond the built-in list.
 */
export function stripVSCodeEnv(
  env: Record<string, string | undefined>,
  additionalPrefixes?: string[],
): Record<string, string | undefined> {
  const stripped = { ...env };
  const prefixes = [
    'VSCODE_',
    'ELECTRON_',
    'TERM_PROGRAM_VERSION',
    'ORIGINAL_XDG_CURRENT_DESKTOP',
    ...(additionalPrefixes ?? []),
  ];
  for (const key of Object.keys(stripped)) {
    if (prefixes.some(p => key.startsWith(p))) {
      delete stripped[key];
    }
  }
  return stripped;
}

/**
 * Spawn a child process and collect its output.
 * Returns a ProcessResult when the process exits or times out.
 */
export function spawnProcess(
  command: string,
  args: string[],
  opts: SpawnOpts = {},
): { promise: Promise<ProcessResult>; process: ChildProcess } {
  const spawnOpts: SpawnOptions = {
    cwd: opts.cwd,
    env: opts.env as NodeJS.ProcessEnv,
    stdio: ['pipe', 'pipe', 'pipe'],
    shell: opts.shell,
    detached: true,
  };

  const child = spawn(command, args, spawnOpts);
  child.unref();

  const promise = new Promise<ProcessResult>((resolve) => {
    const stdoutChunks: Buffer[] = [];
    const stderrChunks: Buffer[] = [];
    let stdoutBytes = 0;
    let stderrBytes = 0;
    let stdoutTruncated = false;
    let stderrTruncated = false;
    let timedOut = false;
    let cancelled = false;
    let terminationRequested = false;
    let exited = false;
    let settled = false;
    let exitCode: number | null = null;
    let exitSignal: NodeJS.Signals | null = null;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let killTimer: ReturnType<typeof setTimeout> | undefined;
    let closeFallbackTimer: ReturnType<typeof setTimeout> | undefined;
    const startTime = Date.now();
    const maxBuffer = opts.maxBuffer;
    const childPid = child.pid;

    const sendTreeSignal = (sig: NodeJS.Signals): void => {
      if (childPid != null && platform() !== 'win32') {
        try {
          process.kill(-childPid, sig);
          return;
        } catch {
          // Fall back to direct child.kill
        }
      }
      try {
        child.kill(sig);
      } catch {
        // Process may already be dead
      }
    };

    const terminateProcessTree = (graceMs: number): void => {
      terminationRequested = true;
      sendTreeSignal('SIGTERM');
      // Force kill the entire process group if parent OR any descendant survives
      if (!killTimer) {
        killTimer = setTimeout(() => {
          killTimer = undefined;
          const groupAlive = childPid != null && isProcessGroupAlive(childPid);
          if (!exited || groupAlive) {
            sendTreeSignal('SIGKILL');
          }
        }, graceMs);
        killTimer.unref?.();
      }
    };

    const onAbort = (): void => {
      cancelled = true;
      terminateProcessTree(opts.killGraceMs ?? 500);
    };

    if (opts.signal) {
      if (opts.signal.aborted) {
        onAbort();
      } else {
        opts.signal.addEventListener('abort', onAbort, { once: true });
      }
    }

    const cleanup = (): void => {
      if (timer) {
        clearTimeout(timer);
        timer = undefined;
      }
      if (killTimer) {
        clearTimeout(killTimer);
        killTimer = undefined;
      }
      if (closeFallbackTimer) {
        clearTimeout(closeFallbackTimer);
        closeFallbackTimer = undefined;
      }
      opts.signal?.removeEventListener('abort', onAbort);
    };

    const finalize = (code: number | null, signal: NodeJS.Signals | null, errorMessage?: string): void => {
      if (settled) return;
      settled = true;
      exited = true;
      // If termination was requested and descendants are still alive in the process group,
      // sweep them with SIGKILL so cancellation/timeout never leaks orphaned grandchildren.
      if (terminationRequested && childPid != null && isProcessGroupAlive(childPid)) {
        sendTreeSignal('SIGKILL');
      }
      cleanup();
      if (opts.exitCloseGraceMs != null && opts.exitCloseGraceMs > 0) {
        child.stdout?.destroy();
        child.stderr?.destroy();
      }
      resolve({
        exitCode: code,
        stdout: Buffer.concat(stdoutChunks).toString('utf-8'),
        stderr: errorMessage !== undefined ? errorMessage : Buffer.concat(stderrChunks).toString('utf-8'),
        signal,
        timedOut,
        ...(cancelled ? { cancelled: true } : {}),
        duration: Date.now() - startTime,
        ...(stdoutTruncated ? { stdoutTruncated: true } : {}),
        ...(stderrTruncated ? { stderrTruncated: true } : {}),
      });
    };

    if (opts.timeout && opts.timeout > 0) {
      timer = setTimeout(() => {
        timedOut = true;
        terminateProcessTree(opts.killGraceMs ?? 5_000);
      }, opts.timeout);
    }

    child.stdout?.on('data', (chunk: Buffer) => {
      if (maxBuffer === undefined || stdoutBytes < maxBuffer) {
        if (maxBuffer !== undefined && stdoutBytes + chunk.length > maxBuffer) {
          stdoutChunks.push(chunk.subarray(0, maxBuffer - stdoutBytes));
          stdoutBytes = maxBuffer;
          stdoutTruncated = true;
        } else {
          stdoutChunks.push(chunk);
          stdoutBytes += chunk.length;
        }
      } else {
        stdoutTruncated = true;
      }
      opts.onData?.(chunk.toString('utf-8'), 'stdout');
    });

    child.stderr?.on('data', (chunk: Buffer) => {
      if (maxBuffer === undefined || stderrBytes < maxBuffer) {
        if (maxBuffer !== undefined && stderrBytes + chunk.length > maxBuffer) {
          stderrChunks.push(chunk.subarray(0, maxBuffer - stderrBytes));
          stderrBytes = maxBuffer;
          stderrTruncated = true;
        } else {
          stderrChunks.push(chunk);
          stderrBytes += chunk.length;
        }
      } else {
        stderrTruncated = true;
      }
      opts.onData?.(chunk.toString('utf-8'), 'stderr');
    });

    child.on('exit', (code, signal) => {
      exited = true;
      exitCode = code;
      exitSignal = signal;
      // Only clear killTimer if no descendants remain alive in the process group
      if (killTimer && !(terminationRequested && childPid != null && isProcessGroupAlive(childPid))) {
        clearTimeout(killTimer);
        killTimer = undefined;
      }
      if (opts.exitCloseGraceMs != null && opts.exitCloseGraceMs > 0 && !closeFallbackTimer) {
        closeFallbackTimer = setTimeout(() => {
          finalize(exitCode, exitSignal);
        }, opts.exitCloseGraceMs);
      }
    });

    child.on('close', (code, signal) => {
      finalize(code ?? exitCode, signal ?? exitSignal);
    });

    child.on('error', (err) => {
      finalize(1, null, err.message);
    });
  });

  return { promise, process: child };
}

/**
 * Run a command and wait for the result. Convenience wrapper around spawnProcess.
 */
export async function exec(
  command: string,
  args: string[],
  opts: SpawnOpts = {},
): Promise<ProcessResult> {
  const { promise } = spawnProcess(command, args, opts);
  return promise;
}

/**
 * Run a command and throw a {@link ProcessExecutionError} (preserving stdout,
 * stderr, exit status, timeout, and cancellation details) if it fails.
 */
export async function execOrThrow(
  command: string,
  args: string[],
  opts: SpawnOpts = {},
): Promise<ProcessResult> {
  const result = await exec(command, args, opts);
  return assertProcessSuccess(command, args, result);
}

/**
 * Run a shell command string (through the shell).
 */
export async function execShell(
  command: string,
  opts: Omit<SpawnOpts, 'shell'> = {},
): Promise<ProcessResult> {
  return exec(command, [], { ...opts, shell: true });
}

/**
 * Scoped process tracker that tracks child processes and their POSIX process
 * groups so a run or component can cleanly terminate only its own subprocesses.
 */
export class ProcessTracker {
  private readonly children = new Set<ChildProcess>();
  private readonly processGroups = new Set<number>();

  track(child: ChildProcess): void {
    this.pruneProcessGroups();
    this.children.add(child);
    if (child.pid !== undefined && platform() !== 'win32') {
      this.processGroups.add(child.pid);
    }
    const remove = (): void => {
      this.children.delete(child);
    };
    if (typeof child.once === 'function') {
      child.once('close', remove);
      child.once('error', remove);
    } else if (typeof child.on === 'function') {
      child.on('close', remove);
      child.on('error', remove);
    }
  }

  getCount(): number {
    return this.children.size;
  }

  /** Synchronously send SIGTERM to all tracked child processes/groups and clear the set. */
  killAllSync(): void {
    for (const child of this.children) {
      if (child.pid != null && platform() !== 'win32') {
        try {
          process.kill(-child.pid, 'SIGTERM');
          continue;
        } catch {
          // Fall back to direct child.kill
        }
      }
      try {
        child.kill('SIGTERM');
      } catch {
        // Process may already be dead
      }
    }
    this.children.clear();
  }

  /**
   * Terminate all tracked child processes and process groups with SIGTERM,
   * escalating to SIGKILL after half of `timeoutMs`, and await full exit.
   */
  async killAll(timeoutMs = 5_000): Promise<void> {
    const snapshotChildren = [...this.children];
    const snapshotGroups = [...this.processGroups];

    const waits = snapshotChildren.map((child) => waitForChildExit(child, timeoutMs));
    this.killAllSync();

    const escalation = setTimeout(() => {
      for (const child of snapshotChildren) {
        if (child.pid != null && child.exitCode === null && child.signalCode === null) {
          signalProcessGroup(child.pid, 'SIGKILL');
        }
      }
      for (const pgid of snapshotGroups) {
        if (isProcessGroupAlive(pgid)) {
          signalProcessGroup(pgid, 'SIGKILL');
        }
      }
    }, Math.min(1_000, Math.max(1, Math.floor(timeoutMs / 2))));
    escalation.unref?.();

    const results = await Promise.allSettled(waits);
    clearTimeout(escalation);

    if (platform() !== 'win32') {
      for (const pgid of snapshotGroups) {
        if (isProcessGroupAlive(pgid)) {
          signalProcessGroup(pgid, 'SIGKILL');
        }
      }
      const groupDeadline = Date.now() + timeoutMs;
      while (snapshotGroups.some(isProcessGroupAlive) && Date.now() < groupDeadline) {
        await new Promise<void>((r) => setTimeout(r, 25));
      }
    }

    const timedOut = results.filter((r) => r.status === 'rejected').length;
    const survivingGroups = platform() === 'win32'
      ? 0
      : snapshotGroups.filter(isProcessGroupAlive).length;
    for (const pgid of snapshotGroups) {
      if (!isProcessGroupAlive(pgid)) this.processGroups.delete(pgid);
    }

    if (timedOut > 0 || survivingGroups > 0) {
      throw new Error(
        `Timed out waiting for ${timedOut} child process(es) and ${survivingGroups} process group(s) to exit`,
      );
    }
  }

  private pruneProcessGroups(): void {
    if (platform() === 'win32') return;
    for (const pgid of this.processGroups) {
      if (!isProcessGroupAlive(pgid)) {
        this.processGroups.delete(pgid);
      }
    }
  }
}

function waitForChildExit(child: ChildProcess, timeoutMs: number): Promise<void> {
  if (child.exitCode !== null || child.signalCode !== null) return Promise.resolve();
  return new Promise<void>((resolveExit, rejectExit) => {
    const timer = setTimeout(() => {
      child.removeListener('exit', onExit);
      rejectExit(new Error('Child process exit timeout'));
    }, timeoutMs);
    timer.unref?.();
    const onExit = (): void => {
      clearTimeout(timer);
      resolveExit();
    };
    child.once('exit', onExit);
  });
}

/**
 * Default process-wide tracker for backward compatibility.
 */
const defaultProcessTracker = new ProcessTracker();

export function trackProcess(child: ChildProcess): void {
  defaultProcessTracker.track(child);
}

export function killAllTrackedProcesses(): void {
  defaultProcessTracker.killAllSync();
}

export function killAllTrackedProcessesAsync(timeoutMs = 5_000): Promise<void> {
  return defaultProcessTracker.killAll(timeoutMs);
}

export function getTrackedProcessCount(): number {
  return defaultProcessTracker.getCount();
}

/**
 * Resolve the login-shell environment by spawning `bash -lc 'env'`
 * (or `zsh -lc` on macOS). The result is cached after the first call.
 *
 * Useful alongside `stripVSCodeEnv` for normalizing the execution
 * environment when running from VS Code, containers, or CI.
 */
let _loginShellEnvCache: Record<string, string> | null = null;

export async function resolveLoginShellEnv(): Promise<Record<string, string>> {
  if (_loginShellEnvCache) return _loginShellEnvCache;

  const shell = platform() === 'darwin' ? 'zsh' : 'bash';
  const result = await exec(shell, ['-lc', 'env'], { timeout: 10_000 });

  const env: Record<string, string> = {};
  for (const line of result.stdout.split('\n')) {
    const idx = line.indexOf('=');
    if (idx > 0) {
      env[line.slice(0, idx)] = line.slice(idx + 1);
    }
  }

  if (result.exitCode === 0 && !result.timedOut) {
    _loginShellEnvCache = env;
  }
  return env;
}

/** Reset the cached login shell env (for testing). */
export function _resetLoginShellEnvCache(): void {
  _loginShellEnvCache = null;
}
