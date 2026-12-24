import type {
  CommandExecRequest,
  CommandExecResult,
  CommandExecutor,
  ExecOptions,
  ExecResult,
  IsolationSession,
} from '@cadre-dev/framework/runtime';

export type DockerRunner = (args: string[]) => Promise<ExecResult>;

export interface DockerSessionOptions {
  containerId: string;
  runner: DockerRunner;
}

export class DockerSession implements IsolationSession, CommandExecutor, AsyncDisposable {
  readonly sessionId: string;
  readonly confined = true;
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
    if (options?.cwd) execArgs.push('-w', options.cwd);
    if (options?.env) {
      for (const [key, val] of Object.entries(options.env)) {
        if (val !== undefined) {
          execArgs.push('-e', `${key}=${val}`);
        }
      }
    }
    if (options?.shell) {
      execArgs.push(this.opts.containerId, '/bin/sh', '-c', command);
    } else {
      execArgs.push(this.opts.containerId, command, ...args);
    }

    const racers: Array<Promise<ExecResult>> = [this.opts.runner(execArgs)];
    let timer: ReturnType<typeof setTimeout> | undefined;
    let onAbort: (() => void) | undefined;

    if (options?.timeoutMs != null) {
      racers.push(
        new Promise<ExecResult>((resolve) => {
          timer = setTimeout(() => {
            resolve({ exitCode: 124, stdout: '', stderr: 'Command timed out', timedOut: true });
          }, options.timeoutMs!);
        }),
      );
    }

    if (options?.signal) {
      racers.push(
        new Promise<ExecResult>((resolve) => {
          onAbort = () => {
            resolve({ exitCode: 130, stdout: '', stderr: 'Command cancelled', timedOut: false, cancelled: true });
          };
          options.signal!.addEventListener('abort', onAbort, { once: true });
        }),
      );
    }

    if (racers.length > 1) {
      racers[0].catch(() => {});
      try {
        return await Promise.race(racers);
      } finally {
        if (timer !== undefined) clearTimeout(timer);
        if (onAbort && options?.signal) {
          options.signal.removeEventListener('abort', onAbort);
        }
      }
    }

    return racers[0];
  }

  async run(request: CommandExecRequest): Promise<CommandExecResult> {
    const startedAt = Date.now();
    const res = await this.exec(request.command, [...(request.args ?? [])], {
      cwd: request.cwd,
      env: request.env,
      shell: request.shell,
      stdin: request.stdin,
      timeoutMs: request.timeoutMs,
      signal: request.signal,
    });
    return {
      exitCode: res.exitCode,
      stdout: res.stdout,
      stderr: res.stderr,
      durationMs: res.durationMs ?? Math.max(0, Date.now() - startedAt),
      timedOut: res.timedOut ?? false,
      ...(res.cancelled !== undefined ? { cancelled: res.cancelled } : {}),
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
