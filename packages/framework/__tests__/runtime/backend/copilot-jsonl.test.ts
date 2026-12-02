import { describe, it, expect } from 'vitest';
import { parseCopilotJsonl, parseCopilotUsageFile } from '../../../src/runtime/backend/copilot-jsonl.js';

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
      output: 44,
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
      output: 50,
      cachedInput: 800,
      cacheWriteInput: 200,
      model: 'fallback-model',
      status: 'complete',
    });
  });

  it('returns null for malformed or empty JSON', () => {
    expect(parseCopilotUsageFile('{broken')).toBeNull();
    expect(parseCopilotUsageFile('{}')).toBeNull();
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
      cachedInput: 10166,
      cacheWriteInput: 85,
      model: 'gpt-6.1-sol',
      status: 'partial',
    });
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
