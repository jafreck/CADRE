import { spawnProcess } from '../../commands/exec.js';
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

export class HostSession implements IsolationSession, CommandExecutor, AsyncDisposable {
  readonly sessionId: string;
  readonly confined = false;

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
    const useThreeAxis =
      request.inactivityTimeoutMs !== undefined || request.progressTimeoutMs !== undefined;

    if (!useThreeAxis) {
      const { promise, process: child } = spawnProcess(
        request.command,
        [...(request.args ?? [])],
        {
          env: request.env ? { ...request.env } : undefined,
          cwd: request.cwd,
          shell: request.shell,
          timeout: request.timeoutMs,
          onData: request.onData,
          signal: request.signal,
        },
      );
      if (request.stdin !== undefined) {
        child.stdin?.on('error', () => undefined);
        child.stdin?.end(request.stdin, 'utf8');
      }
      const result = await promise;
      return {
        exitCode: result.exitCode,
        stdout: result.stdout,
        stderr: result.stderr,
        durationMs: result.duration,
        timedOut: result.timedOut,
        ...(result.cancelled !== undefined ? { cancelled: result.cancelled } : {}),
        ...(result.signal ? { signal: result.signal } : {}),
      };
    }

    const controller = new AbortController();
    let timeoutAxis: MonotonicTimeoutAxis | undefined;
    let timedOut = false;

    const onParentAbort = (): void => controller.abort(request.signal?.reason);
    if (request.signal?.aborted) {
      controller.abort(request.signal.reason);
    } else {
      request.signal?.addEventListener('abort', onParentAbort, { once: true });
    }

    const timeoutController = new ThreeAxisTimeoutController({
      inactivityTimeoutMs: request.inactivityTimeoutMs,
      progressTimeoutMs: request.progressTimeoutMs,
      totalTimeoutMs: request.timeoutMs,
      onTimeout: (axis) => {
        timedOut = true;
        timeoutAxis = axis;
        controller.abort(new Error(`Command timed out on ${axis} axis`));
      },
    });

    try {
      const { promise, process: child } = spawnProcess(
        request.command,
        [...(request.args ?? [])],
        {
          env: request.env ? { ...request.env } : undefined,
          cwd: request.cwd,
          shell: request.shell,
          onData: (chunk, stream) => {
            timeoutController.noteActivity();
            if (request.isProgressChunk?.(chunk, stream)) {
              timeoutController.noteProgress();
            }
            request.onData?.(chunk, stream);
          },
          signal: controller.signal,
        },
      );
      if (request.stdin !== undefined) {
        child.stdin?.on('error', () => undefined);
        child.stdin?.end(request.stdin, 'utf8');
      }
      const result = await promise;
      const cancelled = !timedOut && (result.cancelled === true || request.signal?.aborted === true);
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
      timeoutController.dispose();
      request.signal?.removeEventListener('abort', onParentAbort);
    }
  }

  async destroy(): Promise<void> {
    // No-op: no container or external resource to clean up for host sessions.
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.destroy();
  }
}
