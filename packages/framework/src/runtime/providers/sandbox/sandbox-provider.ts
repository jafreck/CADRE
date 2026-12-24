import { randomUUID } from 'node:crypto';
import type {
  CommandExecRequest,
  CommandExecResult,
  CommandExecutor,
  ExecOptions,
  ExecResult,
  IsolationCapabilities,
  IsolationPolicy,
  IsolationProvider,
  IsolationProviderHealthCheckResult,
  IsolationSession,
} from '../../types.js';
import { SandboxService } from '../../sandbox/sandbox-service.js';
import type { SandboxProfile, SandboxServiceOptions } from '../../sandbox/types.js';

export interface SandboxSessionDefaults {
  readonly profile: SandboxProfile;
  readonly cwd?: string;
  readonly writableRoots?: readonly string[];
  readonly readableRoots?: readonly string[];
  readonly envAllowlist?: readonly string[];
}

/**
 * {@link IsolationSession} and {@link CommandExecutor} backed by OS-level
 * confinement ({@link SandboxService}: Seatbelt, bubblewrap, or AppContainer).
 */
export class SandboxSession implements IsolationSession, CommandExecutor, AsyncDisposable {
  readonly sessionId: string;
  readonly confined: boolean;
  readonly supportsWritableRoots = true;
  private destroyed = false;

  constructor(
    private readonly service: SandboxService,
    private readonly defaults: SandboxSessionDefaults,
    sessionId = randomUUID(),
  ) {
    this.sessionId = sessionId;
    this.confined = service.confined;
  }

  private filterEnv(
    requestEnv?: Readonly<Record<string, string | undefined>>,
  ): Readonly<Record<string, string | undefined>> | undefined {
    const allowlist = this.defaults.envAllowlist;
    if (allowlist === undefined) return requestEnv;
    const allowed = new Set(allowlist);
    const filtered: Record<string, string | undefined> = {};
    for (const key of Object.keys(process.env)) {
      if (!allowed.has(key)) {
        filtered[key] = undefined;
      }
    }
    if (requestEnv) {
      for (const [key, value] of Object.entries(requestEnv)) {
        if (value === undefined || allowed.has(key)) {
          filtered[key] = value;
        }
      }
    }
    return filtered;
  }

  async run(request: CommandExecRequest): Promise<CommandExecResult> {
    if (this.destroyed) {
      throw new Error(`SandboxSession ${this.sessionId} has been destroyed`);
    }
    const cwd = request.cwd ?? this.defaults.cwd ?? process.cwd();
    const res = await this.service.exec({
      command: request.command,
      args: request.args,
      shell: request.shell,
      cwd,
      profile: this.defaults.profile,
      env: this.filterEnv(request.env),
      writableRoots: request.writableRoots ?? this.defaults.writableRoots,
      readableRoots: request.readableRoots ?? this.defaults.readableRoots,
      stdin: request.stdin,
      timeoutMs: request.timeoutMs,
      inactivityTimeoutMs: request.inactivityTimeoutMs,
      progressTimeoutMs: request.progressTimeoutMs,
      isProgressChunk: request.isProgressChunk,
      onOutputChunk: request.onData,
      signal: request.signal,
    });
    return {
      exitCode: res.exitCode,
      stdout: res.stdout,
      stderr: res.stderr,
      durationMs: res.durationMs,
      timedOut: res.timedOut,
      ...(res.timeoutAxis !== undefined ? { timeoutAxis: res.timeoutAxis } : {}),
      ...(res.cancelled !== undefined ? { cancelled: res.cancelled } : {}),
      ...(res.signal !== undefined ? { signal: res.signal } : {}),
    };
  }

  async exec(command: string, args: string[], options?: ExecOptions): Promise<ExecResult> {
    const res = await this.run({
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
      exitCode: res.exitCode ?? 1,
      stdout: res.stdout,
      stderr: res.stderr,
      timedOut: res.timedOut,
      ...(res.timeoutAxis !== undefined ? { timeoutAxis: res.timeoutAxis } : {}),
      ...(res.cancelled !== undefined ? { cancelled: res.cancelled } : {}),
      durationMs: res.durationMs,
      ...(res.signal !== undefined ? { signal: res.signal } : {}),
    };
  }

  async destroy(): Promise<void> {
    this.destroyed = true;
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.destroy();
  }
}

/**
 * {@link IsolationProvider} exposing {@link SandboxService} (macOS Seatbelt,
 * Linux bubblewrap, Windows AppContainer) through {@link ProviderRegistry}.
 */
export class SandboxProvider implements IsolationProvider {
  readonly name = 'sandbox';
  private readonly service: SandboxService;

  constructor(serviceOrOptions: SandboxService | SandboxServiceOptions) {
    this.service =
      serviceOrOptions instanceof SandboxService
        ? serviceOrOptions
        : new SandboxService(serviceOrOptions);
  }

  capabilities(): IsolationCapabilities {
    return {
      mounts: true,
      networkModes: ['none', 'full'],
      envAllowlist: true,
      secrets: false,
      resources: false,
    };
  }

  async healthCheck(): Promise<IsolationProviderHealthCheckResult> {
    const check = await this.service.checkConfinementHealth();
    return {
      healthy: check.ok,
      message: check.ok
        ? `OS sandbox ready (${check.mechanism} on ${check.platform})`
        : check.reason,
      details: {
        confined: check.confined,
        platform: check.platform,
        mechanism: check.mechanism,
      },
    };
  }

  async createSession(policy: IsolationPolicy): Promise<SandboxSession> {
    if (policy.networkMode === 'allowlist') {
      throw new Error(
        'SandboxProvider does not enforce egress host allowlists; use networkMode "none" or "full".',
      );
    }
    const profile: SandboxProfile =
      policy.networkMode === 'none' ? 'offline-verify' : 'online-agent';
    const writableRoots = policy.mounts
      ?.filter((m) => !m.readOnly)
      .map((m) => m.path);
    const readableRoots = policy.mounts
      ?.filter((m) => m.readOnly)
      .map((m) => m.path);

    return new SandboxSession(this.service, {
      profile,
      ...(writableRoots !== undefined ? { writableRoots } : {}),
      ...(readableRoots !== undefined ? { readableRoots } : {}),
      ...(policy.envAllowlist !== undefined ? { envAllowlist: [...policy.envAllowlist] } : {}),
    });
  }
}
