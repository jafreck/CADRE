import { type ChildProcess } from 'node:child_process';
export interface ProcessResult {
    exitCode: number | null;
    stdout: string;
    stderr: string;
    signal: NodeJS.Signals | null;
    timedOut: boolean;
    /** True when the process was terminated because the caller's AbortSignal aborted. */
    cancelled?: boolean;
    /** Elapsed wall-clock time in milliseconds. */
    duration: number;
    /** True when stdout exceeded `maxBuffer` and trailing bytes were dropped from the in-memory buffer. */
    stdoutTruncated?: boolean;
    /** True when stderr exceeded `maxBuffer` and trailing bytes were dropped from the in-memory buffer. */
    stderrTruncated?: boolean;
}
/**
 * Rich error thrown when a spawned process fails (non-zero exit, timeout, or
 * cancellation), preserving full stdout, stderr, exit status, signal, timeout,
 * and cancellation metadata.
 */
export declare class ProcessExecutionError extends Error {
    readonly command: string;
    readonly args: readonly string[];
    readonly exitCode: number | null;
    readonly signal: NodeJS.Signals | null;
    readonly timedOut: boolean;
    readonly cancelled: boolean;
    readonly duration: number;
    readonly stdout: string;
    readonly stderr: string;
    readonly result: ProcessResult;
    constructor(command: string, args: readonly string[], result: ProcessResult, message?: string);
}
/** Assert a ProcessResult succeeded (exitCode === 0, not timedOut, not cancelled), throwing ProcessExecutionError otherwise. */
export declare function assertProcessSuccess(command: string, args: readonly string[], result: ProcessResult): ProcessResult;
export interface SpawnOpts {
    cwd?: string;
    env?: Record<string, string | undefined>;
    timeout?: number;
    shell?: string | boolean;
    /** Optional streaming callback invoked with each decoded stdout/stderr chunk. */
    onData?: (chunk: string, stream: 'stdout' | 'stderr') => void;
    /** Optional AbortSignal to cancel the spawned process tree. */
    signal?: AbortSignal;
    /** Maximum bytes to buffer in memory per stream (stdout/stderr). Defaults to unbounded. */
    maxBuffer?: number;
    /** Optional grace period (ms) after 'exit' before forcing completion if child descriptors remain open. */
    exitCloseGraceMs?: number;
    /** Grace period (ms) between SIGTERM and SIGKILL when terminating a process group. Defaults to 5000ms (or 500ms on explicit abort). */
    killGraceMs?: number;
}
/** Check whether a POSIX process group still has any living members. */
export declare function isProcessGroupAlive(pgid: number): boolean;
/**
 * Terminate a detached process group with SIGTERM, escalating to SIGKILL
 * after `graceMs` if any descendant in the group survives.
 */
export declare function terminateProcessGroup(pid: number, graceMs?: number): Promise<void>;
/**
 * Strip VS Code IPC environment variables to ensure truly headless execution.
 * Pass additionalPrefixes to strip extra keys/prefixes beyond the built-in list.
 */
export declare function stripVSCodeEnv(env: Record<string, string | undefined>, additionalPrefixes?: string[]): Record<string, string | undefined>;
/**
 * Spawn a child process and collect its output.
 * Returns a ProcessResult when the process exits or times out.
 */
export declare function spawnProcess(command: string, args: string[], opts?: SpawnOpts): {
    promise: Promise<ProcessResult>;
    process: ChildProcess;
};
/**
 * Run a command and wait for the result. Convenience wrapper around spawnProcess.
 */
export declare function exec(command: string, args: string[], opts?: SpawnOpts): Promise<ProcessResult>;
/**
 * Run a command and throw a {@link ProcessExecutionError} (preserving stdout,
 * stderr, exit status, timeout, and cancellation details) if it fails.
 */
export declare function execOrThrow(command: string, args: string[], opts?: SpawnOpts): Promise<ProcessResult>;
/**
 * Run a shell command string (through the shell).
 */
export declare function execShell(command: string, opts?: Omit<SpawnOpts, 'shell'>): Promise<ProcessResult>;
/**
 * Scoped process tracker that tracks child processes and their POSIX process
 * groups so a run or component can cleanly terminate only its own subprocesses.
 */
export declare class ProcessTracker {
    private readonly children;
    private readonly processGroups;
    track(child: ChildProcess): void;
    getCount(): number;
    /** Synchronously send SIGTERM to all tracked child processes/groups and clear the set. */
    killAllSync(): void;
    /**
     * Terminate all tracked child processes and process groups with SIGTERM,
     * escalating to SIGKILL after half of `timeoutMs`, and await full exit.
     */
    killAll(timeoutMs?: number): Promise<void>;
    private pruneProcessGroups;
}
export declare function trackProcess(child: ChildProcess): void;
export declare function killAllTrackedProcesses(): void;
export declare function killAllTrackedProcessesAsync(timeoutMs?: number): Promise<void>;
export declare function getTrackedProcessCount(): number;
export declare function resolveLoginShellEnv(): Promise<Record<string, string>>;
/** Reset the cached login shell env (for testing). */
export declare function _resetLoginShellEnvCache(): void;
//# sourceMappingURL=exec.d.ts.map