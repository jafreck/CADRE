import { describe, it, expect } from 'vitest';
import {
  parseAntigravityJsonEnvelope,
  parseAntigravityStreamJson,
} from '../../../src/runtime/backend/antigravity-json.js';

describe('parseAntigravityJsonEnvelope', () => {
  it('returns null for empty, non-JSON, or unrelated JSON output', () => {
    expect(parseAntigravityJsonEnvelope('')).toBeNull();
    expect(parseAntigravityJsonEnvelope('plain text output')).toBeNull();
    expect(parseAntigravityJsonEnvelope('{"foo":"bar"}')).toBeNull();
  });

  it('parses a live agy 1.6.3 SUCCESS JSON envelope with usage', () => {
    const stdout = JSON.stringify({
      conversation_id: '97f51dc4-8906-494a-8654-e3295b017ece',
      status: 'SUCCESS',
      response: 'OK\n',
      duration_seconds: 1.451404,
      num_turns: 1,
      usage: {
        input_tokens: 12286,
        output_tokens: 13,
        thinking_tokens: 11,
        cache_read_tokens: 0,
        total_tokens: 12299,
      },
    });

    const parsed = parseAntigravityJsonEnvelope(stdout, 'gemini-helium-low');
    expect(parsed).toEqual({
      terminal: { status: 'complete', content: 'OK\n' },
      conversationId: '97f51dc4-8906-494a-8654-e3295b017ece',
      status: 'SUCCESS',
      response: 'OK\n',
      durationSeconds: 1.451404,
      numTurns: 1,
      isError: false,
      model: 'gemini-helium-low',
      tokenUsage: {
        input: 12286,
        freshInput: 12286,
        output: 13,
        cachedInput: 0,
        reasoning: 11,
        model: 'gemini-helium-low',
        status: 'complete',
      },
    });
  });

  it('adds cache_read_tokens to uncached input_tokens (matching agy 1.6.3 accounting)', () => {
    const stdout = JSON.stringify({
      conversation_id: 'e8078ed0-6faa-4669-8cd7-644da545e1cc',
      status: 'SUCCESS',
      response: '@cadre-dev/cadre\n',
      usage: {
        input_tokens: 14684,
        output_tokens: 142,
        thinking_tokens: 85,
        cache_read_tokens: 9347,
        total_tokens: 14826,
      },
    });

    const parsed = parseAntigravityJsonEnvelope(stdout, 'gemini-helium-low');
    expect(parsed?.tokenUsage).toEqual({
      input: 24031,
      freshInput: 14684,
      output: 142,
      cachedInput: 9347,
      reasoning: 85,
      model: 'gemini-helium-low',
      status: 'complete',
    });
  });

  it('parses a live agy 1.6.3 ERROR envelope with finished_reason', () => {
    const failed = parseAntigravityJsonEnvelope(JSON.stringify({
      conversation_id: '',
      status: 'ERROR',
      response: '',
      error: 'invalid model selection: nonexistent-model-xyz',
      duration_seconds: 0,
      num_turns: 0,
      usage: { input_tokens: 0, output_tokens: 0, thinking_tokens: 0, cache_read_tokens: 0, total_tokens: 0 },
      finished_reason: 'error',
    }));
    expect(failed?.isError).toBe(true);
    expect(failed?.finishedReason).toBe('error');
    expect(failed?.terminal).toEqual({ status: 'error' });
    expect(failed?.errorMessage).toBe('invalid model selection: nonexistent-model-xyz');
  });
});

