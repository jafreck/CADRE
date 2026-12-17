export type LogLevel = 'debug' | 'info' | 'warn' | 'error';
export interface LogEntry {
    timestamp: string;
    level: LogLevel;
    source: string;
    workItemId?: string;
    phase?: number;
    taskId?: string;
    message: string;
    data?: Record<string, unknown>;
}
export interface RuntimeEvent {
    type: string;
    [key: string]: unknown;
}
export interface LoggerLike {
    debug(message: string, context?: Record<string, unknown>): void;
    info(message: string, context?: Record<string, unknown>): void;
    warn(message: string, context?: Record<string, unknown>): void;
    error(message: string, context?: Record<string, unknown>): void;
}
export interface LoggerConfig {
    logDir: string;
    level: LogLevel;
    console: boolean;
    source: string;
}
export type LoggerOptions = LoggerConfig;
export declare class Logger implements LoggerLike {
    private readonly opts;
    private readonly logFile;
    private initPromise;
    constructor(opts: Partial<LoggerOptions> & {
        source: string;
    });
    private ensureDir;
    private shouldLog;
    private formatConsole;
    private pendingWrites;
    private writeEntry;
    /**
     * Flush all pending log writes. Call before process exit to avoid data loss.
     */
    flush(): Promise<void>;
    private buildEntry;
    debug(message: string, context?: Record<string, unknown>): void;
    info(message: string, context?: Record<string, unknown>): void;
    warn(message: string, context?: Record<string, unknown>): void;
    error(message: string, context?: Record<string, unknown>): void;
    event(event: RuntimeEvent, level?: LogLevel): void;
    child(workItemId: string, logDir?: string): Logger;
    agentLogger(agentName: string, workItemId: string, logDir: string): Logger;
}
//# sourceMappingURL=logger.d.ts.map