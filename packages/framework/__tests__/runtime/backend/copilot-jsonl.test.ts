import { describe, it, expect } from 'vitest';
import { createCopilotProgressTracker, parseCopilotJsonl, parseCopilotUsageFile } from '../../../src/runtime/backend/copilot-jsonl.js';

describe('Copilot structured progress', () => {
  it('recognizes only complete assistant and tool events across stdout chunks', () => {
    const progress = createCopilotProgressTracker();
    expect(progress('{"type":"assistant.mes', 'stdout')).toBe(false);
    expect(progress('{"type":"assistant.message"}\n', 'stderr')).toBe(false);
    expect(progress('sage"}\n{"type":"assistant.', 'stdout')).toBe(true);
    expect(progress('message_delta"}\r\n', 'stdout')).toBe(true);
    expect(progress('not JSON\nnull\n{"type":"session.start"}\n{"type":"result"}\n', 'stdout')).toBe(false);
    expect(progress('other\n{"type":"tool.execution_start"}\n', 'stdout')).toBe(true);
    expect(progress('{"type":"tool.execution_complete"}\n', 'stdout')).toBe(true);
  });
});

describe('Copilot terminal content', () => {
  const message = '{"type":"assistant.message","data":{"content":"final"}}';
  const result = '{"type":"result","exitCode":0}';

  it.each([
    ['', 'incomplete'],
    [result, 'incomplete'],
    [`${message}\n{"type":"result"}`, 'incomplete'],
    [`${message}\n{"type":"result","data":{"exitCode":"0"},"exitCode":0}`, 'incomplete'],
    [`${message}\n${result}\n${result}`, 'incomplete'],
    [`${message}\n${result}\n{"type":"session.shutdown"}`, 'incomplete'],
    [`${message}\n${result}\n{"type":`, 'incomplete'],
    [`null\n${message}\n${result}`, 'incomplete'],
    [`${message}\n{"type":"assistant.message","data":{"content":1}}\n${result}`, 'incomplete'],
    [`{"type":"assistant.message_delta","data":{"deltaContent":"only"}}\n${result}`, 'incomplete'],
    [`${message}\n{"type":"result","data":{"exitCode":1}}`, 'error'],
    [`${message}\n{"type":"session.error"}\n${result}`, 'error'],
    [`{"type":"error"}\n${message}\n${result}`, 'error'],
  ])('does not expose content from %s', (stdout, status) => {
    expect(parseCopilotJsonl(stdout).terminal).toEqual({ status });
  });

  it('keeps the final canonical content separate from the transcript', () => {
    const parsed = parseCopilotJsonl(`{"type":"assistant.message","data":{"content":"working"}}\n${message}\n\n${result}\n`, 'requested');
    expect(parsed.textContent).toBe('working\nfinal');
    expect(parsed.terminal).toEqual({ status: 'complete', content: 'final' });
    expect(parsed.observedModel).toBeUndefined();
  });
});

/**
 * Representative JSONL captured from GitHub Copilot CLI 1.0.119-4
 * (`copilot --output-format json`) during a real 2-turn tool-using invocation.
 */
const REAL_COPILOT_MULTI_TURN_JSONL = [
  JSON.stringify({ type: 'session.start', data: { sessionId: '7b7ca009', copilotVersion: '1.0.119-4' } }),
  JSON.stringify({ type: 'session.model_change', data: { source: 'startup', newModel: 'gpt-6.1-sol' } }),
  JSON.stringify({ type: 'assistant.turn_start', data: { turnId: '0' } }),
  JSON.stringify({
    type: 'assistant.message',
    data: {
      messageId: 'msg-1',
      model: 'gpt-6.1-sol',
      content: '',
      toolRequests: [{ toolCallId: 'call_1', name: 'view' }],
      outputTokens: 37,
    },
  }),
  JSON.stringify({
    type: 'tool.execution_start',
    data: { toolCallId: 'call_1', toolName: 'view', arguments: { path: 'package.json' } },
  }),
  JSON.stringify({
    type: 'tool.execution_complete',
    data: { toolCallId: 'call_1', model: 'gpt-6.1-sol', success: true },
  }),
  JSON.stringify({ type: 'assistant.turn_end', data: { turnId: '0' } }),
  JSON.stringify({ type: 'assistant.turn_start', data: { turnId: '1' } }),
  JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'msg-2', deltaContent: 'a' } }),
  JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'msg-2', deltaContent: 'am' } }),
  JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'msg-2', deltaContent: 'f' } }),
  JSON.stringify({
    type: 'assistant.message',
    data: { messageId: 'msg-2', model: 'gpt-6.1-sol', content: 'aamf', outputTokens: 7 },
  }),
  JSON.stringify({ type: 'assistant.turn_end', data: { turnId: '1' } }),
  JSON.stringify({
    type: 'session.usage_checkpoint',
    data: {
      totalNanoAiu: 2709610000,
      totalPremiumRequests: 1,
      promptCacheBreakState: [
        {
          conversation: 'main',
          models: {
            'gpt-6.1-sol': {
              model: 'gpt-6.1-sol',
              prompt_tokens: 10254,
              cache_read: 10166,
              cache_write: 85,
            },
          },
        },
      ],
    },
  }),
  JSON.stringify({
    type: 'result',
    exitCode: 0,
    usage: {
      premiumRequests: 1,
      totalApiDurationMs: 3747,
      sessionDurationMs: 6500,
      codeChanges: { linesAdded: 0, linesRemoved: 0, filesModified: [] },
    },
  }),
].join('\n');

