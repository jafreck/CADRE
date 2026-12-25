import { spawn } from 'node:child_process';
import {
  ThreeAxisTimeoutController,
  type CommandExecRequest,
  type CommandExecResult,
  type CommandExecutor,
  type ExecOptions,
  type ExecResult,
  type IsolationSession,
  type MonotonicTimeoutAxis,
} from '@cadre-dev/framework/runtime';

export interface DockerRunnerOptions {
  readonly stdin?: string;
  readonly onData?: (chunk: string, stream: 'stdout' | 'stderr') => void;
  readonly signal?: AbortSignal;
}

export type DockerRunner = (args: string[], options?: DockerRunnerOptions) => Promise<ExecResult>;

export interface DockerSessionOptions {
  containerId: string;
  runner: DockerRunner;
}

/**
 * Default streaming `docker` runner supporting `stdin`, chunked `onData`,
 * and cooperative `AbortSignal` termination.
 */
export function createStreamingDockerRunner(): DockerRunner {
  return (args: string[], options?: DockerRunnerOptions): Promise<ExecResult> =>
    new Promise((resolve) => {
      if (options?.signal?.aborted) {
        resolve({ exitCode: 130, stdout: '', stderr: 'Aborted before start', timedOut: false, cancelled: true });
        return;
      }
      const child = spawn('docker', args, { stdio: ['pipe', 'pipe', 'pipe'] });
      const stdoutChunks: Buffer[] = [];
      const stderrChunks: Buffer[] = [];
      let cancelled = false;
      let settled = false;
      let killEscalationTimer: ReturnType<typeof setTimeout> | undefined;

      const onAbort = (): void => {
        cancelled = true;
        try {
          child.kill('SIGTERM');
        } catch {
          // Process already exited
        }
        killEscalationTimer = setTimeout(() => {
          try {
            child.kill('SIGKILL');
          } catch {
            // Process already exited
          }
        }, 500);
        killEscalationTimer.unref?.();
      };
      options?.signal?.addEventListener('abort', onAbort, { once: true });

      const cleanup = (): void => {
        if (killEscalationTimer !== undefined) {
          clearTimeout(killEscalationTimer);
          killEscalationTimer = undefined;
        }
        options?.signal?.removeEventListener('abort', onAbort);
      };

      child.stdout?.on('data', (chunk: Buffer) => {
        stdoutChunks.push(chunk);
        if (options?.onData) options.onData(chunk.toString('utf8'), 'stdout');
      });
      child.stderr?.on('data', (chunk: Buffer) => {
        stderrChunks.push(chunk);
        if (options?.onData) options.onData(chunk.toString('utf8'), 'stderr');
      });

      child.on('error', (err) => {
        if (settled) return;
        settled = true;
        cleanup();
        resolve({ exitCode: 1, stdout: '', stderr: err.message, cancelled });
      });

      child.on('close', (code, sig) => {
        if (settled) return;
        settled = true;
        cleanup();
        resolve({
          exitCode: code ?? (cancelled ? 130 : 1),
          stdout: Buffer.concat(stdoutChunks).toString('utf8'),
          stderr: Buffer.concat(stderrChunks).toString('utf8'),
          ...(cancelled ? { cancelled: true } : {}),
          ...(sig ? { signal: sig } : {}),
        });
      });

      child.stdin?.on('error', () => undefined);
      if (options?.stdin !== undefined) {
        child.stdin?.end(options.stdin, 'utf8');
      } else {
        child.stdin?.end();
      }
    });
}

export class DockerSession implements IsolationSession, CommandExecutor, AsyncDisposable {
  readonly sessionId: string;
  readonly confined = true;
  readonly supportsWritableRoots = false;
  private destroyed = false;

  constructor(private readonly opts: DockerSessionOptions) {
    this.sessionId = opts.containerId;
  }

