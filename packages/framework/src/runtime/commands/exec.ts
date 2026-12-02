import { spawn, type ChildProcess, type SpawnOptions } from 'node:child_process';
import { platform } from 'node:os';

export interface ProcessResult {
  exitCode: number | null;
  stdout: string;
  stderr: string;
  signal: NodeJS.Signals | null;
  timedOut: boolean;
  /** Elapsed wall-clock time in milliseconds. */
  duration: number;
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
    let timedOut = false;
    let exited = false;
    let settled = false;
    let exitCode: number | null = null;
    let exitSignal: NodeJS.Signals | null = null;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let killTimer: ReturnType<typeof setTimeout> | undefined;
    let closeFallbackTimer: ReturnType<typeof setTimeout> | undefined;
    const startTime = Date.now();
    const maxBuffer = opts.maxBuffer;

    const terminateProcessTree = (): void => {
      if (exited) return;
      if (child.pid != null) {
        try {
          process.kill(-child.pid, 'SIGTERM');
        } catch {
          try {
            child.kill('SIGTERM');
          } catch {
            // Process may already be dead
          }
        }
      } else {
        try {
          child.kill('SIGTERM');
        } catch {
          // Process may already be dead
        }
      }
      // Force kill after 5 seconds if still alive
      if (!killTimer) {
        killTimer = setTimeout(() => {
          if (exited) return;
          if (child.pid != null) {
            try {
              process.kill(-child.pid, 'SIGKILL');
            } catch {
              try {
                child.kill('SIGKILL');
              } catch {
                // Process may already be dead
              }
            }
          } else {
            try {
              child.kill('SIGKILL');
            } catch {
              // Process may already be dead
            }
          }
        }, 5000);
      }
    };

    const onAbort = (): void => {
      terminateProcessTree();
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
        duration: Date.now() - startTime,
      });
    };

    if (opts.timeout && opts.timeout > 0) {
      timer = setTimeout(() => {
        timedOut = true;
        terminateProcessTree();
      }, opts.timeout);
    }

    child.stdout?.on('data', (chunk: Buffer) => {
      if (maxBuffer === undefined || stdoutBytes < maxBuffer) {
        if (maxBuffer !== undefined && stdoutBytes + chunk.length > maxBuffer) {
          stdoutChunks.push(chunk.subarray(0, maxBuffer - stdoutBytes));
          stdoutBytes = maxBuffer;
        } else {
          stdoutChunks.push(chunk);
          stdoutBytes += chunk.length;
        }
      }
      opts.onData?.(chunk.toString('utf-8'), 'stdout');
    });

    child.stderr?.on('data', (chunk: Buffer) => {
      if (maxBuffer === undefined || stderrBytes < maxBuffer) {
        if (maxBuffer !== undefined && stderrBytes + chunk.length > maxBuffer) {
          stderrChunks.push(chunk.subarray(0, maxBuffer - stderrBytes));
          stderrBytes = maxBuffer;
        } else {
          stderrChunks.push(chunk);
          stderrBytes += chunk.length;
        }
      }
      opts.onData?.(chunk.toString('utf-8'), 'stderr');
    });

    child.on('exit', (code, signal) => {
      exited = true;
      exitCode = code;
      exitSignal = signal;
      if (killTimer) {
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
 * Run a shell command string (through the shell).
 */
export async function execShell(
  command: string,
  opts: Omit<SpawnOpts, 'shell'> = {},
): Promise<ProcessResult> {
  return exec(command, [], { ...opts, shell: true });
}

/**
 * Active child processes that need cleanup on shutdown.
 */
const activeProcesses = new Set<ChildProcess>();

export function trackProcess(child: ChildProcess): void {
  activeProcesses.add(child);
  child.on('close', () => activeProcesses.delete(child));
}

export function killAllTrackedProcesses(): void {
  for (const child of activeProcesses) {
    if (child.pid != null) {
      try {
        process.kill(-child.pid, 'SIGTERM');
        continue;
      } catch {
        // Fall through to direct child.kill
      }
    }
    try {
      child.kill('SIGTERM');
    } catch {
      // Process may already be dead
    }
  }
  activeProcesses.clear();
}

export function getTrackedProcessCount(): number {
  return activeProcesses.size;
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
