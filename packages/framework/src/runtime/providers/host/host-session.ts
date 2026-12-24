import { spawnProcess } from '../../commands/exec.js';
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
      onData: options?.onData,
      signal: options?.signal,
    });
    return {
      exitCode: result.exitCode ?? 1,
      stdout: result.stdout,
      stderr: result.stderr,
      timedOut: result.timedOut,
      ...(result.cancelled !== undefined ? { cancelled: result.cancelled } : {}),
      durationMs: result.durationMs,
      ...(result.signal !== undefined ? { signal: result.signal } : {}),
    };
  }

  async run(request: CommandExecRequest): Promise<CommandExecResult> {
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

  async destroy(): Promise<void> {
    // No-op: no container or external resource to clean up for host sessions.
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.destroy();
  }
}
