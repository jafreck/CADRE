import { describe, it, expect } from 'vitest';
import * as agentRuntime from '../../src/runtime/index.js';

describe('agent-runtime barrel exports', () => {
  it('should export TokenTracker class', () => {
    expect(agentRuntime.TokenTracker).toBeDefined();
    expect(typeof agentRuntime.TokenTracker).toBe('function');
  });

  it('should allow instantiation of TokenTracker from barrel', () => {
    const tracker = new agentRuntime.TokenTracker();
    tracker.record(1, 'agent', 1, 100);
    expect(tracker.getTotal()).toBe(100);
  });

  it('should export extractCadreJson function', () => {
    expect(agentRuntime.extractCadreJson).toBeDefined();
    expect(typeof agentRuntime.extractCadreJson).toBe('function');
  });

  it('should export extractCadreJsonWithError function', () => {
    expect(agentRuntime.extractCadreJsonWithError).toBeDefined();
    expect(typeof agentRuntime.extractCadreJsonWithError).toBe('function');
  });

  it('should parse cadre-json via barrel export', () => {
    const result = agentRuntime.extractCadreJson('```cadre-json\n{"ok": true}\n```');
    expect(result).toEqual({ ok: true });
  });

  // session-002 exports
  it('should export RetryExecutor class', () => {
    expect(agentRuntime.RetryExecutor).toBeDefined();
    expect(typeof agentRuntime.RetryExecutor).toBe('function');
  });

  it('should not export concrete backend implementations or backend-specific helpers', () => {
    const barrel = agentRuntime as Record<string, unknown>;
    expect(barrel['CopilotBackend']).toBeUndefined();
    expect(barrel['ClaudeBackend']).toBeUndefined();
    expect(barrel['DeepSeekHarnessBackend']).toBeUndefined();
    expect(barrel['AntigravityBackend']).toBeUndefined();
    expect(barrel['isCopilotCliInvocationError']).toBeUndefined();
    expect(barrel['withCopilotUsageReceipt']).toBeUndefined();
    expect(barrel['parseCopilotJsonl']).toBeUndefined();
    expect(barrel['parseCopilotUsageFile']).toBeUndefined();
    expect(barrel['parseClaudeJsonEnvelope']).toBeUndefined();
    expect(barrel['parseDshJsonl']).toBeUndefined();
    expect(barrel['parseAntigravityJsonEnvelope']).toBeUndefined();
    expect(barrel['parseAntigravityStreamJson']).toBeUndefined();
  });

  it('should export createJsonlProgressTracker and keep createCopilotProgressTracker for AAMF compatibility', () => {
    expect(agentRuntime.createJsonlProgressTracker).toBeDefined();
    expect(typeof agentRuntime.createJsonlProgressTracker).toBe('function');
    expect(agentRuntime.createCopilotProgressTracker).toBeDefined();
    expect(typeof agentRuntime.createCopilotProgressTracker).toBe('function');
  });

  it('should export backend descriptor lookup helpers', () => {
    expect(typeof agentRuntime.getAgentBackendDescriptor).toBe('function');
    expect(typeof agentRuntime.listAgentBackendDescriptors).toBe('function');
  });

  it('should export createAgentBackend function', () => {
    expect(agentRuntime.createAgentBackend).toBeDefined();
    expect(typeof agentRuntime.createAgentBackend).toBe('function');
  });

  it('should export AgentLauncher class', () => {
    expect(agentRuntime.AgentLauncher).toBeDefined();
    expect(typeof agentRuntime.AgentLauncher).toBe('function');
  });
});