  async exec(command: string, args: string[], options?: ExecOptions): Promise<ExecResult> {
    if (this.destroyed) {
      throw new Error(`DockerSession ${this.sessionId} has been destroyed`);
    }
    if (options?.signal?.aborted) {
      return { exitCode: 130, stdout: '', stderr: 'Aborted before start', timedOut: false, cancelled: true };
    }
    const execArgs = ['exec'];
    if (options?.stdin !== undefined) execArgs.push('-i');
    if (options?.cwd) execArgs.push('-w', options.cwd);
    if (options?.env) {
      for (const [key, val] of Object.entries(options.env)) {
        if (val !== undefined) {
          execArgs.push('-e', `${key}=${val}`);
        }
      }
    }
    if (options?.shell) {
      const shellCommand = args.length > 0 ? [command, ...args].join(' ') : command;
      execArgs.push(this.opts.containerId, '/bin/sh', '-c', shellCommand);
    } else {
      execArgs.push(this.opts.containerId, command, ...args);
    }

    const useThreeAxis =
      options?.inactivityTimeoutMs !== undefined || options?.progressTimeoutMs !== undefined;
    const hasTimeoutOrAbort =
      useThreeAxis || options?.timeoutMs != null || options?.signal !== undefined;

    const controller = new AbortController();
    let timedOut = false;
    let timeoutAxis: MonotonicTimeoutAxis | undefined;
    let timeoutController: ThreeAxisTimeoutController | undefined;
    let onParentAbort: (() => void) | undefined;

    if (options?.signal) {
      onParentAbort = () => {
        timeoutController?.dispose();
        if (!controller.signal.aborted) {
          controller.abort(options.signal!.reason);
        }
      };
      options.signal.addEventListener('abort', onParentAbort, { once: true });
    }

    if (useThreeAxis) {
      timeoutController = new ThreeAxisTimeoutController({
        inactivityTimeoutMs: options?.inactivityTimeoutMs,
        progressTimeoutMs: options?.progressTimeoutMs,
        totalTimeoutMs: options?.timeoutMs,
        onTimeout: (axis) => {
          if (controller.signal.aborted) return;
          timedOut = true;
          timeoutAxis = axis;
          controller.abort(new Error(`Docker command timed out on ${axis} axis`));
        },
      });
    }

    const runnerOpts: DockerRunnerOptions | undefined =
      options?.stdin !== undefined || options?.onData !== undefined || hasTimeoutOrAbort
        ? {
            ...(options?.stdin !== undefined ? { stdin: options.stdin } : {}),
            ...(options?.onData !== undefined || timeoutController !== undefined
              ? {
                  onData: (chunk: string, stream: 'stdout' | 'stderr') => {
                    timeoutController?.noteActivity();
                    if (options?.isProgressChunk?.(chunk, stream)) {
                      timeoutController?.noteProgress();
                    }
                    options?.onData?.(chunk, stream);
                  },
                }
              : {}),
            ...(hasTimeoutOrAbort ? { signal: controller.signal } : {}),
          }
        : undefined;

    const runnerPromise = runnerOpts
      ? this.opts.runner(execArgs, runnerOpts)
      : this.opts.runner(execArgs);

    const racers: Array<Promise<ExecResult>> = [runnerPromise];
    let timer: ReturnType<typeof setTimeout> | undefined;
    let onAbortRace: (() => void) | undefined;

    if (!useThreeAxis && options?.timeoutMs != null) {
      racers.push(
        new Promise<ExecResult>((resolve) => {
          timer = setTimeout(() => {
            timedOut = true;
            controller.abort(new Error('Command timed out'));
            resolve({ exitCode: 124, stdout: '', stderr: 'Command timed out', timedOut: true });
          }, options.timeoutMs!);
        }),
      );
    }

    if (useThreeAxis || options?.signal) {
      racers.push(
        new Promise<ExecResult>((resolve) => {
          onAbortRace = () => {
            if (timedOut) {
              resolve({
                exitCode: 124,
                stdout: '',
                stderr: `Command timed out${timeoutAxis ? ` (${timeoutAxis})` : ''}`,
                timedOut: true,
                ...(timeoutAxis !== undefined ? { timeoutAxis } : {}),
              });
            } else {
              resolve({ exitCode: 130, stdout: '', stderr: 'Command cancelled', timedOut: false, cancelled: true });
            }
          };
          controller.signal.addEventListener('abort', onAbortRace, { once: true });
        }),
      );
    }

    try {
      let res: ExecResult;
      if (racers.length > 1) {
        runnerPromise.catch(() => {});
        res = await Promise.race(racers);
      } else {
        res = await runnerPromise;
      }
      if (timedOut) {
        return {
          ...res,
          exitCode: res.exitCode === 0 ? 124 : res.exitCode,
          timedOut: true,
          ...(timeoutAxis !== undefined ? { timeoutAxis } : {}),
        };
      }
      return res;
    } finally {
      timeoutController?.dispose();
      if (timer !== undefined) clearTimeout(timer);
      if (onAbortRace) controller.signal.removeEventListener('abort', onAbortRace);
      if (onParentAbort && options?.signal) {
        options.signal.removeEventListener('abort', onParentAbort);
      }
    }
  }

  async run(request: CommandExecRequest): Promise<CommandExecResult> {
    const startedAt = Date.now();
    const res = await this.exec(request.command, [...(request.args ?? [])], {
      cwd: request.cwd,
      env: request.env,
      shell: request.shell,
      stdin: request.stdin,
      timeoutMs: request.timeoutMs,
      inactivityTimeoutMs: request.inactivityTimeoutMs,
      progressTimeoutMs: request.progressTimeoutMs,
      isProgressChunk: request.isProgressChunk,
      onData: request.onData,
      signal: request.signal,
    });
    return {
      exitCode: res.exitCode,
      stdout: res.stdout,
      stderr: res.stderr,
      durationMs: res.durationMs ?? Math.max(0, Date.now() - startedAt),
      timedOut: res.timedOut ?? false,
      ...(res.timeoutAxis !== undefined ? { timeoutAxis: res.timeoutAxis } : {}),
      ...(res.cancelled !== undefined ? { cancelled: res.cancelled } : {}),
      ...(res.signal !== undefined ? { signal: res.signal } : {}),
    };
  }

  async destroy(): Promise<void> {
    if (this.destroyed) return;
    this.destroyed = true;
    try {
      await this.opts.runner(['stop', this.opts.containerId]);
    } catch {
      // Ignore stop errors; container may already be stopped
    }
    try {
      await this.opts.runner(['rm', '--force', this.opts.containerId]);
    } catch {
      // Ignore rm errors; container may already be removed
    }
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.destroy();
  }
}
