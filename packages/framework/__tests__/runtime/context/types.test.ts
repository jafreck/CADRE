import { describe, it, expect } from 'vitest';
import type {
  AgentInvocation,
  AgentResult,
  TokenUsageDetail,
  ToolPolicy,
} from '../../../src/runtime/context/types.js';

type MyAgents = 'planner' | 'coder';

describe('Agent runtime types (agent-runtime)', () => {
  it('supports parameterized AgentInvocation<TAgent> with portable toolPolicy and backendOptions', () => {
    const policy: ToolPolicy = {
      allow: ['Read', 'Grep'],
      deny: ['Bash'],
      builtIn: ['Read', 'Grep'],
      exclude: ['web_search'],
    };
    const invocation: AgentInvocation<MyAgents> = {
      agent: 'planner',
      workItemId: '1',
      phase: 1,
      contextPath: '/tmp/ctx.json',
      outputPath: '/tmp/out',
      toolPolicy: policy,
      backendOptions: {
        copilot: { promptTransport: 'stdin', context: 'long_context' },
        claude: { strictMcpConfig: true },
      },
    };
    expect(invocation.agent).toBe('planner');
    expect(invocation.toolPolicy?.allow).toEqual(['Read', 'Grep']);
    expect(invocation.backendOptions?.claude?.strictMcpConfig).toBe(true);
  });

  it('supports parameterized AgentResult<TAgent> with normalized TokenUsageDetail | null', () => {
    const detail: TokenUsageDetail = { input: 100, output: 200, model: 'gpt-4' };
    const result: AgentResult<MyAgents> = {
      agent: 'coder',
      success: true,
      exitCode: 0,
      timedOut: false,
      duration: 1234,
      stdout: 'done',
      stderr: '',
      tokenUsage: detail,
      outputPath: '/tmp/out',
      outputExists: true,
    };
    expect(result.agent).toBe('coder');
    expect(result.tokenUsage?.model).toBe('gpt-4');
  });
});