/** Representative `--usage-output-file` JSON emitted by GitHub Copilot CLI 1.0.119-4. */
const REAL_COPILOT_USAGE_FILE = JSON.stringify({
  totalPremiumRequestCost: 1,
  totalUserRequests: 1,
  totalNanoAiu: 982560000,
  aiCreditsStatus: 'complete',
  tokenDetails: {
    input: { tokenCount: 6 },
    cache_read: { tokenCount: 17336 },
    cache_write: { tokenCount: 3056 },
    output: { tokenCount: 44 },
  },
  totalApiDurationMs: 3170,
  codeChanges: { linesAdded: 12, linesRemoved: 3, filesModified: ['src/index.ts'] },
  modelMetrics: {
    'gpt-6.1-sol': {
      requests: { count: 2, cost: 1 },
      usage: {
        inputTokens: 20398,
        outputTokens: 44,
        cacheReadTokens: 17336,
        cacheWriteTokens: 3056,
        reasoningTokens: 0,
      },
    },
  },
  currentModel: 'gpt-6.1-sol',
});

describe('parseCopilotUsageFile', () => {
  it('parses complete cumulative input, output, cacheRead, cacheWrite, model, and premiumRequests from real Copilot CLI usage JSON', () => {
    const parsed = parseCopilotUsageFile(REAL_COPILOT_USAGE_FILE);
    expect(parsed).not.toBeNull();
    expect(parsed!.model).toBe('gpt-6.1-sol');
    expect(parsed!.premiumRequests).toBe(1);
    expect(parsed!.totalApiDurationMs).toBe(3170);
    expect(parsed!.totalNanoAiu).toBe(982560000);
    expect(parsed!.codeChanges).toEqual({
      linesAdded: 12,
      linesRemoved: 3,
      filesModified: ['src/index.ts'],
    });
    expect(parsed!.tokenUsage).toEqual({
      input: 20398,
      freshInput: 6,
      output: 44,
      byModel: { 'gpt-6.1-sol': { input: 20398, output: 44, cachedInput: 17336, cacheWriteInput: 3056 } },
      cachedInput: 17336,
      cacheWriteInput: 3056,
      model: 'gpt-6.1-sol',
      status: 'complete',
    });
  });

  it('aggregates across multiple models in modelMetrics', () => {
    const json = JSON.stringify({
      totalPremiumRequestCost: 3,
      currentModel: 'claude-opus-5.5',
      modelMetrics: {
        'gpt-6.1-sol': { usage: { inputTokens: 1000, outputTokens: 100, cacheReadTokens: 500, cacheWriteTokens: 200, reasoningTokens: 50 } },
        'claude-opus-5.5': { usage: { inputTokens: 2000, outputTokens: 300, cacheReadTokens: 1000, cacheWriteTokens: 400, reasoningTokens: 25 } },
      },
    });
    const parsed = parseCopilotUsageFile(json);
    expect(parsed!.tokenUsage).toEqual({
      input: 3000,
      output: 400,
      byModel: {
        'gpt-6.1-sol': { input: 1000, output: 100, cachedInput: 500, cacheWriteInput: 200 },
        'claude-opus-5.5': { input: 2000, output: 300, cachedInput: 1000, cacheWriteInput: 400 },
      },
      cachedInput: 1500,
      cacheWriteInput: 600,
      reasoning: 75,
      model: 'claude-opus-5.5',
      status: 'complete',
    });
  });

  it('falls back to tokenDetails when modelMetrics is absent', () => {
    const json = JSON.stringify({
      totalPremiumRequestCost: 1,
      tokenDetails: {
        input: { tokenCount: 100 },
        cache_read: { tokenCount: 800 },
        cache_write: { tokenCount: 200 },
        output: { tokenCount: 50 },
      },
    });
    const parsed = parseCopilotUsageFile(json, 'fallback-model');
    expect(parsed!.tokenUsage).toEqual({
      input: 1100,
      freshInput: 100,
      output: 50,
      cachedInput: 800,
      cacheWriteInput: 200,
      model: 'fallback-model',
      status: 'complete',
    });
  });

  it('reconciles inclusive model counts with incomplete fresh buckets or a complementary provider view', () => {
    const parse = (data: object) => parseCopilotUsageFile(JSON.stringify(data))?.tokenUsage;
    expect(parse({
      tokenDetails: { input: { tokenCount: 10 }, output: { tokenCount: 5 } },
      modelMetrics: { a: { usage: { inputTokens: 100, outputTokens: 5 } } },
    })).toMatchObject({ input: 100, output: 5, byModel: { a: { input: 100, output: 5 } } });
    expect(parse({
      modelMetrics: { a: { usage: { inputTokens: 100 } } },
      providerModelMetrics: [{ modelId: 'a', metrics: { usage: { inputTokens: 100, outputTokens: 10 } } }],
    })).toMatchObject({ input: 100, output: 10, byModel: { a: { input: 100, output: 10 } } });
  });

  it('returns null for malformed or empty JSON', () => {
    expect(parseCopilotUsageFile('{broken')).toBeNull();
    expect(parseCopilotUsageFile('{}')).toBeNull();
    expect(parseCopilotUsageFile('{"modelMetrics":{"m":{"usage":{}}}}')).toBeNull();
    expect(parseCopilotUsageFile('{"tokenDetails":{"input":{"tokenCount":1e400}}}')).toBeNull();
  });

  it('keeps valid aggregate totals without assigning them to an empty model metric', () => {
    const parsed = parseCopilotUsageFile(JSON.stringify({
      modelMetrics: { m: { usage: {} } }, currentModel: 'selected',
      tokenDetails: { input: { tokenCount: 1234 }, output: { tokenCount: 45 } },
    }));
    expect(parsed?.tokenUsage).toEqual({ input: 1234, freshInput: 1234, output: 45, model: 'selected', status: 'complete' });
  });

  it('retains aggregate-only residuals as unknown rather than charging them to the reported model', () => {
    const parsed = parseCopilotUsageFile(JSON.stringify({
      modelMetrics: { a: { usage: { inputTokens: 10, outputTokens: 2, cacheReadTokens: 3 } } },
      tokenDetails: { input: { tokenCount: 100 }, cache_read: { tokenCount: 7 }, output: { tokenCount: 9 } },
    }));
    expect(parsed?.tokenUsage.byModel).toEqual({
      a: { input: 10, cachedInput: 3, output: 2 },
      unknown: { input: 97, cachedInput: 4, output: 7 },
    });
  });

  it('distinguishes explicit zero from missing/unsafe counters and clamps impossible cache subsets', () => {
    const parse = (usage: object) => parseCopilotUsageFile(JSON.stringify({ modelMetrics: { m: { usage } } }))?.tokenUsage;
    expect(parse({ inputTokens: 0, outputTokens: 0 })).toMatchObject({ input: 0, output: 0, status: 'complete' });
    expect(parse({ inputTokens: -1, outputTokens: 0 })).toMatchObject({ input: 0, output: 0, status: 'partial' });
    expect(parse({ inputTokens: 2 ** 54 })).toBeUndefined();
    expect(parse({ inputTokens: 5, cacheReadTokens: 4, cacheWriteTokens: 3, outputTokens: 2 })).toMatchObject({
      input: 5, cachedInput: 4, cacheWriteInput: 1, output: 2, status: 'partial',
      byModel: { m: { input: 5, cachedInput: 4, cacheWriteInput: 1, output: 2 } },
    });
  });
});

