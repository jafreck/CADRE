import { appendFile, mkdir } from 'node:fs/promises';
import { dirname, join } from 'node:path';

export type LogLevel = 'debug' | 'info' | 'warn' | 'error';

export interface LogEntry {
  timestamp: string;
  level: LogLevel;
  source: string;
  message: string;
  data?: Record<string, unknown>;
  [key: string]: unknown;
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
  /** Directory for JSONL log file output. Omit for console-only logging. */
  logDir?: string;
  level: LogLevel;
  console: boolean;
  source: string;
}

const LOG_LEVELS: Record<LogLevel, number> = {
  debug: 0,
  info: 1,
  warn: 2,
  error: 3,
};

export class Logger implements LoggerLike {
  private readonly opts: LoggerConfig;
  private readonly logFile: string | undefined;
  private initPromise: Promise<unknown> | null = null;
  private pendingWrites: Promise<unknown>[] = [];

  constructor(opts: Partial<LoggerConfig> & { source: string }) {
    this.opts = {
      logDir: opts.logDir,
      level: opts.level ?? 'info',
      console: opts.console ?? true,
      source: opts.source,
    };
    this.logFile = this.opts.logDir ? join(this.opts.logDir, `${this.opts.source}.log`) : undefined;
  }

  private async ensureDir(): Promise<void> {
    if (!this.logFile) return;
    if (!this.initPromise) {
      this.initPromise = mkdir(dirname(this.logFile), { recursive: true });
    }
    await this.initPromise;
  }

  private shouldLog(level: LogLevel): boolean {
    return LOG_LEVELS[level] >= LOG_LEVELS[this.opts.level];
  }

  private formatConsole(entry: LogEntry): string {
    const ts = entry.timestamp.slice(11, 23);
    const levelTag = entry.level.toUpperCase().padEnd(5);
    const ctx = [
      entry['workItemId'] != null ? `#${String(entry['workItemId'])}` : null,
      entry['phase'] != null ? `P${String(entry['phase'])}` : null,
      typeof entry['taskId'] === 'string' ? entry['taskId'] : null,
    ]
      .filter(Boolean)
      .join(' ');
    const ctxStr = ctx ? ` [${ctx}]` : '';
    return `${ts} ${levelTag} [${entry.source}]${ctxStr} ${entry.message}`;
  }

  private async writeEntry(entry: LogEntry): Promise<void> {
    if (!this.shouldLog(entry.level)) return;

    if (this.opts.console) {
      const formatted = this.formatConsole(entry);
      if (entry.level === 'error') {
        console.error(formatted);
      } else if (entry.level === 'warn') {
        console.warn(formatted);
      } else {
        console.log(formatted);
      }
    }

    if (!this.logFile) return;

    const targetFile = this.logFile;
    const writePromise = (async () => {
      try {
        await this.ensureDir();
        const line = JSON.stringify(entry) + '\n';
        await appendFile(targetFile, line, 'utf-8');
      } catch {
        // Best-effort log persistence
      }
    })();
    this.pendingWrites.push(writePromise);
    writePromise.finally(() => {
      const idx = this.pendingWrites.indexOf(writePromise);
      if (idx >= 0) this.pendingWrites.splice(idx, 1);
    });
  }

  /**
   * Flush all pending log writes. Call before process exit to avoid data loss.
   */
  async flush(): Promise<void> {
    await Promise.allSettled(this.pendingWrites);
  }

  private buildEntry(
    level: LogLevel,
    message: string,
    context?: Record<string, unknown>,
  ): LogEntry {
    return {
      ...context,
      timestamp: new Date().toISOString(),
      level,
      source: this.opts.source,
      message,
    };
  }

  debug(message: string, context?: Record<string, unknown>): void {
    void this.writeEntry(this.buildEntry('debug', message, context));
  }

  info(message: string, context?: Record<string, unknown>): void {
    void this.writeEntry(this.buildEntry('info', message, context));
  }

  warn(message: string, context?: Record<string, unknown>): void {
    void this.writeEntry(this.buildEntry('warn', message, context));
  }

  error(message: string, context?: Record<string, unknown>): void {
    void this.writeEntry(this.buildEntry('error', message, context));
  }

  event(event: RuntimeEvent, level: LogLevel = 'info'): void {
    void this.writeEntry(
      this.buildEntry(level, event.type, {
        data: event as Record<string, unknown>,
      }),
    );
  }

  /**
   * Create a child logger with an explicit source name or config overrides.
   */
  child(
    sourceOrOverrides: string | (Partial<LoggerConfig> & { source: string }),
    logDir?: string,
  ): Logger {
    if (typeof sourceOrOverrides === 'string') {
      return new Logger({
        logDir: logDir ?? this.opts.logDir,
        level: this.opts.level,
        console: this.opts.console,
        source: sourceOrOverrides,
      });
    }
    return new Logger({
      logDir: sourceOrOverrides.logDir ?? this.opts.logDir,
      level: sourceOrOverrides.level ?? this.opts.level,
      console: sourceOrOverrides.console ?? this.opts.console,
      source: sourceOrOverrides.source,
    });
  }
}
