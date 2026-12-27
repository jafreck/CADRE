import { spawn } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';
import { get as httpGet } from 'node:http';
import { join } from 'node:path';

const mode = process.env['FAKE_CLI_MODE'] ?? 'claude';
const scenario = process.env['FAKE_CLI_SCENARIO'] ?? 'ok';
const argv = process.argv.slice(2);

function readStdinIfPiped() {
  if (process.stdin.isTTY) return '';
  try {
    return readFileSync(0, 'utf8');
  } catch {
    return '';
  }
}

function getFlagValue(flag) {
  const idx = argv.indexOf(flag);
  if (idx >= 0 && idx + 1 < argv.length) return argv[idx + 1];
  const prefix = `${flag}=`;
  const found = argv.find((a) => a.startsWith(prefix));
  return found ? found.slice(prefix.length) : undefined;
}

async function writeChunked(text) {
  // Split mid-line and mid-UTF-8-ish across multiple writes to exercise streaming line buffers.
  const buf = Buffer.from(text, 'utf8');
  const step = Math.max(7, Math.floor(buf.length / 5));
  for (let i = 0; i < buf.length; i += step) {
    process.stdout.write(buf.subarray(i, Math.min(buf.length, i + step)));
    await new Promise((r) => setTimeout(r, 4));
  }
}

function fetchHttp(url) {
  return new Promise((resolve, reject) => {
    const req = httpGet(url, (res) => {
      let body = '';
      res.setEncoding('utf8');
      res.on('data', (c) => { body += c; });
      res.on('end', () => resolve(body));
    });
    req.on('error', reject);
  });
}

