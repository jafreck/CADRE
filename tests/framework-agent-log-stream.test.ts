import { afterAll, afterEach, describe, expect, it } from 'vitest';
import { readFile, rm, writeFile, mkdir } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { randomUUID } from 'node:crypto';
import {
  AgentLogStreamWriter,
  DEFAULT_AGENT_LOG_TAIL_CHARS,
  formatAgentOutputStream,
  readAgentLogMetaFiles,
  readAgentLogTail,
  type AgentLogMetadata,
} from '../packages/framework/src/runtime/logs/index.js';

const TEST_ROOT = resolve(import.meta.dirname, '.tmp-agent-log-stream-tests');
const createdDirs: string[] = [];

async function makeWorkDir(): Promise<string> {
  const dir = join(TEST_ROOT, randomUUID());
  await mkdir(dir, { recursive: true });
  createdDirs.push(dir);
  return dir;
}

afterEach(async () => {
  while (createdDirs.length > 0) {
    const dir = createdDirs.pop()!;
    await rm(dir, { recursive: true, force: true });
  }
});

afterAll(async () => {
  await rm(TEST_ROOT, { recursive: true, force: true });
});

describe('AgentLogStreamWriter', () => {
  it('sanitizes invocationId for log and meta filenames', () => {
    const writer = new AgentLogStreamWriter({
      logDir: '/some/dir',
      invocationId: '../stage3/task:12 attempt#2',
      meta: {
        stage: 'stage3',
        role: 'implementer',
        model: 'gpt-5',
        attempt: 1,
        startedAt: '2026-01-01T00:00:00.000Z',
      },
    });

    expect(writer.logFilename).toBe('_stage3_task_12_attempt_2.log');
    expect(writer.logPath).toBe('/some/dir/_stage3_task_12_attempt_2.log');
    expect(writer.metaPath).toBe('/some/dir/_stage3_task_12_attempt_2.meta.json');

    const dotOnly = new AgentLogStreamWriter({
      logDir: '/some/dir',
      invocationId: '...',
      meta: {
        stage: 'stage1',
        role: 'architect',
        model: 'gpt-5',
        attempt: 1,
        startedAt: '2026-01-01T00:00:00.000Z',
      },
    });
    expect(dotOnly.logFilename).toBe('invocation.log');
  });

  it('creates logDir and writes running metadata on start, streams stdout/stderr, and updates metadata on complete', async () => {
    const baseDir = await makeWorkDir();
    const logDir = join(baseDir, 'nested', 'agents');

    const writer = new AgentLogStreamWriter({
      logDir,
      invocationId: 'inv-live-01',
      meta: {
        generation: 2,
        stage: 'stage3',
        role: 'implementer',
        taskId: 'task-a',
        unitId: 'unit-1',
        model: 'claude-sonnet',
        attempt: 1,
        startedAt: '2026-01-01T10:00:00.000Z',
      },
    });

    await writer.start();

    const runningMeta = JSON.parse(await readFile(writer.metaPath, 'utf-8')) as AgentLogMetadata;
    expect(runningMeta).toEqual({
      id: 'inv-live-01',
      generation: 2,
      stage: 'stage3',
      role: 'implementer',
      taskId: 'task-a',
      unitId: 'unit-1',
      model: 'claude-sonnet',
      attempt: 1,
      status: 'running',
      startedAt: '2026-01-01T10:00:00.000Z',
      logFile: 'inv-live-01.log',
    });

    writer.append('', 'stdout');
    expect(writer.getChunkCount()).toBe(0);

    writer.append('line 1\n', 'stdout');
    writer.append('err 1\nerr 2\n', 'stderr');
    writer.append('partial ', 'stderr');
    writer.append('stderr end\n', 'stderr');
    writer.append('line 2\n', 'stdout');

    expect(writer.getChunkCount()).toBe(5);

    await writer.complete({
      status: 'ok',
      completedAt: '2026-01-01T10:01:00.000Z',
      durationMs: 60_000,
      inputTokens: 1200,
      cachedTokens: 800,
      outputTokens: 350,
      costUsd: 0.042,
    });

    const logContent = await readFile(writer.logPath, 'utf-8');
    expect(logContent).toBe(
      'line 1\n' +
      '[stderr] err 1\n' +
      '[stderr] err 2\n' +
      '[stderr] partial stderr end\n' +
      'line 2\n',
    );

    const finalMeta = JSON.parse(await readFile(writer.metaPath, 'utf-8')) as AgentLogMetadata;
    expect(finalMeta).toEqual({
      id: 'inv-live-01',
      generation: 2,
      stage: 'stage3',
      role: 'implementer',
      taskId: 'task-a',
      unitId: 'unit-1',
      model: 'claude-sonnet',
      attempt: 1,
      status: 'ok',
      startedAt: '2026-01-01T10:00:00.000Z',
      completedAt: '2026-01-01T10:01:00.000Z',
      durationMs: 60_000,
      inputTokens: 1200,
      cachedTokens: 800,
      outputTokens: 350,
      costUsd: 0.042,
      logFile: 'inv-live-01.log',
    });
  });

  it('writes fallback output on complete when zero chunks were streamed, and skips fallback when chunks were streamed', async () => {
    const logDir = await makeWorkDir();

    const fallbackWriter = new AgentLogStreamWriter({
      logDir,
      invocationId: 'inv-fallback',
      meta: {
        stage: 'stage1',
        role: 'architect',
        model: 'gpt-5',
        attempt: 1,
        startedAt: '2026-01-01T11:00:00.000Z',
      },
    });
    await fallbackWriter.start();
    expect(fallbackWriter.getChunkCount()).toBe(0);

    await fallbackWriter.complete({
      status: 'failed',
      completedAt: '2026-01-01T11:00:05.000Z',
      durationMs: 5000,
      error: 'CLI exited with code 1',
      fallbackStdout: 'buffered stdout\n',
      fallbackStderr: 'buffered err 1\nbuffered err 2\n',
    });

    expect(fallbackWriter.getChunkCount()).toBe(2);
    expect(await readFile(fallbackWriter.logPath, 'utf-8')).toBe(
      'buffered stdout\n[stderr] buffered err 1\n[stderr] buffered err 2\n',
    );
    const meta = JSON.parse(await readFile(fallbackWriter.metaPath, 'utf-8')) as AgentLogMetadata;
    expect(meta.status).toBe('failed');
    expect(meta.error).toBe('CLI exited with code 1');

    // Second writer that already streamed live chunks must NOT duplicate fallback output
    const liveWriter = new AgentLogStreamWriter({
      logDir,
      invocationId: 'inv-no-dup',
      meta: {
        stage: 'stage1',
        role: 'architect',
        model: 'gpt-5',
        attempt: 2,
        startedAt: '2026-01-01T11:01:00.000Z',
      },
    });
    await liveWriter.start();
    liveWriter.append('already streamed\n', 'stdout');

    await liveWriter.complete({
      status: 'cancelled',
      fallbackStdout: 'should not be appended\n',
      fallbackStderr: 'should not be appended\n',
    });

    expect(liveWriter.getChunkCount()).toBe(1);
    expect(await readFile(liveWriter.logPath, 'utf-8')).toBe('already streamed\n');
    const liveMeta = JSON.parse(await readFile(liveWriter.metaPath, 'utf-8')) as AgentLogMetadata;
    expect(liveMeta.status).toBe('cancelled');
  });

  it('is best-effort and never throws when logDir is unwritable (e.g. path is an existing file)', async () => {
    const baseDir = await makeWorkDir();
    const blockingFile = join(baseDir, 'not-a-directory');
    await writeFile(blockingFile, 'blocker', 'utf-8');

    const writer = new AgentLogStreamWriter({
      logDir: blockingFile,
      invocationId: 'inv-resilient',
      meta: {
        stage: 'stage3',
        role: 'auditor',
        model: 'gpt-5',
        attempt: 1,
        startedAt: '2026-01-01T12:00:00.000Z',
      },
    });

    await expect(writer.start()).resolves.toBeUndefined();
    expect(() => writer.append('stdout chunk\n', 'stdout')).not.toThrow();
    expect(() => writer.append('stderr chunk\n', 'stderr')).not.toThrow();
    await expect(writer.flush()).resolves.toBeUndefined();
    await expect(
      writer.complete({
        status: 'failed',
        error: 'simulated error',
      }),
    ).resolves.toBeUndefined();
  });

  it('inserts newline separator when switching between stdout and stderr mid-line (live and fallback)', async () => {
    const logDir = await makeWorkDir();

    const liveWriter = new AgentLogStreamWriter({
      logDir,
      invocationId: 'inv-stream-switch',
      meta: {
        stage: 'stage3',
        role: 'implementer',
        model: 'gpt-5',
        attempt: 1,
        startedAt: '2026-01-01T13:00:00.000Z',
      },
    });
    await liveWriter.start();

    const msg1 = JSON.stringify({ type: 'assistant.message', data: { messageId: 'm1', content: 'First message' } });
    const msg2 = JSON.stringify({ type: 'assistant.message', data: { messageId: 'm2', content: 'Second message' } });

    // Intentionally omit trailing newlines before switching streams
    liveWriter.append(msg1, 'stdout');
    liveWriter.append('mid-line warning', 'stderr');
    liveWriter.append(' continued', 'stderr');
    liveWriter.append(msg2, 'stdout');

    await liveWriter.complete({ status: 'ok' });

    const liveRaw = await readFile(liveWriter.logPath, 'utf-8');
    expect(liveRaw).toBe(`${msg1}\n[stderr] mid-line warning continued\n${msg2}`);
    expect(formatAgentOutputStream(liveRaw)).toBe(
      ['First message', '[stderr] mid-line warning continued', 'Second message'].join('\n'),
    );

    // Also verify fallbackStdout without trailing newline followed by fallbackStderr
    const fallbackWriter = new AgentLogStreamWriter({
      logDir,
      invocationId: 'inv-fallback-switch',
      meta: {
        stage: 'stage3',
        role: 'implementer',
        model: 'gpt-5',
        attempt: 1,
        startedAt: '2026-01-01T13:01:00.000Z',
      },
    });
    await fallbackWriter.start();
    await fallbackWriter.complete({
      status: 'failed',
      fallbackStdout: msg1,
      fallbackStderr: 'stderr without preceding newline',
    });

    const fallbackRaw = await readFile(fallbackWriter.logPath, 'utf-8');
    expect(fallbackRaw).toBe(`${msg1}\n[stderr] stderr without preceding newline`);
    expect(formatAgentOutputStream(fallbackRaw)).toBe(
      ['First message', '[stderr] stderr without preceding newline'].join('\n'),
    );
  });
});

