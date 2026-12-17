import { appendFile, mkdir } from 'node:fs/promises';
import { dirname, join } from 'node:path';
import { homedir } from 'node:os';
const LOG_LEVELS = {
    debug: 0,
    info: 1,
    warn: 2,
    error: 3,
};
export class Logger {
    opts;
    logFile;
    initPromise = null;
    constructor(opts) {
        this.opts = {
            logDir: opts.logDir ?? join(homedir(), '.cadre', 'logs'),
            level: opts.level ?? 'info',
            console: opts.console ?? true,
            source: opts.source,
        };
        this.logFile = join(this.opts.logDir, `${this.opts.source}.log`);
    }
    async ensureDir() {
        if (!this.initPromise) {
            this.initPromise = mkdir(dirname(this.logFile), { recursive: true });
        }
        await this.initPromise;
    }
    shouldLog(level) {
        return LOG_LEVELS[level] >= LOG_LEVELS[this.opts.level];
    }
    formatConsole(entry) {
        const ts = entry.timestamp.slice(11, 23);
        const levelTag = entry.level.toUpperCase().padEnd(5);
        const ctx = [
            entry.workItemId != null ? `#${entry.workItemId}` : null,
            entry.phase != null ? `P${entry.phase}` : null,
            entry.taskId ?? null,
        ]
            .filter(Boolean)
            .join(' ');
        const ctxStr = ctx ? ` [${ctx}]` : '';
        return `${ts} ${levelTag} [${entry.source}]${ctxStr} ${entry.message}`;
    }
    pendingWrites = [];
    async writeEntry(entry) {
        if (!this.shouldLog(entry.level))
            return;
        if (this.opts.console) {
            const formatted = this.formatConsole(entry);
            if (entry.level === 'error') {
                console.error(formatted);
            }
            else if (entry.level === 'warn') {
                console.warn(formatted);
            }
            else {
                console.log(formatted);
            }
        }
        const writePromise = (async () => {
            try {
                await this.ensureDir();
                const line = JSON.stringify(entry) + '\n';
                await appendFile(this.logFile, line, 'utf-8');
            }
            catch {
            }
        })();
        this.pendingWrites.push(writePromise);
        // Clean up resolved promises to avoid unbounded growth
        writePromise.finally(() => {
            const idx = this.pendingWrites.indexOf(writePromise);
            if (idx >= 0)
                this.pendingWrites.splice(idx, 1);
        });
    }
    /**
     * Flush all pending log writes. Call before process exit to avoid data loss.
     */
    async flush() {
        await Promise.allSettled(this.pendingWrites);
    }
    buildEntry(level, message, context) {
        return {
            timestamp: new Date().toISOString(),
            level,
            source: this.opts.source,
            message,
            ...context,
        };
    }
    debug(message, context) {
        void this.writeEntry(this.buildEntry('debug', message, context));
    }
    info(message, context) {
        void this.writeEntry(this.buildEntry('info', message, context));
    }
    warn(message, context) {
        void this.writeEntry(this.buildEntry('warn', message, context));
    }
    error(message, context) {
        void this.writeEntry(this.buildEntry('error', message, context));
    }
    event(event, level = 'info') {
        void this.writeEntry(this.buildEntry(level, event.type, {
            data: event,
        }));
    }
    child(workItemId, logDir) {
        return new Logger({
            logDir: logDir ?? this.opts.logDir,
            level: this.opts.level,
            console: this.opts.console,
            source: `workitem-${workItemId}`,
        });
    }
    agentLogger(agentName, workItemId, logDir) {
        return new Logger({
            logDir,
            level: 'debug',
            console: false,
            source: agentName,
        });
    }
}
//# sourceMappingURL=logger.js.map