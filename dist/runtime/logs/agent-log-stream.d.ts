/**
 * Migration-agnostic live and historical agent log streaming utilities.
 *
 * Persists live stdout/stderr chunks to `<logDir>/<safeId>.log`, tracks
 * running-to-completed invocation metadata in `<logDir>/<safeId>.meta.json`
 * via atomic writes, and formats Copilot JSONL, Claude JSON envelopes,
 * `[stderr]` lines, and plain-text agent output streams.
 */
export type AgentLogStatus = 'running' | 'ok' | 'failed' | 'cancelled';
export interface AgentLogMetadata {
    readonly id: string;
    readonly generation?: number;
    readonly stage: string;
    readonly role: string;
    readonly taskId?: string;
    readonly unitId?: string;
    readonly model: string;
    readonly attempt: number;
    readonly status: AgentLogStatus;
    readonly startedAt: string;
    readonly completedAt?: string;
    readonly durationMs?: number;
    readonly inputTokens?: number;
    readonly cachedTokens?: number;
    readonly outputTokens?: number;
    readonly costUsd?: number;
    readonly error?: string;
    readonly logFile: string;
}
export interface AgentLogStreamStartInput {
    readonly logDir: string;
    readonly invocationId: string;
    readonly meta: Omit<AgentLogMetadata, 'id' | 'status' | 'logFile'>;
}
export interface AgentLogStreamCompleteInput {
    readonly status: Exclude<AgentLogStatus, 'running'>;
    readonly completedAt?: string;
    readonly durationMs?: number;
    readonly inputTokens?: number;
    readonly cachedTokens?: number;
    readonly outputTokens?: number;
    readonly costUsd?: number;
    readonly error?: string;
    readonly fallbackStdout?: string;
    readonly fallbackStderr?: string;
}
export interface AgentLogMetaEntry {
    readonly meta: AgentLogMetadata;
    readonly logPath: string;
}
export interface AgentLogTailResult {
    readonly raw: string;
    readonly formatted: string;
    readonly truncated: boolean;
}
export declare const DEFAULT_AGENT_LOG_TAIL_CHARS = 64000;
/**
 * Serialized, best-effort writer for live agent `.log` chunks and atomic
 * `.meta.json` lifecycle metadata.
 *
 * All filesystem operations are serialized through a single internal promise
 * chain and swallow I/O errors so logging issues never disrupt agent runs.
 */
export declare class AgentLogStreamWriter {
    readonly logFilename: string;
    readonly logPath: string;
    readonly metaPath: string;
    private readonly logDir;
    private readonly invocationId;
    private readonly initialMeta;
    private logChain;
    private streamedChunkCount;
    private dirEnsured;
    private lastStream?;
    private atLineStart;
    constructor(input: AgentLogStreamStartInput);
    /**
     * Create `logDir` and atomically write `<safeId>.meta.json` with `status: 'running'`.
     * Best-effort: never rejects.
     */
    start(): Promise<void>;
    /**
     * Enqueue a live stdout or stderr chunk onto the serialized append chain.
     * Stderr lines are prefixed with `[stderr] `. Empty chunks are ignored.
     */
    append(chunk: string, stream: 'stdout' | 'stderr'): void;
    /**
     * Number of non-empty chunks appended so far.
     */
    getChunkCount(): number;
    /**
     * Wait for all previously queued log operations to settle.
     */
    flush(): Promise<void>;
    /**
     * Flush pending log appends (writing optional fallback output if zero chunks
     * were streamed) and atomically update `<safeId>.meta.json` with final fields.
     * Best-effort: never rejects.
     */
    complete(finalFields: AgentLogStreamCompleteInput): Promise<void>;
    private buildBaseMeta;
}
/**
 * Convert raw agent output (Copilot JSONL, Claude JSON envelopes, `[stderr]`
 * lines, malformed JSON lines, or plain text) into clean, human-readable lines
 * for live and historical inspection.
 *
 * Performs `messageId`-aware deduplication so canonical `assistant.message`
 * events supersede earlier `assistant.message_delta` chunks without repeating
 * text.
 */
export declare function formatAgentOutputStream(raw: string): string;
/**
 * Load all valid `.meta.json` files from `logDir`, ignoring corrupt or partial
 * entries. Results are sorted chronologically by `startedAt`, then by `id`.
 */
export declare function readAgentLogMetaFiles(logDir: string): Promise<readonly AgentLogMetaEntry[]>;
/**
 * Read the trailing characters of an agent log file and return both the raw
 * tail and its formatted representation.
 *
 * Returns an empty result if the log file does not exist or cannot be read.
 */
export declare function readAgentLogTail(logPath: string, maxChars?: number): Promise<AgentLogTailResult>;
//# sourceMappingURL=agent-log-stream.d.ts.map