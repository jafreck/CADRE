import { accumulate, hasCounters, isRecord, maximum, normalizedCounts, readCounters, type Evidence } from './usage-counters.js';

interface Call {
  model: string;
  counters: Evidence;
}
interface IdentifiedCall extends Call {
  aliases: Set<string>;
  covered?: boolean;
}
interface Observation extends Call {
  alias?: string;
}

export function callAliases(data: Record<string, unknown>): string[] {
  const aliases: string[] = [];
  const alias = (kind: string, value: unknown): void => {
    if (typeof value === 'string' && value) aliases.push(`${kind}:${value}`);
  };
  alias('api', data.model_call_id ?? data.apiCallId);
  alias('req', data.request_id ?? data.requestId);
  alias('req', data.github_request_id);
  if (isRecord(data.accounting)) {
    const { sourceSessionId, usageId } = data.accounting;
    if (typeof sourceSessionId === 'string' && typeof usageId === 'string') {
      alias('accounting', JSON.stringify([sourceSessionId, usageId]));
    }
  }
  return aliases;
}

/** Lower bounds only: delivery of every call in a streamed/truncated log is not guaranteed. */
export class CopilotCallUsage {
  private readonly aliases = new Map<string, IdentifiedCall>();
  private readonly calls = new Set<IdentifiedCall>();
  private readonly snapshots = new Map<string, Evidence>();
  private readonly conversations = new Map<string, Call>();
  private readonly messages = new Map<string, Observation>();
  private readonly usageEvents = new Map<string, Observation>();
  private nextUsage = 0;

  observe(data: Record<string, unknown>, modelHint?: string, kind?: 'message' | 'usage' | 'identity' | 'covered', eventId?: string, conversation?: string): void {
    const model = typeof data.model === 'string' && data.model || modelHint || 'unknown';
    const counters = kind === 'identity' || kind === 'covered' ? {} : readCounters(data);
    const aliases = callAliases(data);

    const record = (observations: Map<string, Observation>, key: string, value: Evidence): void => {
      const previous = observations.get(key);
      observations.set(key, {
        model: model === 'unknown' ? previous?.model ?? model : model,
        counters: maximum(previous?.counters ?? {}, value),
        alias: aliases[0] ?? previous?.alias,
      });
    };
    if (kind === 'message' && typeof data.messageId === 'string' && counters.output !== undefined) {
      record(this.messages, data.messageId, { output: counters.output });
    }
    if (kind === 'usage' && hasCounters(counters)) {
      // Unlike checkpoints these are per-call deliveries, even on CLIs without API IDs.
      record(this.usageEvents, eventId ? `event:${eventId}` : aliases[0] ?? `anonymous:${++this.nextUsage}`, counters);
    }
    if (!aliases.length) {
      if (hasCounters(counters)) {
        if (conversation) {
          const key = JSON.stringify([conversation, model]);
          this.conversations.set(key, { model, counters: maximum(this.conversations.get(key)?.counters ?? {}, counters) });
        } else {
          this.snapshots.set(model, maximum(this.snapshots.get(model) ?? {}, counters));
        }
      }
      return;
    }
    let call: IdentifiedCall | undefined;
    for (const id of aliases) {
      const previous = this.aliases.get(id);
      if (!previous || previous === call) continue;
      if (!call) {
        call = previous;
      } else {
        // A later event can bridge the API and request IDs from two older events.
        call.counters = maximum(call.counters, previous.counters);
        call.covered ||= previous.covered;
        if (call.model === 'unknown') call.model = previous.model;
        this.calls.delete(previous);
        for (const oldId of previous.aliases) {
          this.aliases.set(oldId, call);
          call.aliases.add(oldId);
        }
      }
    }
    if (!call && !hasCounters(counters) && aliases.length < 2 && kind !== 'covered') return;
    call ??= { model, counters: {}, aliases: new Set() };
    if (call.model === 'unknown') call.model = model;
    if (kind === 'covered') call.covered = true;
    call.counters = maximum(call.counters, counters);
    this.calls.add(call);
    for (const id of aliases) {
      call.aliases.add(id);
      this.aliases.set(id, call);
    }
  }

  totals(): { models: Map<string, Evidence>; aggregate: Evidence } {
    const sums = (calls: Iterable<Call>): Map<string, Evidence> => {
      const totals = new Map<string, Evidence>();
      for (const { model, counters } of calls) {
        if (!hasCounters(counters)) continue;
        const total = totals.get(model) ?? {};
        const row = normalizedCounts(counters);
        accumulate(total, { ...row, reasoning: counters.reasoning, suspect: counters.suspect });
        totals.set(model, total);
      }
      return totals;
    };
    const models = new Map<string, Evidence>();
    let aggregate: Evidence = {};
    const grouped = (observations: Map<string, Observation>): Iterable<Call> => {
      const byCall = new Map<IdentifiedCall | string, Call>();
      for (const [id, obs] of observations) {
        const call = obs.alias ? this.aliases.get(obs.alias) : undefined;
        if (call?.covered) continue;
        const key = call || id;
        byCall.set(key, { model: call?.model || obs.model, counters: maximum(byCall.get(key)?.counters ?? {}, obs.counters) });
      }
      return byCall.values();
    };
    // Messages and checkpoints can describe calls already in `totals`. They are
    // alternative lower bounds, never additional usage on top of those calls.
    for (const source of [sums([...this.calls].filter(call => !call.covered)), sums(grouped(this.messages)), sums(grouped(this.usageEvents)), sums(this.conversations.values()), this.snapshots]) {
      const total: Evidence = {};
      for (const [model, counters] of source) {
        if (model !== 'unknown') models.set(model, maximum(models.get(model) ?? {}, counters));
        accumulate(total, counters);
      }
      aggregate = maximum(aggregate, total);
    }
    const named: Evidence = {};
    for (const row of models.values()) accumulate(named, row);
    return { models, aggregate: maximum(aggregate, named) };
  }
}
