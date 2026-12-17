import type { AgentInvocation, AgentResult } from '../context/types.js';
import type { BackendRuntimeConfig, LoggerLike, AgentBackend, AgentInvocationOptions, BackendFactory } from '../backend/contract.js';
import type { RateLimitGate } from './rate-limit-gate.js';
import type { SandboxExecutor } from '../sandbox/types.js';
/** Metadata describing a single agent (for validateAgentFiles). */
export interface AgentDefinitionLike {
    name: string;
}
/** Optional dependency-injection and runtime controls for AgentLauncher. */
export interface AgentLauncherOptions {
    /** Pre-constructed AgentBackend instance to use for this launcher. */
    backend?: AgentBackend;
    /** Scoped BackendFactory invoked for this launcher without touching global factories. */
    backendFactory?: BackendFactory;
    /** Optional shared rate-limit / transport-storm backoff gate across concurrent launches. */
    rateLimitGate?: RateLimitGate;
    /** Minimum delay in ms enforced between consecutive agent launches (serialized across concurrent callers). */
    invocationDelayMs?: number;
    /** Clock function for invocation pacing (injectable for deterministic testing). */
    now?: () => number;
    /** Sleep function for invocation pacing (injectable for deterministic testing). */
    sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
    /** Optional hook invoked after every launch completes (e.g. to persist agent logs). */
    onLog?: (invocation: AgentInvocation, result: AgentResult) => Promise<void> | void;
    /** Optional default OS-confinement executor forwarded to backend invocations when not overridden per-call. */
    sandbox?: SandboxExecutor;
    /** Optional directory for automatic live agent log streaming (`<id>.log` + `<id>.meta.json`). */
    agentLogDir?: string;
}
/**
 * Spawns agent invocations as headless child processes via the configured backend.
 */
export declare class AgentLauncher {
    private readonly config;
    private readonly logger;
    private readonly backend;
    private readonly rateLimitGate?;
    private readonly invocationDelayMs;
    private readonly now;
    private readonly sleep;
    private readonly onLog?;
    private readonly sandbox?;
    private readonly agentLogDir?;
    private nextLaunchAllowedAt;
    private pacingQueue;
    constructor(config: BackendRuntimeConfig, logger: LoggerLike, options?: AgentLauncherOptions);
    /** Return the shared RateLimitGate bound to this launcher, if configured. */
    getRateLimitGate(): RateLimitGate | undefined;
    private awaitLaunchGate;
    /**
     * Validate that all agent instruction files exist and are non-empty.
     * Returns an array of error strings for any missing or empty files.
     * Copilot backend expects `{name}.agent.md`; Claude expects `{name}.md`.
     */
    static validateAgentFiles(agentDir: string, agentDefinitions: readonly AgentDefinitionLike[]): Promise<string[]>;
    /**
     * Validate that the backend is ready (e.g., CLI available).
     */
    init(): Promise<void>;
    /**
     * Launch an agent in the context of a specific worktree.
     */
    launchAgent(invocation: AgentInvocation, worktreePath: string, options?: AgentInvocationOptions): Promise<AgentResult>;
}
//# sourceMappingURL=agent-launcher.d.ts.map