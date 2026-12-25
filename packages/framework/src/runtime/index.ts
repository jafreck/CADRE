// @cadre-dev/framework/runtime — curated agent runtime, execution, sandbox, and isolation APIs

// === Budget & structured output ===
export {
  TokenTracker,
  type BudgetStatus,
  type CheckBudgetOptions,
  type TokenTrackerOptions,
  type TokenUsageEntry,
  type TokenAggregateData,
  type TokenRecord,
  type TokenSummary,
} from './budget/token-tracker.js';
export {
  extractFencedJson,
  extractFencedJsonWithError,
  extractCadreJson,
  extractCadreJsonWithError,
  type ExtractFencedJsonOptions,
  type ExtractCadreJsonOptions,
} from './output/cadre-json.js';
export type {
  ToolPolicy,
  AgentBackendInvocationOptions,
  AgentInvocation,
  TokenUsageDetail,
  AgentTerminal,
  AgentResult,
} from './context/types.js';

// === Retry ===
export {
  RETRY_ORIGINAL,
  RetryExecutor,
  type RetryOriginal,
  type RetryOptions,
  type RetryResult,
} from './retry/retry.js';

// === Agent backend contract, registry & shared CLI runner ===
export {
  normalizeAgentBackendName,
  ensureValidAgentBackendName,
  getAgentBackendOptions,
  type LoggerLike,
  type BackendOptions,
  type CopilotEffortLevel,
  type CopilotContextTier,
  type CopilotBackendOptions,
  type ClaudeBackendOptions,
  type DeepSeekHarnessApprovalPolicy,
  type DeepSeekHarnessBackendOptions,
  type DshBackendOptions,
  type AntigravityMode,
  type AntigravityOutputFormat,
  type AntigravityEffortLevel,
  type AntigravityBackendOptions,
  type BackendAgentConfig,
  type BackendRuntimeConfig,
  type InvocationFallback,
  type PhysicalInvocationEvent,
  type AgentInvocationOptions,
  type AgentFileTemplateInput,
  type FormattedAgentFile,
  type AgentBackendAgentFilesSpec,
  type AgentBackendMcpConfigSpec,
  type AgentBackendWorkspaceSpec,
  type AgentOutputMessageSegment,
  type AgentOutputSegment,
  type AgentOutputFormatContext,
  type AgentOutputEventFormatter,
  type AgentProgressEventPredicate,
  type AgentBackendDescriptor,
  type AgentBackend,
  type BackendFactory,
} from './backend/contract.js';
export {
  classifyTransientFailure,
  parseRetryAfterMs,
  type TransientFailureDetail,
} from './backend/transient-errors.js';
export {
  runCliInvocation,
  type CliInvocationParams,
  type ParsedCliInvocationResult,
} from './backend/cli-runner.js';
export { createJsonlProgressTracker } from './backend/progress-tracker.js';
export { reconcileTokenUsage } from './backend/reconcile-usage.js';
export {
  BackendRegistry,
  createAgentBackend,
  registerAgentBackendFactory,
  registerAgentBackends,
  unregisterAgentBackendFactory,
  hasAgentBackendFactory,
  listAgentBackendFactories,
  getAgentBackendDescriptor,
  listAgentBackendDescriptors,
  resetAgentBackendFactories,
  type AgentBackendRegistration,
} from './backend/factory.js';

// === Launcher & rate-limit pacing ===
export {
  AgentLauncher,
  type AgentDefinitionLike,
  type AgentLauncherOptions,
} from './launcher/agent-launcher.js';
export {
  RateLimitGate,
  type RateLimitGateOptions,
  type RateLimitGateState,
} from './launcher/rate-limit-gate.js';

// === Process, sandbox, and agent log streaming ===
export * from './process/index.js';
export * from './sandbox/index.js';
export * from './logs/index.js';

// === Unified execution & isolation providers ===
export {
  sessionToCommandExecutor,
  type MountSpec,
  type UlimitSpec,
  type ResourceLimits,
  type SecretBinding,
  type NetworkMode,
  type IsolationPolicy,
  type IsolationCapabilities,
  type ExecOptions,
  type ExecResult,
  type CommandExecRequest,
  type CommandExecResult,
  type CommandExecutor,
  type IsolationSession,
  type IsolationProvider,
  type IsolationProviderHealthCheckResult,
} from './types.js';

export { ProviderRegistry } from './registry.js';
export type { ProviderFactory, ProviderRegistration, ProviderDescriptor } from './registry.js';

export { HostProvider } from './providers/host/host-provider.js';
export { HostSession } from './providers/host/host-session.js';
export {
  SandboxProvider,
  SandboxSession,
  type SandboxSessionDefaults,
} from './providers/sandbox/sandbox-provider.js';
