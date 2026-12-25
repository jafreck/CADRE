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

  describe('multi-step agent_response handling', () => {
    function stepEvent(stepIndex: unknown, textDelta: string, state = 'DONE'): string {
      const step_update: Record<string, unknown> = { state, step_type: 'agent_response', text_delta: textDelta };
      if (stepIndex !== undefined) {
        step_update['step_index'] = stepIndex;
      }
      return JSON.stringify({ event: 'step_update', step_update });
    }

    function resultEvent(overrides: Record<string, unknown> = {}): string {
      return JSON.stringify({
        event: 'result',
        result: { conversation_id: 'conv-multi', status: 'SUCCESS', ...overrides },
      });
    }

    it('returns only the final agent_response step when result.response concatenates multiple steps', () => {
      const finalJson = '{"status":"pass","summary":"scaffold ready"}';
      const stream = [
        JSON.stringify({ event: 'init', conversation_id: 'e31a4745', init: { model: 'gemini-helium-high' } }),
        stepEvent(26, "I've created the Cargo workspace scaffold with all 13 crates...", 'ACTIVE'),
        stepEvent(28, 'Waiting for `cargo +nightly test` and the `target/debug/celeborn-worker` binary check to finish.\n', 'ACTIVE'),
        stepEvent(32, '{"status":"pass",', 'ACTIVE'),
        stepEvent(32, '"summary":"scaffold ready"}', 'DONE'),
        resultEvent({
          conversation_id: 'e31a4745',
          response:
            "I've created the Cargo workspace scaffold with all 13 crates...\n"
            + 'Waiting for `cargo +nightly test` and the `target/debug/celeborn-worker` binary check to finish.\n'
            + finalJson,
        }),
      ].join('\n');

      const parsed = parseAntigravityStreamJson(stream);
      expect(parsed.textContent).toBe(finalJson);
      expect(parsed.terminal).toEqual({ status: 'complete', content: finalJson });
    });

    it('returns only the final agent_response step when result.response is omitted', () => {
      const finalJson = '{"status":"pass","summary":"done"}';
      const stream = [
        stepEvent(0, 'Starting build.\n'),
        stepEvent(4, 'Waiting for checks.\n'),
        stepEvent(8, '{"status":"pass",', 'ACTIVE'),
        stepEvent(8, '"summary":"done"}', 'DONE'),
        resultEvent(),
      ].join('\n');

      const parsed = parseAntigravityStreamJson(stream);
      expect(parsed.textContent).toBe(finalJson);
      expect(parsed.terminal).toEqual({ status: 'complete', content: finalJson });
    });

    it('returns only the final step on exact (no-separator) concatenation', () => {
      const finalJson = '{"ok":true}';
      const stream = [
        stepEvent(2, 'Progress...'),
        stepEvent(5, finalJson),
        resultEvent({ response: `Progress...${finalJson}` }),
      ].join('\n');

      const parsed = parseAntigravityStreamJson(stream);
      expect(parsed.textContent).toBe(finalJson);
      expect(parsed.terminal).toEqual({ status: 'complete', content: finalJson });
    });

    it('ignores leading, intermediate, and trailing whitespace-only steps', () => {
      const finalJson = '{"ok":true}';
      const stream = [
        stepEvent(1, '  \n'),
        stepEvent(2, 'Progress...'),
        stepEvent(3, '\t\n'),
        stepEvent(5, finalJson),
        stepEvent(6, '\n'),
        resultEvent({ response: `  \nProgress...\t\n${finalJson}\n` }),
      ].join('\n');

      const parsed = parseAntigravityStreamJson(stream);
      expect(parsed.textContent).toBe(finalJson);
      expect(parsed.terminal).toEqual({ status: 'complete', content: finalJson });
    });

    it('handles CRLF/LF line-ending normalization and multi-whitespace separators', () => {
      const stream = [
        stepEvent(1, 'Line 1\r\nLine 2'),
        stepEvent(2, '{\r\n  "ok": true\r\n}'),
        resultEvent({ response: '\nLine 1\nLine 2\n\n  {\n  "ok": true\n}\r\n' }),
      ].join('\n');

      const parsed = parseAntigravityStreamJson(stream);
      expect(parsed.textContent).toBe('{\r\n  "ok": true\r\n}');
      expect(parsed.terminal).toEqual({ status: 'complete', content: '{\r\n  "ok": true\r\n}' });
    });

    it('preserves result.response when it already contains only the final step', () => {
      const finalJson = '{"final":"only"}';
      const stream = [
        stepEvent(1, 'Progress...'),
        stepEvent(3, finalJson),
        resultEvent({ response: finalJson }),
      ].join('\n');

      const parsed = parseAntigravityStreamJson(stream);
      expect(parsed.textContent).toBe(finalJson);
      expect(parsed.terminal).toEqual({ status: 'complete', content: finalJson });
    });

    it('preserves result.response when it diverges from streamed steps', () => {
      const cases = [
        { name: 'completely different text', response: '{"final":"from-result"}' },
        { name: 'extra trailing content', response: 'Step 1\nStep 2\nStep 3' },
        { name: 'extra leading prefix', response: 'Prefix\nStep 1\nStep 2' },
        { name: 'non-whitespace separator', response: 'Step 1\n---\nStep 2' },
        { name: 'missing first step', response: 'Step 2' },
        { name: 'explicit empty string', response: '' },
      ];

      for (const { response } of cases) {
        const stream = [
          stepEvent(1, 'Step 1'),
          stepEvent(2, 'Step 2'),
          resultEvent({ response }),
        ].join('\n');

        const parsed = parseAntigravityStreamJson(stream);
        expect(parsed.textContent).toBe(response);
        expect(parsed.terminal).toEqual({ status: 'complete', content: response });
      }
    });

    it('picks the highest step_index when deltas arrive out of order or interleaved', () => {
      const stream = [
        stepEvent(10, '{"step":', 'ACTIVE'),
        stepEvent(2, 'Earlier ', 'ACTIVE'),
        stepEvent(10, '10}', 'DONE'),
        stepEvent(2, 'progress', 'DONE'),
        resultEvent({ response: 'Earlier progress\n{"step":10}' }),
      ].join('\n');

      const parsed = parseAntigravityStreamJson(stream);
      expect(parsed.textContent).toBe('{"step":10}');
      expect(parsed.terminal).toEqual({ status: 'complete', content: '{"step":10}' });
    });

    it('still collapses steps when an unindexed agent_response delta is whitespace-only', () => {
      const finalJson = '{"ok":true}';
      const stream = [
        stepEvent(1, 'Progress...'),
        stepEvent(2, finalJson),
        stepEvent(undefined, '\n'),
        resultEvent({ response: `Progress...\n${finalJson}\n` }),
      ].join('\n');

      const parsed = parseAntigravityStreamJson(stream);
      expect(parsed.textContent).toBe(finalJson);
      expect(parsed.terminal).toEqual({ status: 'complete', content: finalJson });
    });

    it('falls back to flat concatenation when non-whitespace deltas have missing or invalid step_index', () => {
      for (const badIndex of [undefined, null, '2', 1.5, -1]) {
        const stream = [
          stepEvent(badIndex, '{"a":', 'ACTIVE'),
          stepEvent(badIndex, '1}', 'DONE'),
          resultEvent(),
        ].join('\n');

        const parsed = parseAntigravityStreamJson(stream);
        expect(parsed.textContent).toBe('{"a":1}');
        expect(parsed.terminal).toEqual({ status: 'complete', content: '{"a":1}' });
      }

      const mixed = [
        stepEvent(1, 'Progress...'),
        stepEvent(undefined, 'unindexed'),
        stepEvent(2, '{"ok":true}'),
        resultEvent(),
      ].join('\n');
      const parsedMixed = parseAntigravityStreamJson(mixed);
      expect(parsedMixed.textContent).toBe('Progress...unindexed{"ok":true}');
      expect(parsedMixed.terminal).toEqual({ status: 'complete', content: 'Progress...unindexed{"ok":true}' });
    });

    it('preserves all streamed steps on incomplete and error streams', () => {
      const incompleteStream = [
        stepEvent(1, 'Created files.\n'),
        stepEvent(2, 'Running tests...'),
      ].join('\n');
      const incomplete = parseAntigravityStreamJson(incompleteStream);
      expect(incomplete.textContent).toBe('Created files.\nRunning tests...');
      expect(incomplete.terminal).toEqual({ status: 'incomplete' });

      const errorStream = [
        stepEvent(1, 'Created files.\n'),
        stepEvent(2, 'Tests failed.'),
        resultEvent({ status: 'ERROR', error: 'command failed' }),
      ].join('\n');
      const errored = parseAntigravityStreamJson(errorStream);
      expect(errored.textContent).toBe('Created files.\nTests failed.');
      expect(errored.terminal).toEqual({ status: 'error' });
    });
  });
});
