import { describe, it, expect } from 'vitest';
import * as agentRuntime from '../../src/runtime/index.js';

describe('agent-runtime barrel exports', () => {
  it('should export TokenTracker class and allow object-based record()', () => {
    expect(agentRuntime.TokenTracker).toBeDefined();
    const tracker = new agentRuntime.TokenTracker();
    tracker.record({ workItemId: '1', agent: 'agent', phase: 1, tokens: 100 });
    expect(tracker.getTotal()).toBe(100);
  });

  it('should export extractCadreJson and extractCadreJsonWithError', () => {
    expect(agentRuntime.extractCadreJson).toBeTypeOf('function');
    expect(agentRuntime.extractCadreJsonWithError).toBeTypeOf('function');
    expect(agentRuntime.extractCadreJson('```cadre-json\n{"ok": true}\n```')).toEqual({ ok: true });
  });

  it('should export RetryExecutor, BackendRegistry, AgentLauncher, SandboxProvider, and sessionToCommandExecutor', () => {
    expect(agentRuntime.RetryExecutor).toBeTypeOf('function');
    expect(agentRuntime.BackendRegistry).toBeTypeOf('function');
    expect(agentRuntime.AgentLauncher).toBeTypeOf('function');
    expect(agentRuntime.SandboxProvider).toBeTypeOf('function');
    expect(agentRuntime.SandboxSession).toBeTypeOf('function');
    expect(agentRuntime.sessionToCommandExecutor).toBeTypeOf('function');
  });

  it('should not export internal test hooks, OS sandbox builders, concrete backends, or legacy shims', () => {
    const barrel = agentRuntime as Record<string, unknown>;
    for (const removed of [
      'CopilotBackend',
      'ClaudeBackend',
      'DeepSeekHarnessBackend',
      'AntigravityBackend',
      'isCopilotCliInvocationError',
      'withCopilotUsageReceipt',
      'parseCopilotJsonl',
      'parseCopilotUsageFile',
      'parseClaudeJsonEnvelope',
      'parseDshJsonl',
      'parseAntigravityJsonEnvelope',
      'parseAntigravityStreamJson',
      '_resetGhTokenCache',
      '_resetLoginShellEnvCache',
      'buildMacSeatbeltProfile',
      'buildLinuxBwrapArgs',
      'resolveDirectShellCommand',
      'stripVSCodeEnv',
      'createCopilotProgressTracker',
      'writeAgentLog',
      // Moved to @cadre-dev/framework/diagnostics
      'verifyCommand',
      'captureBaseline',
      'extractFailures',
      'computeRegressions',
      'classifyCommandError',
    ]) {
      expect(barrel[removed], `expected ${removed} not to be exported from runtime`).toBeUndefined();
    }
  });

  it('should export createJsonlProgressTracker and backend descriptor helpers', () => {
    expect(agentRuntime.createJsonlProgressTracker).toBeTypeOf('function');
    expect(agentRuntime.getAgentBackendDescriptor).toBeTypeOf('function');
    expect(agentRuntime.listAgentBackendDescriptors).toBeTypeOf('function');
    expect(agentRuntime.createAgentBackend).toBeTypeOf('function');
  });
});
