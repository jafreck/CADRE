import type { AgentInvocation, AgentResult, TokenUsageDetail } from '../context/types.js';
import { type ProcessResult } from '../commands/exec.js';
import { type AgentInvocationOptions, type BackendRuntimeConfig, type AgentBackend, type LoggerLike } from './contract.js';
import { type CopilotSessionError, type ParsedCopilotUsageFile } from './copilot-jsonl.js';
export type { AgentBackend, AgentInvocationOptions, BackendLoggerLike, BackendRuntimeConfig, CopilotBackendOptions, ClaudeBackendOptions, CopilotContextTier, CopilotEffortLevel, LoggerLike, } from './contract.js';
export { parseCopilotJsonl, parseCopilotUsageFile, type CopilotJsonlEvent, type CopilotToolCall, type CopilotSessionError, type CopilotCodeChanges, type CopilotResultSummary, type ParsedCopilotJsonl, type ParsedCopilotUsageFile, } from './copilot-jsonl.js';
/** Parsed result of a Claude CLI `--output-format json` envelope. */
export interface ParsedClaudeJsonEnvelope {
    /** Extracted assistant response text from `result`, when present. */
    result?: string;
    /** True when the envelope signals an error (`is_error === true` or `subtype === 'error'`). */
    isError: boolean;
    /** Error message extracted from the envelope when `isError` is true. */
    errorMessage?: string;
    /** Structured token usage parsed from `usage`, or null when absent. */
    tokenUsage: TokenUsageDetail | null;
    /** Resolved model identifier. */
    model?: string;
}
/** Parameters for the shared CLI invocation pipeline helper. */
export interface CliInvocationParams {
    cliCommand: string;
    args: string[];
    invocation: AgentInvocation;
    worktreePath: string;
    config: BackendRuntimeConfig;
    logger: LoggerLike;
    backendName: string;
    timeout: number;
    options?: AgentInvocationOptions;
    effectiveModel?: string;
    /** Existing direct CLI receipt path. Confined processes require a secured reader. */
    usageFilePath?: string;
    readUsageReceipt?: () => Promise<string | undefined>;
    /** Backend-specific parser/classifier turning raw process output into AgentResult fields. */
    parseResult?: (processResult: ProcessResult, usageFileResult: ParsedCopilotUsageFile | null) => {
        success: boolean;
        stdout?: string;
        rawStdout?: string;
        tokenUsage?: TokenUsageDetail | number | null;
        tokenUsageSource?: 'usage-file' | 'jsonl' | 'json-envelope' | 'text' | 'none';
        premiumRequests?: number;
        toolCalls?: Array<{
            name: string;
            status: string;
        }>;
        events?: readonly Record<string, unknown>[];
        error?: string;
        failureMessage?: string;
        failureKind?: 'rate-limit' | 'transport';
        retryAfterMs?: number;
    };
}
/**
 * Parse a Claude CLI `--output-format json` stdout envelope.
 *
 * Extracts `result` text, detects `is_error === true || subtype === 'error'`,
 * and converts `usage` into a structured `TokenUsageDetail` (with `input` equal
 * to fresh + cache-read + cache-write input tokens).
 */
export declare function parseClaudeJsonEnvelope(stdout: string, fallbackModel?: string): ParsedClaudeJsonEnvelope | null;
/**
 * Parse a retry-after delay in milliseconds from error text or HTTP headers.
 * Supports `retry-after-ms`, `retry-after: <num> [ms|s|m|h]`, HTTP-date values,
 * and natural-language hints like `"try again in 2 hours"`.
 */
export declare function parseRetryAfterMs(text: string, now?: () => number): number | undefined;
/**
 * Classify a failed agent invocation's stderr / session errors into a
 * normalized transient failure kind (`'rate-limit' | 'transport'`) and optional
 * server-hinted `retryAfterMs`.
 */
export declare function classifyTransientFailure(stderr: string, sessionErrors?: readonly CopilotSessionError[], extraText?: string): {
    failureKind?: 'rate-limit' | 'transport';
    retryAfterMs?: number;
};
/**
 * Write a structured log file for an agent invocation.
 *
 * Exported as a convenience utility — consumers can call this after `invoke()`
 * to persist raw agent output to disk. The framework invoke pipeline itself
 * does not write logs; this is opt-in.
 */
export declare function writeAgentLog(logDir: string, invocation: AgentInvocation, result: AgentResult): Promise<void>;
/**
 * Shared CLI invocation helper for agent backends.
 *
 * Handles environment sanitization (`stripVSCodeEnv`), subprocess spawning,
 * process tracking, timeout/abort forwarding, optional Copilot usage-file read
 * & cleanup, output existence check, and structured lifecycle logging.
 */
export declare function runCliInvocation(params: CliInvocationParams): Promise<AgentResult>;
export declare function isCopilotCliInvocationError(stderr: string): boolean;
/**
 * Backend that invokes agents via the GitHub Copilot CLI.
 */
export declare class CopilotBackend implements AgentBackend {
    private readonly config;
    private readonly logger;
    readonly name = "copilot";
    private readonly cliCommand;
    private readonly agentDir;
    private readonly defaultTimeout;
    private readonly defaultModel;
    private readonly effort;
    private readonly allowAllTools;
    private readonly allowAllPaths;
    private readonly noCustomInstructions;
    private readonly disableBuiltinMcps;
    private readonly contextTier;
    private readonly excludedToolsFormat;
    private readonly structuredUsageOnly;
    private supportsUsageOutputFile;
    constructor(config: BackendRuntimeConfig, logger: LoggerLike);
    init(): Promise<void>;
    private buildCopilotArgs;
    invoke(invocation: AgentInvocation, worktreePath: string, options?: AgentInvocationOptions): Promise<AgentResult>;
}
/**
 * Backend that invokes agents via the Anthropic Claude CLI.
 */
export declare class ClaudeBackend implements AgentBackend {
    private readonly config;
    private readonly logger;
    readonly name = "claude";
    private readonly cliCommand;
    private readonly defaultTimeout;
    private readonly defaultModel;
    private readonly allowedTools;
    private readonly strictMcpConfig;
    private readonly mcpConfigFormat;
    private readonly structuredUsageOnly;
    constructor(config: BackendRuntimeConfig, logger: LoggerLike);
    init(): Promise<void>;
    invoke(invocation: AgentInvocation, worktreePath: string, options?: AgentInvocationOptions): Promise<AgentResult>;
}
//# sourceMappingURL=backend.d.ts.map