describe('formatAgentOutputStream', () => {
  it('returns empty string for empty or whitespace input', () => {
    expect(formatAgentOutputStream('')).toBe('');
    expect(formatAgentOutputStream('   \n\t\r\n  ')).toBe('');
  });

  it('deduplicates Copilot assistant.message_delta and canonical assistant.message by messageId', () => {
    const jsonl = [
      JSON.stringify({ type: 'session.start', data: { sessionId: 's1' } }),
      JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'm1', deltaContent: 'Reading ' } }),
      JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'm1', deltaContent: 'file now.' } }),
      JSON.stringify({
        type: 'tool.execution_start',
        data: { toolCallId: 'tc1', toolName: 'view', arguments: { path: 'src/index.ts' } },
      }),
      JSON.stringify({
        type: 'tool.execution_complete',
        data: { toolCallId: 'tc1', success: true },
      }),
      JSON.stringify({ type: 'assistant.message', data: { messageId: 'm1', content: 'Reading file now.' } }),
      JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'm2', deltaContent: 'Still streaming...' } }),
      JSON.stringify({ type: 'result', exitCode: 0, usage: { inputTokens: 10, outputTokens: 5 } }),
    ].join('\n');

    expect(formatAgentOutputStream(jsonl)).toBe(
      [
        'Reading file now.',
        '[tool → view] src/index.ts',
        '[tool ✓ view]',
        'Still streaming...',
      ].join('\n'),
    );
  });

  it('deduplicates anonymous deltas when superseded by canonical assistant.message', () => {
    const jsonl = [
      JSON.stringify({ type: 'assistant.message_delta', data: { deltaContent: 'Hel' } }),
      JSON.stringify({ type: 'assistant.message_delta', data: { deltaContent: 'lo' } }),
      JSON.stringify({ type: 'assistant.message', data: { content: 'Hello' } }),
    ].join('\n');

    expect(formatAgentOutputStream(jsonl)).toBe('Hello');
  });

  it('formats tool call argument summaries, truncation, failures, and session/error events', () => {
    const longCmd = 'echo ' + 'x'.repeat(130);
    const jsonl = [
      JSON.stringify({
        type: 'tool.execution_start',
        data: { toolCallId: 'tc-long', toolName: 'bash', arguments: { command: longCmd } },
      }),
      JSON.stringify({
        type: 'tool.execution_complete',
        data: { toolCallId: 'tc-long', toolName: 'bash', success: false, error: 'exit code 127' },
      }),
      JSON.stringify({
        type: 'tool.execution_complete',
        data: { toolName: 'edit', success: false, error: { message: 'old_str not found' } },
      }),
      JSON.stringify({ type: 'session.error', data: { message: 'rate limit exceeded' } }),
      JSON.stringify({ type: 'error', message: 'unexpected EOF' }),
    ].join('\n');

    const formatted = formatAgentOutputStream(jsonl);
    const lines = formatted.split('\n');
    expect(lines[0]).toBe(`[tool → bash] ${longCmd.slice(0, 99)}…`);
    expect(lines[1]).toBe('[tool ✕ bash]: exit code 127');
    expect(lines[2]).toBe('[tool ✕ edit]: old_str not found');
    expect(lines[3]).toBe('[error] rate limit exceeded');
    expect(lines[4]).toBe('[error] unexpected EOF');
  });

  it('formats Claude JSON envelopes, [stderr] lines, malformed JSON, and plain text', () => {
    const raw = [
      'Plain text line',
      '[stderr] Warning: retrying connection',
      '{"broken json line',
      JSON.stringify({ type: 'result', subtype: 'success', is_error: false, result: 'Claude final answer' }),
      JSON.stringify({ result: 'Envelope without type field' }),
      JSON.stringify({ type: 'result', is_error: true, error: 'Prompt rejected' }),
    ].join('\n');

    expect(formatAgentOutputStream(raw)).toBe(
      [
        'Plain text line',
        '[stderr] Warning: retrying connection',
        '{"broken json line',
        'Claude final answer',
        'Envelope without type field',
        '[error] Prompt rejected',
      ].join('\n'),
    );
  });

  it('formats DeepSeek Harness JSONL without repeating the final answer', () => {
    const raw = [
      JSON.stringify({ type: 'session', sessionId: 's1', cwd: '/repo' }),
      JSON.stringify({ type: 'thinking', text: 'considering options' }),
      JSON.stringify({ type: 'text', text: 'working' }),
      JSON.stringify({ type: 'tool_call', callId: 'c1', tool: 'bash', input: { command: 'npm test' } }),
      JSON.stringify({ type: 'tool_result', callId: 'c1', status: 'completed', result: 'ok' }),
      JSON.stringify({ type: 'text', text: 'final answer' }),
      JSON.stringify({ type: 'final', sessionId: 's1', reason: { kind: 'completed' }, text: 'final answer' }),
    ].join('\n');

    expect(formatAgentOutputStream(raw)).toBe([
      '[thinking] considering options',
      'working',
      '[tool → bash] npm test',
      '[tool ✓ bash]',
      'final answer',
    ].join('\n'));
  });

  it('formats a failed DeepSeek Harness final event as an error', () => {
    const raw = JSON.stringify({
      type: 'final',
      reason: { kind: 'error', error: { code: 'MISSING_CREDENTIAL', message: 'no API key' } },
      text: '',
    });

    expect(formatAgentOutputStream(raw)).toBe('[error] no API key');
  });
});

