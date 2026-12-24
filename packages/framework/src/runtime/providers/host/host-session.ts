import { spawnProcess, trackProcess } from '../../commands/exec.js';
import {
  ThreeAxisTimeoutController,
  type MonotonicTimeoutAxis,
} from '../../process/three-axis-timeout.js';
import type {
  CommandExecRequest,
  CommandExecResult,
  CommandExecutor,
  ExecOptions,
  ExecResult,
  IsolationSession,
} from '../../types.js';

function mergeHostEnv(
  overrides?: Readonly<Record<string, string | undefined>>,
): Record<string, string | undefined> | undefined {
  if (!overrides) return undefined;
  const merged: Record<string, string | undefined> = { ...process.env };
  for (const [key, value] of Object.entries(overrides)) {
    if (value === undefined) {
      delete merged[key];
    } else {
      merged[key] = value;
    }
  }
  return merged;
}

export class HostSession implements IsolationSession, CommandExecutor, AsyncDisposable {
  readonly sessionId: string;
  readonly confined = false;
  readonly supportsWritableRoots = false;
  private destroyed = false;
  private readonly sessionAbort = new AbortController();

  constructor(sessionId: string) {
    this.sessionId = sessionId;
  }

  async exec(command: string, args: string[], options?: ExecOptions): Promise<ExecResult> {
    const result = await this.run({
      command,
      args,
      cwd: options?.cwd,
      env: options?.env,
      shell: options?.shell,
      stdin: options?.stdin,
      timeoutMs: options?.timeoutMs,
      inactivityTimeoutMs: options?.inactivityTimeoutMs,
      progressTimeoutMs: options?.progressTimeoutMs,
      isProgressChunk: options?.isProgressChunk,
      onData: options?.onData,
      signal: options?.signal,
    });
    return {
      exitCode: result.exitCode ?? 1,
      stdout: result.stdout,
      stderr: result.stderr,
      timedOut: result.timedOut,
      ...(result.timeoutAxis !== undefined ? { timeoutAxis: result.timeoutAxis } : {}),
      ...(result.cancelled !== undefined ? { cancelled: result.cancelled } : {}),
      durationMs: result.durationMs,
      ...(result.signal !== undefined ? { signal: result.signal } : {}),
    };
  }

  async run(request: CommandExecRequest): Promise<CommandExecResult> {
    if (this.destroyed) {
      throw new Error(`HostSession ${this.sessionId} has been destroyed`);
    }
    if (request.signal?.aborted) {
      return {
        exitCode: null,
        stdout: '',
        stderr: 'Aborted before start',
        durationMs: 0,
        timedOut: false,
        cancelled: true,
      };
    }

    const useThreeAxis =
      request.inactivityTimeoutMs !== undefined || request.progressTimeoutMs !== undefined;
    const controller = new AbortController();
    let timeoutAxis: MonotonicTimeoutAxis | undefined;
    let timedOut = false;
    let timeoutController: ThreeAxisTimeoutController | undefined;

    const onExternalAbort = (): void => {
      timeoutController?.dispose();
      if (!controller.signal.aborted) {
        controller.abort(request.signal?.aborted ? request.signal.reason : this.sessionAbort.signal.reason);
      }
    };

    request.signal?.addEventListener('abort', onExternalAbort, { once: true });
    this.sessionAbort.signal.addEventListener('abort', onExternalAbort, { once: true });

    if (useThreeAxis) {
      timeoutController = new ThreeAxisTimeoutController({
        inactivityTimeoutMs: request.inactivityTimeoutMs,
        progressTimeoutMs: request.progressTimeoutMs,
        totalTimeoutMs: request.timeoutMs,
        onTimeout: (axis) => {
          if (controller.signal.aborted) return;
          timedOut = true;
          timeoutAxis = axis;
          controller.abort(new Error(`Command timed out on ${axis} axis`));
        },
      });
    }

    try {
      const { promise, process: child } = spawnProcess(
        request.command,
        [...(request.args ?? [])],
        {
          env: mergeHostEnv(request.env),
          cwd: request.cwd,
          shell: request.shell,
          timeout: useThreeAxis ? undefined : request.timeoutMs,
          onData: timeoutController
            ? (chunk, stream) => {
                timeoutController!.noteActivity();
                if (request.isProgressChunk?.(chunk, stream)) {
                  timeoutController!.noteProgress();
                }
                request.onData?.(chunk, stream);
              }
            : request.onData,
          signal: controller.signal,
        },
      );
      trackProcess(child);
      child.stdin?.on('error', () => undefined);
      if (request.stdin !== undefined) {
        child.stdin?.end(request.stdin, 'utf8');
      } else {
        child.stdin?.end();
      }
      const result = await promise;
      const cancelled =
        !timedOut &&
        (result.cancelled === true || request.signal?.aborted === true || this.sessionAbort.signal.aborted);
      return {
        exitCode: result.exitCode,
        stdout: result.stdout,
        stderr: result.stderr,
        durationMs: result.duration,
        timedOut: timedOut || result.timedOut,
        ...(timeoutAxis !== undefined ? { timeoutAxis } : {}),
        ...(cancelled ? { cancelled: true } : {}),
        ...(result.signal ? { signal: result.signal } : {}),
      };
    } finally {
      timeoutController?.dispose();
      request.signal?.removeEventListener('abort', onExternalAbort);
      this.sessionAbort.signal.removeEventListener('abort', onExternalAbort);
    }
  }

  async destroy(): Promise<void> {
    if (this.destroyed) return;
    this.destroyed = true;
    this.sessionAbort.abort(new Error(`HostSession ${this.sessionId} destroyed`));
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.destroy();
  }
}
