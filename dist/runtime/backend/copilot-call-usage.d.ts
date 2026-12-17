import { type Evidence } from './usage-counters.js';
export declare function callAliases(data: Record<string, unknown>): string[];
/** Lower bounds only: delivery of every call in a streamed/truncated log is not guaranteed. */
export declare class CopilotCallUsage {
    private readonly aliases;
    private readonly calls;
    private readonly snapshots;
    private readonly conversations;
    private readonly messages;
    private readonly usageEvents;
    private nextUsage;
    observe(data: Record<string, unknown>, modelHint?: string, kind?: 'message' | 'usage' | 'identity' | 'covered', eventId?: string, conversation?: string): void;
    totals(): {
        models: Map<string, Evidence>;
        aggregate: Evidence;
    };
}
//# sourceMappingURL=copilot-call-usage.d.ts.map