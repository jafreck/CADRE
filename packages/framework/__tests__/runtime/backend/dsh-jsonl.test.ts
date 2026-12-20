import { describe, expect, it } from 'vitest';
import { parseDshJsonl } from '../../../src/runtime/backend/dsh-jsonl.js';

function lines(...events: Array<Record<string, unknown>>): string {
  return events.map((event) => JSON.stringify(event)).join('\n');
}

describe('parseDshJsonl', () => {
  it('uses the lossless final answer and parses a completed turn', () => {
    const parsed = parseDshJsonl(
      lines(
        { type: 'session', sessionId: 'session-abc', cwd: '/repo' },
        { type: 'text', text: 'intermediate reply' },
        { type: 'status', phase: 'turn_start', turn: 1 },
        { type: 'status', phase: 'step_end', turn: 1, step: 1, usage: { inputTokens: 10, outputTokens: 4 } },
        { type: 'final', sessionId: 'session-abc', reason: { kind: 'completed' }, text: 'done' },
      ),
      'deepseek-chat',
    );

    expect(parsed.isJsonl).toBe(true);
    expect(parsed.sessionId).toBe('session-abc');
    expect(parsed.terminal).toEqual({ status: 'complete', content: 'done' });
    expect(parsed.textContent).toBe('done');
    expect(parsed.errorMessage).toBeUndefined();
    expect(parsed.turnReason).toEqual({ kind: 'completed' });
    expect(parsed.tokenUsage).toEqual({
      input: 10,
      freshInput: 10,
      output: 4,
      model: 'deepseek-chat',
      status: 'complete',
    });
  });

  it('keeps input inclusive and sums disjoint step usage across a turn', () => {
    const parsed = parseDshJsonl(
      lines(
        {
          type: 'status',
          phase: 'step_end',
          turn: 1,
          step: 1,
          usage: { inputTokens: 10, outputTokens: 4, cacheReadTokens: 3, cacheWriteTokens: 1, reasoningTokens: 2 },
        },
        {
          type: 'status',
          phase: 'step_end',
          turn: 1,
          step: 2,
          usage: { inputTokens: 20, outputTokens: 5, cacheReadTokens: 7 },
        },
        { type: 'final', reason: { kind: 'completed' }, text: 'done' },
      ),
      'provider/model',
    );

    expect(parsed.tokenUsage).toEqual({
      input: 41,
      freshInput: 30,
      output: 9,
      cachedInput: 10,
      cacheWriteInput: 1,
      reasoning: 2,
      model: 'provider/model',
      status: 'complete',
    });
  });

  it('marks usage partial when any step_end omitted its sample', () => {
    const parsed = parseDshJsonl(
      lines(
        { type: 'status', phase: 'step_end', step: 1, usage: { inputTokens: 8, outputTokens: 2 } },
        { type: 'status', phase: 'step_end', step: 2 },
        { type: 'final', reason: { kind: 'completed' }, text: 'done' },
      ),
    );

    expect(parsed.tokenUsage).toEqual({
      input: 8,
      freshInput: 8,
      output: 2,
      model: 'unknown',
      status: 'partial',
    });
  });

  it('normalizes tool calls and their completion status', () => {
    const parsed = parseDshJsonl(
      lines(
        { type: 'tool_call', callId: 'call-1', tool: 'bash', input: { command: 'npm test' } },
        { type: 'tool_result', callId: 'call-1', status: 'error', result: 'failed' },
        { type: 'tool_call', callId: 'call-2', tool: 'read', input: {} },
        { type: 'tool_result', callId: 'call-2', status: 'completed', result: 'ok' },
        { type: 'final', reason: { kind: 'completed' }, text: 'done' },
      ),
    );

    expect(parsed.toolCalls).toEqual([
      { name: 'bash', status: 'error', toolCallId: 'call-1' },
      { name: 'read', status: 'completed', toolCallId: 'call-2' },
    ]);
  });

  it('reports a non-completed final reason as an error with retry metadata', () => {
    const parsed = parseDshJsonl(
      lines({
        type: 'final',
        reason: {
          kind: 'error',
          error: { code: 'RATE_LIMIT', message: 'rate limit exceeded', status: 429, providerRetryAfterMs: 5000 },
        },
        text: '',
      }),
    );

    expect(parsed.terminal).toEqual({ status: 'error' });
    expect(parsed.errorMessage).toContain('RATE_LIMIT');
    expect(parsed.errorMessage).toContain('rate limit exceeded');
    expect(parsed.retryAfterMs).toBe(5000);
  });

  it('reports a runner error event when no final event was written', () => {
    const parsed = parseDshJsonl(lines({ type: 'error', message: 'session "missing" does not exist' }));

    expect(parsed.terminal).toEqual({ status: 'error' });
    expect(parsed.errorEvents).toEqual(['session "missing" does not exist']);
    expect(parsed.errorMessage).toBe('session "missing" does not exist');
  });

  it('explains a truncated event stream with no final event', () => {
    const parsed = parseDshJsonl(lines({ type: 'session', sessionId: 'session-1', cwd: '/repo' }));

    expect(parsed.terminal).toEqual({ status: 'incomplete' });
    expect(parsed.errorMessage).toBe('DSH event stream ended without a final event');
  });

  it('treats plain output as a non-JSON fallback', () => {
    const parsed = parseDshJsonl('plain answer');

    expect(parsed.isJsonl).toBe(false);
    expect(parsed.textContent).toBe('plain answer');
    expect(parsed.terminal).toEqual({ status: 'incomplete' });
    expect(parsed.tokenUsage).toBeNull();
  });

  it('ignores malformed and unrelated JSON lines', () => {
    const parsed = parseDshJsonl([
      'not json',
      JSON.stringify({ unrelated: true }),
      JSON.stringify({ type: 'final', reason: { kind: 'completed' }, text: 'done' }),
    ].join('\n'));

    expect(parsed.isJsonl).toBe(true);
    expect(parsed.events).toHaveLength(1);
    expect(parsed.terminal).toEqual({ status: 'complete', content: 'done' });
  });
});
