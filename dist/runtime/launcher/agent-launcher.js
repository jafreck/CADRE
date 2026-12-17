import { resolve, join } from 'node:path';
import { stat } from 'node:fs/promises';
import { randomUUID } from 'node:crypto';
import { createAgentBackend } from '../backend/factory.js';
import { AgentLogStreamWriter } from '../logs/agent-log-stream.js';
function defaultPacingSleep(ms, signal) {
    if (ms <= 0)
        return Promise.resolve();
    if (signal?.aborted) {
        return Promise.reject(signal.reason ?? new Error('AgentLauncher pacing aborted'));
    }
    return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
            signal?.removeEventListener('abort', onAbort);
            resolve();
        }, ms);
        const onAbort = () => {
            clearTimeout(timer);
            reject(signal?.reason ?? new Error('AgentLauncher pacing aborted'));
        };
        signal?.addEventListener('abort', onAbort, { once: true });
    });
}
async function statOrNull(filePath) {
    try {
        return await stat(filePath);
    }
    catch {
        return null;
    }
}
/**
 * Spawns agent invocations as headless child processes via the configured backend.
 */
export class AgentLauncher {
    config;
    logger;
    backend;
    rateLimitGate;
    invocationDelayMs;
    now;
    sleep;
    onLog;
    sandbox;
    agentLogDir;
    nextLaunchAllowedAt = 0;
    pacingQueue = Promise.resolve();
    constructor(config, logger, options) {
        this.config = config;
        this.logger = logger;
        if (options?.backend) {
            this.backend = options.backend;
        }
        else if (options?.backendFactory) {
            this.backend = options.backendFactory(config, logger);
        }
        else {
            this.backend = createAgentBackend(config, logger);
        }
        this.rateLimitGate = options?.rateLimitGate;
        this.invocationDelayMs = options?.invocationDelayMs ?? 0;
        this.now = options?.now ?? (() => Date.now());
        this.sleep = options?.sleep ?? defaultPacingSleep;
        this.onLog = options?.onLog;
        this.sandbox = options?.sandbox;
        this.agentLogDir = options?.agentLogDir;
    }
    /** Return the shared RateLimitGate bound to this launcher, if configured. */
    getRateLimitGate() {
        return this.rateLimitGate;
    }
    async awaitLaunchGate(signal) {
        let waitedMs = 0;
        if (this.rateLimitGate) {
            waitedMs += await this.rateLimitGate.waitIfPaused(signal);
        }
        if (this.invocationDelayMs > 0) {
            const waitForSlot = async () => {
                if (signal?.aborted) {
                    throw signal.reason ?? new Error('AgentLauncher pacing aborted');
                }
                const now = this.now();
                const waitMs = Math.max(0, this.nextLaunchAllowedAt - now);
                if (waitMs > 0) {
                    await this.sleep(waitMs, signal);
                }
                this.nextLaunchAllowedAt = this.now() + this.invocationDelayMs;
                return waitMs;
            };
            const slotPromise = this.pacingQueue.then(waitForSlot, waitForSlot);
            this.pacingQueue = slotPromise.then(() => undefined, () => undefined);
            waitedMs += await slotPromise;
            // Re-check shared pause gate in case another worker tripped it while we waited for pacing
            if (this.rateLimitGate) {
                waitedMs += await this.rateLimitGate.waitIfPaused(signal);
            }
        }
        return waitedMs;
    }
    /**
     * Validate that all agent instruction files exist and are non-empty.
     * Returns an array of error strings for any missing or empty files.
     * Copilot backend expects `{name}.agent.md`; Claude expects `{name}.md`.
     */
    static async validateAgentFiles(agentDir, agentDefinitions) {
        const resolvedDir = resolve(agentDir);
        const issues = [];
        for (const agent of agentDefinitions) {
            // agentDir always stores plain {name}.md source files.
            const filePath = join(resolvedDir, `${agent.name}.md`);
            const fileStat = await statOrNull(filePath);
            if (fileStat === null) {
                issues.push(`  ❌ Missing: ${filePath}`);
            }
            else if (fileStat.size === 0) {
                issues.push(`  ❌ Empty:   ${filePath}`);
            }
        }
        return issues;
    }
    /**
     * Validate that the backend is ready (e.g., CLI available).
     */
    async init() {
        await this.backend.init();
    }
    /**
     * Launch an agent in the context of a specific worktree.
     */
    async launchAgent(invocation, worktreePath, options) {
        const queueDelayMs = await this.awaitLaunchGate(options?.signal);
        const invokeStartMs = this.now();
        let logWriter;
        if (this.agentLogDir) {
            const invocationId = options?.logInvocationId ??
                `${invocation.agent}-${invocation.workItemId}${invocation.sessionId ? `-${invocation.sessionId}` : ''}-${randomUUID().slice(0, 8)}`;
            const metaOverrides = options?.logMeta;
            const effectiveModel = invocation.modelOverride ?? this.config.agent.model ?? 'unknown';
            logWriter = new AgentLogStreamWriter({
                logDir: this.agentLogDir,
                invocationId,
                meta: {
                    stage: metaOverrides?.stage ?? `phase-${invocation.phase}`,
                    role: metaOverrides?.role ?? invocation.agent,
                    model: metaOverrides?.model ?? effectiveModel,
                    attempt: metaOverrides?.attempt ?? 1,
                    startedAt: metaOverrides?.startedAt ?? new Date(invokeStartMs).toISOString(),
                    ...(metaOverrides?.generation !== undefined ? { generation: metaOverrides.generation } : {}),
                    ...(metaOverrides?.taskId !== undefined
                        ? { taskId: metaOverrides.taskId }
                        : invocation.workItemId
                            ? { taskId: invocation.workItemId }
                            : {}),
                    ...(metaOverrides?.unitId !== undefined ? { unitId: metaOverrides.unitId } : {}),
                },
            });
            await logWriter.start();
        }
        const effectiveSandbox = options?.sandbox ?? this.sandbox;
        const callerOnData = options?.onData;
        const wrappedOnData = logWriter
            ? (chunk, stream) => {
                logWriter.append(chunk, stream);
                callerOnData?.(chunk, stream);
            }
            : callerOnData;
        const effectiveOptions = options !== undefined || effectiveSandbox !== undefined || wrappedOnData !== undefined
            ? {
                ...options,
                ...(effectiveSandbox !== undefined ? { sandbox: effectiveSandbox } : {}),
                ...(wrappedOnData !== undefined ? { onData: wrappedOnData } : {}),
            }
            : undefined;
        let rawResult;
        try {
            rawResult = effectiveOptions !== undefined
                ? await this.backend.invoke(invocation, worktreePath, effectiveOptions)
                : await this.backend.invoke(invocation, worktreePath);
        }
        catch (err) {
            if (logWriter) {
                const aborted = options?.signal?.aborted === true;
                await logWriter.complete({
                    status: aborted ? 'cancelled' : 'failed',
                    completedAt: new Date(this.now()).toISOString(),
                    durationMs: Math.max(0, this.now() - invokeStartMs),
                    error: err instanceof Error ? err.message : String(err),
                });
            }
            throw err;
        }
        if (logWriter) {
            const status = rawResult.success
                ? 'ok'
                : rawResult.cancelled
                    ? 'cancelled'
                    : 'failed';
            const usageDetail = rawResult.tokenUsage !== null && typeof rawResult.tokenUsage === 'object'
                ? rawResult.tokenUsage
                : undefined;
            await logWriter.complete({
                status,
                completedAt: new Date(this.now()).toISOString(),
                durationMs: rawResult.duration,
                ...(usageDetail
                    ? {
                        inputTokens: usageDetail.input,
                        outputTokens: usageDetail.output,
                        ...(usageDetail.cachedInput !== undefined ? { cachedTokens: usageDetail.cachedInput } : {}),
                    }
                    : {}),
                ...(rawResult.error !== undefined ? { error: rawResult.error } : {}),
                fallbackStdout: rawResult.rawStdout ?? rawResult.stdout,
                fallbackStderr: rawResult.stderr,
            });
        }
        const result = queueDelayMs > 0
            ? { ...rawResult, queueDelayMs }
            : rawResult;
        if (this.rateLimitGate) {
            if (result.success) {
                this.rateLimitGate.recordSuccess();
            }
            else if (result.failureKind === 'rate-limit') {
                this.rateLimitGate.recordRateLimit(result.retryAfterMs);
            }
            else if (result.failureKind === 'transport') {
                this.rateLimitGate.recordTransportFailure(result.retryAfterMs);
            }
        }
        if (this.onLog) {
            await this.onLog(invocation, result);
        }
        return result;
    }
}
//# sourceMappingURL=agent-launcher.js.map