async function main() {
  if (scenario === 'spawn-grandchild-hang') {
    const child = spawn(process.execPath, ['-e', 'setTimeout(() => {}, 60000)'], {
      stdio: 'ignore',
    });
    const pidFile = process.env['FAKE_PID_FILE'];
    if (pidFile && child.pid) {
      writeFileSync(pidFile, String(child.pid), 'utf8');
    }
    process.stdout.write('READY\n');
    await new Promise((r) => setTimeout(r, 60_000));
    return;
  }

  if (scenario === 'rate-limit-then-ok') {
    const counterFile = process.env['FAKE_COUNTER_FILE'];
    let count = 0;
    if (counterFile) {
      try {
        count = Number(readFileSync(counterFile, 'utf8').trim()) || 0;
      } catch {
        count = 0;
      }
      writeFileSync(counterFile, String(count + 1), 'utf8');
    }
    if (count === 0) {
      process.stderr.write('HTTP 429 Too Many Requests; Retry-After: 0.03s\n');
      process.exit(1);
    }
  }

  let extraText = '';
  if (scenario === 'mcp-http-probe') {
    const url = process.env['FAKE_MCP_URL'];
    if (!url) throw new Error('FAKE_MCP_URL missing');
    extraText = await fetchHttp(url);
  }

  const writeTarget = process.env['FAKE_WRITE_FILE'];
  if (writeTarget) {
    writeFileSync(writeTarget, process.env['FAKE_WRITE_CONTENT'] ?? 'edited-by-fake-agent\n', 'utf8');
  }

  const stdinText = readStdinIfPiped();

  if (mode === 'claude') {
    const prompt = stdinText || getFlagValue('-p') || '';
    const answer = extraText || `claude-ok:${prompt.trim().slice(0, 24)}🚀`;
    const lines = [
      JSON.stringify({ type: 'system', subtype: 'init', model: 'claude-sonnet-4-6' }),
      JSON.stringify({
        type: 'assistant',
        message: {
          model: 'claude-sonnet-4-6',
          content: [
            { type: 'thinking', thinking: 'planning response' },
            { type: 'tool_use', id: 'tu-1', name: 'Read', input: { file_path: 'README.md' } },
          ],
        },
      }),
      JSON.stringify({
        type: 'user',
        message: { content: [{ type: 'tool_result', tool_use_id: 'tu-1', is_error: false, content: 'ok' }] },
      }),
      JSON.stringify({
        type: 'assistant',
        message: { content: [{ type: 'text', text: answer }] },
      }),
      JSON.stringify({
        type: 'result',
        subtype: 'success',
        result: answer,
        model: 'claude-sonnet-4-6',
        total_cost_usd: 0.0123,
        usage: { input_tokens: 120, cache_read_input_tokens: 30, output_tokens: 45 },
      }),
    ].join('\n') + '\n';
    await writeChunked(lines);
    return;
  }

  if (mode === 'copilot') {
    const usageFile = getFlagValue('--usage-output-file');
    if (scenario === 'unsupported-usage-file' && usageFile) {
      process.stderr.write("error: unknown option '--usage-output-file'\n");
      process.exit(1);
    }
    if (usageFile) {
      writeFileSync(
        usageFile,
        JSON.stringify({
          currentModel: 'gpt-5',
          totalPremiumRequests: 2,
          modelMetrics: {
            'gpt-5': { usage: { inputTokens: 200, cachedInputTokens: 50, outputTokens: 40 } },
          },
        }),
        'utf8',
      );
    }
    const answer = extraText || 'copilot-ok';
    const lines = [
      JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'm1', deltaContent: answer.slice(0, 4) } }),
      JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'm1', deltaContent: answer.slice(4) } }),
      JSON.stringify({ type: 'assistant.message', data: { messageId: 'm1', content: answer, model: 'gpt-5' } }),
      JSON.stringify({ type: 'tool.execution_start', data: { toolCallId: 'c1', toolName: 'view', arguments: { path: 'a.ts' } } }),
      JSON.stringify({ type: 'tool.execution_complete', data: { toolCallId: 'c1', success: true } }),
      JSON.stringify({ type: 'result', exitCode: 0, usage: { inputTokens: 200, cachedInputTokens: 50, outputTokens: 40, premiumRequests: 2 } }),
    ].join('\n') + '\n';
    await writeChunked(lines);
    return;
  }

  if (mode === 'deepseek') {
    const patchPath = getFlagValue('--patch');
    let patchCount = 0;
    if (patchPath) {
      const parsed = JSON.parse(readFileSync(patchPath, 'utf8'));
      patchCount = Array.isArray(parsed) ? parsed.length : 0;
    }
    const answer = extraText || `dsh-ok:patch=${patchCount}:stdin=${stdinText.trim().slice(0, 12)}`;
    const lines = [
      JSON.stringify({ type: 'thinking', text: 'checking patch' }),
      JSON.stringify({ type: 'tool_call', callId: 'd1', tool: 'tool-fs', input: { path: 'index.ts' } }),
      JSON.stringify({ type: 'tool_result', callId: 'd1', status: 'ok' }),
      JSON.stringify({ type: 'status', phase: 'step_end', usage: { inputTokens: 90, outputTokens: 25, cacheReadTokens: 10, reasoningTokens: 5 } }),
      JSON.stringify({ type: 'final', text: answer, reason: { kind: 'completed' } }),
    ].join('\n') + '\n';
    await writeChunked(lines);
    return;
  }

  if (mode === 'antigravity') {
    const home = process.env['HOME'] || process.env['USERPROFILE'] || '';
    const hasHooks = Boolean(home && readFileSync(join(home, '.gemini/config/hooks.json'), 'utf8'));
    const hasMcp = Boolean(home && readFileSync(join(home, '.gemini/config/mcp_config.json'), 'utf8'));
    const hasToken = Boolean(home && readFileSync(join(home, '.gemini/antigravity-cli/antigravity-oauth-token-unified'), 'utf8'));
    const answer = extraText || `agy-ok:hooks=${hasHooks}:mcp=${hasMcp}:token=${hasToken}`;
    const lines = [
      JSON.stringify({ event: 'init', init: { model: 'gemini-3-pro' } }),
      JSON.stringify({ event: 'step_update', step_update: { step_index: 1, step_type: 'agent_response', state: 'DONE', text_delta: 'intermediate' } }),
      JSON.stringify({ event: 'step_update', step_update: { step_index: 2, step_type: 'tool', state: 'ACTIVE', tool_name: 'read_file' } }),
      JSON.stringify({ event: 'step_update', step_update: { step_index: 2, step_type: 'tool', state: 'DONE', tool_name: 'read_file' } }),
      JSON.stringify({ event: 'step_update', step_update: { step_index: 3, step_type: 'agent_response', state: 'DONE', text_delta: answer } }),
      JSON.stringify({
        event: 'result',
        result: {
          status: 'SUCCESS',
          response: `intermediate\n${answer}`,
          usage: { input_tokens: 150, cache_read_tokens: 50, output_tokens: 30 },
        },
      }),
    ].join('\n') + '\n';
    await writeChunked(lines);
    return;
  }

  process.stderr.write(`Unknown FAKE_CLI_MODE: ${mode}\n`);
  process.exit(2);
}

main().catch((err) => {
  process.stderr.write(`${err instanceof Error ? err.message : String(err)}\n`);
  process.exit(1);
});