describe('parseCopilotJsonl', () => {
  it('deduplicates assistant.message_delta + assistant.message for the same messageId, extracts tool.execution_* calls, and reads session.usage_checkpoint fallback', () => {
    const parsed = parseCopilotJsonl(REAL_COPILOT_MULTI_TURN_JSONL);
    expect(parsed.isJsonl).toBe(true);
    // Must NOT be "aamfaamf"
    expect(parsed.textContent).toBe('aamf');
    expect(parsed.model).toBe('gpt-6.1-sol');
    expect(parsed.premiumRequests).toBe(1);
    expect(parsed.toolCalls).toEqual([
      { name: 'view', status: 'called', toolCallId: 'call_1' },
      { name: 'view', status: 'completed', toolCallId: 'call_1' },
    ]);
    expect(parsed.tokenUsage).toEqual({
      input: 10254,
      output: 44,
      byModel: { 'gpt-6.1-sol': { input: 10254, output: 44, cachedInput: 10166, cacheWriteInput: 85 } },
      cachedInput: 10166,
      cacheWriteInput: 85,
      model: 'gpt-6.1-sol',
      status: 'partial',
    });
  });

  it('counts unique provider calls even when the stream replays overlapping breaks, checkpoints and messages', () => {
    const a = { model_call_id: 'a', model: 'small', prompt_tokens: 51677, cache_read: 44872 };
    const b = { model_call_id: 'b', request_id: 'r2', model: 'large', prompt_tokens: 52869, cache_read: 50672 };
    const events = [
      { type: 'prompt_cache_break', data: { beforeRequest: a, afterRequest: b } },
      { type: 'session.usage_checkpoint', data: { promptCacheBreakState: [{ models: { large: b } }] } },
      { type: 'assistant.message', data: { apiCallId: 'b', messageId: 'b1', model: 'large', outputTokens: 8 } },
      { type: 'assistant.usage', data: { requestId: 'r2', model: 'large', inputTokens: 52869, outputTokens: 8 } },
    ];
    const parse = (more: object[]) => parseCopilotJsonl([...events, ...events, ...more].map(e => JSON.stringify(e)).join('\n')).tokenUsage;
    expect(parse([])).toMatchObject({
      input: 104546, cachedInput: 95544, output: 8, status: 'partial',
      byModel: { small: { input: 51677, cachedInput: 44872, output: 0 }, large: { input: 52869, cachedInput: 50672, output: 8 } },
    });
    expect(parse([{ type: 'result', usage: { outputTokens: 18 }, data: { usage: {} } }])).toMatchObject({
      input: 104546, cachedInput: 95544, output: 18, status: 'partial', byModel: { unknown: { input: 0, output: 10 } },
    });
    expect(parse([{ type: 'result', usage: { inputTokens: 110000 } }])).toMatchObject({
      input: 110000, cachedInput: 95544, output: 8, status: 'partial',
    });
  });

  it('does not add anonymous snapshots or unattributed output on top of identified usage', () => {
    const events = [
      { type: 'assistant.usage', data: { apiCallId: 'abc', model: 'm', inputTokens: 23, outputTokens: 7 } },
      { type: 'assistant.message', data: { messageId: 'msg', outputTokens: 7 } },
      { type: 'session.usage_checkpoint', data: { promptCacheBreakState: [{ models: { m: { prompt_tokens: 23 } } }] } },
    ];
    expect(parseCopilotJsonl([...events, ...events].map(e => JSON.stringify(e)).join('\n')).tokenUsage).toEqual({
      input: 23, output: 7, model: 'm', status: 'partial', byModel: { m: { input: 23, output: 7 } },
    });
  });

  it('keeps contradictory terminal envelopes independent rather than overwriting the larger count', () => {
    const parsed = parseCopilotJsonl('{"type":"result","usage":{"input":80,"output":5},"data":{"usage":{"input":20,"output":5}}}');
    expect(parsed.tokenUsage).toMatchObject({ input: 80, output: 5, status: 'partial' });
    expect(parsed.resultSummary?.tokenUsage).toEqual(parsed.tokenUsage);
  });

  it('adds distinct metered calls without API IDs but does not add replayed events', () => {
    const usage = (inputTokens: number, outputTokens: number) => ({ type: 'assistant.usage', data: { model: 'a', inputTokens, outputTokens } });
    const events = [usage(100, 10), { ...usage(20, 2), id: 'event-2' }, { ...usage(20, 2), id: 'event-2' }];
    expect(parseCopilotJsonl(events.map(e => JSON.stringify(e)).join('\n')).tokenUsage)
      .toMatchObject({ input: 120, output: 12, status: 'partial' });
  });

  it('sums disjoint conversations but not repeated last-call snapshots from one conversation', () => {
    const checkpoint = { type: 'session.usage_checkpoint', data: { promptCacheBreakState: [
      { conversation: 'main', models: { m: { prompt_tokens: 60 } } },
      { conversation: 'worker', models: { m: { cache_read: 40 } } },
    ] } };
    expect(parseCopilotJsonl([checkpoint, checkpoint].map(e => JSON.stringify(e)).join('\n')).tokenUsage)
      .toMatchObject({ input: 100, cachedInput: 40, output: 0, status: 'partial' });
  });

  it('adds confirmed new calls after a cumulative checkpoint without replaying covered calls or repeated checkpoints', () => {
    const checkpoint = { type: 'session.usage_checkpoint', data: {
      usageAccountingWatermarks: { s: 7 }, modelMetrics: { a: { usage: { inputTokens: 100, outputTokens: 10 } } },
    } };
    const event = (id: string, sequence: number) => ({ type: 'assistant.usage', data: {
      model: 'a', apiCallId: id, accounting: { sourceSessionId: 's', usageId: id, sequence }, inputTokens: 20, outputTokens: 2,
    } });
    const events = [checkpoint, event('old', 6), event('new', 8), checkpoint, event('new', 8), event('other', 9)];
    expect(parseCopilotJsonl(events.map(e => JSON.stringify(e)).join('\n')).tokenUsage)
      .toMatchObject({ input: 140, output: 14, status: 'partial', byModel: { a: { input: 140, output: 14 } } });
  });

  it('joins alias-only final events and enriches a matching complete shutdown with the observed split', () => {
    const events = [
      { type: 'assistant.usage', data: { model: 'a', apiCallId: 'api', inputTokens: 100, outputTokens: 10 } },
      { type: 'assistant.usage', data: { model: 'a', requestId: 'req', inputTokens: 100, outputTokens: 10 } },
      { type: 'assistant.message', data: { apiCallId: 'api', requestId: 'req', content: 'ok' } },
      { type: 'session.shutdown', data: { tokenDetails: { input: { tokenCount: 100 }, output: { tokenCount: 10 } } } },
    ];
    expect(parseCopilotJsonl(events.map(e => JSON.stringify(e)).join('\n')).tokenUsage)
      .toMatchObject({ input: 100, output: 10, status: 'complete', byModel: { a: { input: 100, output: 10 } } });
  });

  it('deduplicates late-linked aliases in the post-checkpoint delta, including links back across its boundary', () => {
    const checkpoint = { type: 'session.usage_checkpoint', data: { modelMetrics: { a: { usage: { inputTokens: 100, outputTokens: 10 } } } } };
    const usage = (id: Record<string, string>) => ({ type: 'assistant.usage', data: { model: 'a', ...id, inputTokens: 20, outputTokens: 2 } });
    const link = { type: 'assistant.message', data: { apiCallId: 'api', requestId: 'req' } };
    for (const { events, input, output } of [
      { events: [checkpoint, usage({ apiCallId: 'api' }), usage({ requestId: 'req' }), link], input: 120, output: 12 },
      { events: [usage({ apiCallId: 'api' }), checkpoint, usage({ requestId: 'req' }), link], input: 100, output: 10 },
    ]) {
      expect(parseCopilotJsonl(events.map(e => JSON.stringify(e)).join('\n')).tokenUsage)
        .toMatchObject({ input, output, status: 'partial', byModel: { a: { input, output } } });
    }
  });

  it('preserves streamed delta text when no final assistant.message is emitted (e.g. interrupted run)', () => {
    const jsonl = [
      JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'm1', deltaContent: 'partial ' } }),
      JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'm1', deltaContent: 'reply' } }),
      JSON.stringify({ type: 'session.error', data: { errorType: 'rate_limit', statusCode: 429, message: 'Too many requests' } }),
    ].join('\n');

    const parsed = parseCopilotJsonl(jsonl);
    expect(parsed.textContent).toBe('partial reply');
    expect(parsed.errorEvents).toHaveLength(1);
    expect(parsed.sessionErrors).toEqual([
      expect.objectContaining({
        eventType: 'session.error',
        errorType: 'rate_limit',
        statusCode: 429,
        message: 'Too many requests',
      }),
    ]);
  });

  it('still supports legacy assistant.tool_call and assistant.tool_call_result events', () => {
    const jsonl = [
      JSON.stringify({ type: 'assistant.tool_call', data: { toolName: 'read_file' } }),
      JSON.stringify({ type: 'assistant.tool_call_result', data: { toolName: 'read_file', status: 'ok' } }),
    ].join('\n');

    const parsed = parseCopilotJsonl(jsonl);
    expect(parsed.toolCalls).toEqual([
      { name: 'read_file', status: 'called' },
      { name: 'read_file', status: 'ok' },
    ]);
  });
});