describe('parseAntigravityStreamJson', () => {
  it('returns isStreamJson: false for plain text output', () => {
    const parsed = parseAntigravityStreamJson('not json at all');
    expect(parsed.isStreamJson).toBe(false);
    expect(parsed.terminal).toEqual({ status: 'incomplete' });
    expect(parsed.textContent).toBe('not json at all');
  });

  it('parses live agy 1.6.3 init, step_update (tool + agent_response), and result events', () => {
    const stream = [
      JSON.stringify({
        event: 'init',
        conversation_id: 'e8078ed0-6faa-4669-8cd7-644da545e1cc',
        init: { model: 'gemini-helium-low', cwd: '/repo', tools: ['read_file'], permission_mode: 'always-proceed' },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: { conversation_id: 'e8078ed0-6faa-4669-8cd7-644da545e1cc', step_index: 0, state: 'DONE', step_type: 'user_input' },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: {
          conversation_id: 'e8078ed0-6faa-4669-8cd7-644da545e1cc',
          step_index: 2,
          state: 'ACTIVE',
          step_type: 'tool',
          tool_name: 'read_file',
          tool_info: { name: 'read_file', parameters: { Path: '/repo/package.json' } },
        },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: {
          conversation_id: 'e8078ed0-6faa-4669-8cd7-644da545e1cc',
          step_index: 2,
          state: 'DONE',
          step_type: 'tool',
          duration_seconds: 0.141,
          tool_info: { name: 'read_file', parameters: { Path: '/repo/package.json' }, output: '74 lines' },
        },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: { conversation_id: 'e8078ed0-6faa-4669-8cd7-644da545e1cc', step_index: 3, state: 'ACTIVE', step_type: 'agent_response', text_delta: '@cadre-dev/cadre' },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: { conversation_id: 'e8078ed0-6faa-4669-8cd7-644da545e1cc', step_index: 3, state: 'DONE', step_type: 'agent_response', text_delta: '\n' },
      }),
      JSON.stringify({
        event: 'result',
        result: {
          conversation_id: 'e8078ed0-6faa-4669-8cd7-644da545e1cc',
          status: 'SUCCESS',
          response: '@cadre-dev/cadre\n',
          duration_seconds: 3.267,
          num_turns: 1,
          usage: { input_tokens: 14684, output_tokens: 142, thinking_tokens: 85, cache_read_tokens: 9347, total_tokens: 14826 },
        },
      }),
    ].join('\n');

    const parsed = parseAntigravityStreamJson(stream, 'fallback-model');
    expect(parsed.isStreamJson).toBe(true);
    expect(parsed.conversationId).toBe('e8078ed0-6faa-4669-8cd7-644da545e1cc');
    expect(parsed.observedModel).toBe('gemini-helium-low');
    expect(parsed.permissionMode).toBe('always-proceed');
    expect(parsed.textContent).toBe('@cadre-dev/cadre\n');
    expect(parsed.toolCalls).toEqual([{ name: 'read_file', status: 'completed', toolCallId: 'step-2' }]);
    expect(parsed.terminal).toEqual({ status: 'complete', content: '@cadre-dev/cadre\n' });
    expect(parsed.tokenUsage).toEqual({
      input: 24031,
      freshInput: 14684,
      output: 142,
      cachedInput: 9347,
      reasoning: 85,
      model: 'gemini-helium-low',
      status: 'complete',
    });
  });

  it('parses a live agy 1.6.3 stream-json error result event', () => {
    const stream = JSON.stringify({
      event: 'result',
      result: {
        conversation_id: '',
        status: 'ERROR',
        response: '',
        error: 'rate limit exceeded',
        finished_reason: 'error',
      },
    });

    const parsed = parseAntigravityStreamJson(stream);
    expect(parsed.isStreamJson).toBe(true);
    expect(parsed.terminal).toEqual({ status: 'error' });
    expect(parsed.errorEvents).toEqual(['rate limit exceeded']);
    expect(parsed.errorMessage).toBe('rate limit exceeded');
  });

  it('marks stream without result event as incomplete', () => {
    const stream = JSON.stringify({
      event: 'step_update',
      step_update: { step_index: 1, state: 'ACTIVE', step_type: 'agent_response', text_delta: 'still going' },
    });
    const parsed = parseAntigravityStreamJson(stream);
    expect(parsed.textContent).toBe('still going');
    expect(parsed.terminal).toEqual({ status: 'incomplete' });
    expect(parsed.errorMessage).toContain('without a result event');
  });

  it('returns only the final agent_response step when result.response concatenates multiple steps', () => {
    const finalJson = '{"status":"pass","summary":"scaffold ready"}';
    const stream = [
      JSON.stringify({ event: 'init', conversation_id: 'e31a4745', init: { model: 'gemini-helium-high' } }),
      JSON.stringify({
        event: 'step_update',
        step_update: {
          step_index: 26,
          state: 'ACTIVE',
          step_type: 'agent_response',
          text_delta: "I've created the Cargo workspace scaffold with all 13 crates...",
        },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: {
          step_index: 28,
          state: 'ACTIVE',
          step_type: 'agent_response',
          text_delta: 'Waiting for `cargo +nightly test` and the `target/debug/celeborn-worker` binary check to finish.\n',
        },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: {
          step_index: 32,
          state: 'ACTIVE',
          step_type: 'agent_response',
          text_delta: '{"status":"pass",',
        },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: {
          step_index: 32,
          state: 'DONE',
          step_type: 'agent_response',
          text_delta: '"summary":"scaffold ready"}',
        },
      }),
      JSON.stringify({
        event: 'result',
        result: {
          conversation_id: 'e31a4745',
          status: 'SUCCESS',
          response:
            "I've created the Cargo workspace scaffold with all 13 crates...\n"
            + 'Waiting for `cargo +nightly test` and the `target/debug/celeborn-worker` binary check to finish.\n'
            + finalJson,
        },
      }),
    ].join('\n');

    const parsed = parseAntigravityStreamJson(stream);
    expect(parsed.textContent).toBe(finalJson);
    expect(parsed.terminal).toEqual({ status: 'complete', content: finalJson });
    expect(JSON.parse(parsed.textContent)).toEqual({ status: 'pass', summary: 'scaffold ready' });
  });

  it('returns only the final agent_response step when result.response is omitted', () => {
    const finalJson = '{"status":"pass","summary":"done"}';
    const stream = [
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 0, state: 'DONE', step_type: 'agent_response', text_delta: 'Starting build.\n' },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 4, state: 'DONE', step_type: 'agent_response', text_delta: 'Waiting for checks.\n' },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 8, state: 'ACTIVE', step_type: 'agent_response', text_delta: '{"status":"pass",' },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 8, state: 'DONE', step_type: 'agent_response', text_delta: '"summary":"done"}' },
      }),
      JSON.stringify({
        event: 'result',
        result: { conversation_id: 'conv-multi', status: 'SUCCESS' },
      }),
    ].join('\n');

    const parsed = parseAntigravityStreamJson(stream);
    expect(parsed.textContent).toBe(finalJson);
    expect(parsed.terminal).toEqual({ status: 'complete', content: finalJson });
  });

  it('returns only the final step on exact (no-separator) concatenation and ignores trailing whitespace-only steps', () => {
    const finalJson = '{"ok":true}';
    const stream = [
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 2, state: 'DONE', step_type: 'agent_response', text_delta: 'Progress...' },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 5, state: 'DONE', step_type: 'agent_response', text_delta: finalJson },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 6, state: 'DONE', step_type: 'agent_response', text_delta: '\n' },
      }),
      JSON.stringify({
        event: 'result',
        result: { conversation_id: 'conv-exact', status: 'SUCCESS', response: `Progress...${finalJson}\n` },
      }),
    ].join('\n');

    const parsed = parseAntigravityStreamJson(stream);
    expect(parsed.textContent).toBe(finalJson);
    expect(parsed.terminal).toEqual({ status: 'complete', content: finalJson });
  });

  it('preserves result.response when it is not a concatenation of the streamed agent_response steps', () => {
    const stream = [
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 1, state: 'DONE', step_type: 'agent_response', text_delta: 'Working...' },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 3, state: 'DONE', step_type: 'agent_response', text_delta: 'Still working...' },
      }),
      JSON.stringify({
        event: 'result',
        result: { conversation_id: 'conv-diverge', status: 'SUCCESS', response: '{"final":"from-result"}' },
      }),
    ].join('\n');

    const parsed = parseAntigravityStreamJson(stream);
    expect(parsed.textContent).toBe('{"final":"from-result"}');
    expect(parsed.terminal).toEqual({ status: 'complete', content: '{"final":"from-result"}' });
  });

  it('preserves result.response when extra content appears beyond the streamed steps', () => {
    const stream = [
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 1, state: 'DONE', step_type: 'agent_response', text_delta: 'Step 1' },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 2, state: 'DONE', step_type: 'agent_response', text_delta: 'Step 2' },
      }),
      JSON.stringify({
        event: 'result',
        result: { conversation_id: 'conv-extra', status: 'SUCCESS', response: 'Step 1\nStep 2\nStep 3' },
      }),
    ].join('\n');

    const parsed = parseAntigravityStreamJson(stream);
    expect(parsed.textContent).toBe('Step 1\nStep 2\nStep 3');
  });

  it('picks the highest step_index when agent_response events arrive out of order', () => {
    const finalJson = '{"step":10}';
    const stream = [
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 10, state: 'ACTIVE', step_type: 'agent_response', text_delta: finalJson },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: { step_index: 2, state: 'DONE', step_type: 'agent_response', text_delta: 'Earlier progress' },
      }),
      JSON.stringify({
        event: 'result',
        result: { conversation_id: 'conv-ooo', status: 'SUCCESS' },
      }),
    ].join('\n');

    const parsed = parseAntigravityStreamJson(stream);
    expect(parsed.textContent).toBe(finalJson);
  });

  it('falls back to flat concatenation when agent_response deltas lack step_index', () => {
    const stream = [
      JSON.stringify({
        event: 'step_update',
        step_update: { state: 'ACTIVE', step_type: 'agent_response', text_delta: '{"a":' },
      }),
      JSON.stringify({
        event: 'step_update',
        step_update: { state: 'DONE', step_type: 'agent_response', text_delta: '1}' },
      }),
      JSON.stringify({
        event: 'result',
        result: { conversation_id: 'conv-noindex', status: 'SUCCESS' },
      }),
    ].join('\n');

    const parsed = parseAntigravityStreamJson(stream);
    expect(parsed.textContent).toBe('{"a":1}');
  });
});
