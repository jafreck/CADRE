#!/usr/bin/env node
/**
 * Minimal zero-dependency MCP stdio JSON-RPC 2.0 server for local live-agent
 * MCP round-trip verification (`npm run test:live`).
 *
 * Exposes a single deterministic tool: `cadre_echo({ nonce }) -> "ECHO:<nonce>"`.
 */

import { createInterface } from 'node:readline';

function send(msg) {
  process.stdout.write(`${JSON.stringify(msg)}\n`);
}

const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let req;
  try {
    req = JSON.parse(trimmed);
  } catch {
    return;
  }
  const { id, method, params } = req;

  if (method === 'initialize') {
    send({
      jsonrpc: '2.0',
      id,
      result: {
        protocolVersion: params?.protocolVersion ?? '2024-11-05',
        capabilities: { tools: {} },
        serverInfo: { name: 'cadre-live-echo', version: '0.1.0' },
      },
    });
    return;
  }

  if (method === 'notifications/initialized' || id === undefined) {
    return;
  }

  if (method === 'tools/list') {
    send({
      jsonrpc: '2.0',
      id,
      result: {
        tools: [
          {
            name: 'cadre_echo',
            description: 'Echoes back the provided nonce prefixed with ECHO:.',
            inputSchema: {
              type: 'object',
              properties: {
                nonce: { type: 'string', description: 'Short nonce string to echo back.' },
              },
              required: ['nonce'],
            },
          },
        ],
      },
    });
    return;
  }

  if (method === 'tools/call') {
    const toolName = params?.name;
    const args = params?.arguments ?? {};
    if (toolName === 'cadre_echo') {
      const nonce = typeof args.nonce === 'string' ? args.nonce : '';
      send({
        jsonrpc: '2.0',
        id,
        result: {
          content: [{ type: 'text', text: `ECHO:${nonce}` }],
        },
      });
      return;
    }
    send({
      jsonrpc: '2.0',
      id,
      error: { code: -32601, message: `Unknown tool: ${String(toolName)}` },
    });
    return;
  }

  send({
    jsonrpc: '2.0',
    id,
    error: { code: -32601, message: `Method not found: ${String(method)}` },
  });
});
