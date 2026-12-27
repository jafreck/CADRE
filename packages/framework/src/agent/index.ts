// @cadre-dev/framework/agent — multi-runtime agent invocation, adapters, rate limiting & logging

export { AgentRunner, type AgentRunnerOptions } from './runner.js';
export { RateLimitGate, type RateLimitGateOptions, type RateLimitGateState } from './rate-limit-gate.js';
export {
  FileAgentLogSink,
  formatAgentEvent,
  type AgentLogHandle,
  type AgentLogSink,
  type AgentLogMetadata,
} from './log-sink.js';
export {
  CostEstimator,
  DEFAULT_MODEL_PRICING,
  type CostEstimatorConfig,
  type CostEstimate,
  type PricingUnit,
} from './cost.js';

export {
  ClaudeAdapter,
  claude,
  type ClaudeAdapterOptions,
  type ClaudeOutputFormat,
} from './adapters/claude.js';
export { CopilotAdapter, copilot, type CopilotAdapterOptions } from './adapters/copilot.js';
export { DeepSeekAdapter, deepseek, type DeepSeekAdapterOptions, type DeepSeekApprovalPolicy } from './adapters/deepseek.js';
export {
  AntigravityAdapter,
  antigravity,
  type AntigravityAdapterOptions,
  type AntigravityMode,
  type AntigravityOutputFormat,
  type AntigravityAuthSeed,
} from './adapters/antigravity.js';

export {
  isProgressAgentEvent,
  type LoggerLike,
  type AgentEffort,
  type ToolPolicy,
  type McpServerSpec,
  type ModelTokenCounts,
  type TokenUsage,
  type AgentErrorKind,
  type AgentError,
  type AgentEvent,
  type AgentFilesystemPolicy,
  type PhysicalExecStartEvent,
  type PhysicalExecEndEvent,
  type AgentRequest,
  type AgentRunStatus,
  type AgentToolCallSummary,
  type AgentResponse,
  type PreparedCliInvocation,
  type AgentParsedOutput,
  type AgentStreamParser,
  type AdapterExecutionContext,
  type AgentAdapter,
} from './types.js';