describe('readAgentLogMetaFiles', () => {
  it('returns empty array when logDir does not exist', async () => {
    const baseDir = await makeWorkDir();
    await expect(readAgentLogMetaFiles(join(baseDir, 'missing'))).resolves.toEqual([]);
  });

  it('loads valid meta files sorted chronologically and skips corrupt/incomplete entries', async () => {
    const logDir = await makeWorkDir();

    const meta2: AgentLogMetadata = {
      id: 'inv-2',
      stage: 'stage3',
      role: 'implementer',
      model: 'gpt-5',
      attempt: 1,
      status: 'ok',
      startedAt: '2026-01-01T10:05:00.000Z',
      logFile: 'inv-2.log',
    };
    const meta1: AgentLogMetadata = {
      id: 'inv-1',
      stage: 'stage1',
      role: 'architect',
      model: 'gpt-5',
      attempt: 1,
      status: 'running',
      startedAt: '2026-01-01T10:00:00.000Z',
      logFile: 'subdir/inv-1.log',
    };

    await writeFile(join(logDir, 'inv-2.meta.json'), JSON.stringify(meta2), 'utf-8');
    await writeFile(join(logDir, 'inv-1.meta.json'), JSON.stringify(meta1), 'utf-8');
    await writeFile(join(logDir, 'corrupt.meta.json'), '{not-valid-json', 'utf-8');
    await writeFile(join(logDir, 'invalid.meta.json'), JSON.stringify({ id: 'x', status: 'bogus' }), 'utf-8');
    await writeFile(join(logDir, 'inv-1.log'), 'ignored by meta reader', 'utf-8');

    const entries = await readAgentLogMetaFiles(logDir);
    expect(entries).toHaveLength(2);
    expect(entries[0]).toEqual({
      meta: meta1,
      logPath: join(logDir, 'inv-1.log'),
    });
    expect(entries[1]).toEqual({
      meta: meta2,
      logPath: join(logDir, 'inv-2.log'),
    });
  });
});

