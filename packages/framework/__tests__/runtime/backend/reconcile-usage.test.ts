import { describe, expect, it } from 'vitest';
import { parseCopilotJsonl, parseCopilotUsageFile } from '../../../src/runtime/backend/copilot-jsonl.js';
import { reconcileTokenUsage, type TokenUsageDetail } from '../../../src/runtime/index.js';

describe('reconcileTokenUsage', () => {
  const primary: TokenUsageDetail = { input: 100, output: 5, model: 'selected', status: 'complete' };

  it('adds explicitly fresh and cached lower bounds but never assumes inclusive input is fresh', () => {
    const receipt = parseCopilotUsageFile('{"tokenDetails":{"input":{"tokenCount":100},"output":{"tokenCount":5}}}')!.tokenUsage;
    const inclusive = parseCopilotUsageFile('{"modelMetrics":{"A":{"usage":{"inputTokens":100,"outputTokens":5}}}}')!.tokenUsage;
    const stream = parseCopilotJsonl('{"type":"result","usage":{"cacheReadTokens":60}}').tokenUsage;
    expect(receipt.freshInput).toBe(100);
    expect(inclusive.freshInput).toBeUndefined();
    expect(reconcileTokenUsage(receipt, stream)).toMatchObject({
      input: 160, freshInput: 100, cachedInput: 60, output: 5, status: 'partial',
    });
    expect(reconcileTokenUsage(inclusive, stream)).toMatchObject({ input: 100, cachedInput: 60, output: 5 });
  });

  it('retains a second observed model even when the receipt has an apparently exact partition', () => {
    const receipt = parseCopilotUsageFile('{"modelMetrics":{"A":{"usage":{"inputTokens":100,"outputTokens":5}}}}')!.tokenUsage;
    const stream = parseCopilotJsonl('{"type":"assistant.usage","data":{"model":"B","inputTokens":40,"outputTokens":2}}').tokenUsage;
    expect(reconcileTokenUsage(receipt, stream)).toMatchObject({
      input: 140, output: 7, status: 'partial', byModel: { A: { input: 100, output: 5 }, B: { input: 40, output: 2 } },
    });
  });

  it('keeps preferred cumulative provenance while adopting an exactly matching observed split', () => {
    const byModel = { a: { input: 75, output: 1 }, b: { input: 25, output: 4 } };
    expect(reconcileTokenUsage(primary, { ...primary, model: 'b', byModel, status: 'partial' }))
      .toEqual({ ...primary, byModel });
  });

  it('prefers a covering secondary complete source but never suppresses a contradictory lower bound', () => {
    const partial: TokenUsageDetail = { input: 90, output: 0, status: 'partial', model: 'selected' };
    const terminal: TokenUsageDetail = { ...primary, model: 'observed' };
    expect(reconcileTokenUsage(partial, terminal)).toEqual(terminal);
    expect(reconcileTokenUsage({ ...partial, input: 110 }, terminal))
      .toMatchObject({ input: 110, output: 5, status: 'partial' });
    expect(reconcileTokenUsage({ ...primary, output: 2 }, terminal))
      .toMatchObject({ input: 100, output: 5, status: 'partial' });
  });

  it('keeps disjoint cache-read and cache-write lower bounds without counting overlapping input twice', () => {
    expect(reconcileTokenUsage(
      { ...primary, cachedInput: 70, status: 'partial' },
      { ...primary, cacheWriteInput: 60, status: 'partial' },
    )).toMatchObject({ input: 130, output: 5, cachedInput: 70, cacheWriteInput: 60, status: 'partial' });
    expect(reconcileTokenUsage(null, undefined)).toBeNull();
  });
});