describe('readAgentLogTail', () => {
  it('returns empty result for missing or empty files', async () => {
    const logDir = await makeWorkDir();
    expect(await readAgentLogTail(join(logDir, 'nope.log'))).toEqual({
      raw: '',
      formatted: '',
      truncated: false,
    });

    const emptyPath = join(logDir, 'empty.log');
    await writeFile(emptyPath, '', 'utf-8');
    expect(await readAgentLogTail(emptyPath)).toEqual({
      raw: '',
      formatted: '',
      truncated: false,
    });
  });

  it('reads full file without truncation when under maxChars', async () => {
    const logDir = await makeWorkDir();
    const logPath = join(logDir, 'short.log');
    const rawContent = [
      JSON.stringify({ type: 'assistant.message', data: { messageId: 'm1', content: 'Hello world' } }),
      '[stderr] minor notice',
    ].join('\n');
    await writeFile(logPath, rawContent, 'utf-8');

    const result = await readAgentLogTail(logPath, DEFAULT_AGENT_LOG_TAIL_CHARS);
    expect(result.truncated).toBe(false);
    expect(result.raw).toBe(rawContent);
    expect(result.formatted).toBe('Hello world\n[stderr] minor notice');
  });

  it('truncates large logs cleanly including multibyte UTF-8 boundaries', async () => {
    const logDir = await makeWorkDir();
    const logPath = join(logDir, 'large.log');

    const prefix = '✓🚀'.repeat(200) + '\n';
    const tailLine = JSON.stringify({
      type: 'assistant.message',
      data: { messageId: 'm-tail', content: 'Final status ✓' },
    });
    const full = prefix + tailLine;
    await writeFile(logPath, full, 'utf-8');

    const maxChars = tailLine.length;
    const result = await readAgentLogTail(logPath, maxChars);
    expect(result.truncated).toBe(true);
    expect(result.raw).toBe(tailLine);
    expect(result.formatted).toBe('Final status ✓');

    const zeroResult = await readAgentLogTail(logPath, 0);
    expect(zeroResult).toEqual({ raw: '', formatted: '', truncated: true });
  });

  it('strips lone leading UTF-16 low surrogate when slicing splits a surrogate pair and handles non-finite maxChars', async () => {
    const logDir = await makeWorkDir();
    const logPath = join(logDir, 'surrogate.log');
    // '🚀' is a UTF-16 surrogate pair (0xd83d, 0xde80); tail length 4 lands on 0xde80.
    const content = 'prefix 🚀abc';
    await writeFile(logPath, content, 'utf-8');

    const sliced = await readAgentLogTail(logPath, 4);
    expect(sliced.truncated).toBe(true);
    expect(sliced.raw).toBe('abc');
    expect(sliced.raw.charCodeAt(0)).not.toBeGreaterThanOrEqual(0xdc00);

    const nanResult = await readAgentLogTail(logPath, Number.NaN);
    expect(nanResult.truncated).toBe(false);
    expect(nanResult.raw).toBe(content);

    const infResult = await readAgentLogTail(logPath, Number.POSITIVE_INFINITY);
    expect(infResult.truncated).toBe(false);
    expect(infResult.raw).toBe(content);
  });
});
