// @cadre-dev/framework/runtime — agent runtime, command diagnostics, host provider

// === From agent-runtime ===
export * from './budget/token-tracker.js';
export * from './output/cadre-json.js';
export * from './context/types.js';

export * from './retry/retry.js';
export * from './backend/contract.js';
export * from './backend/backend.js';
export { reconcileTokenUsage } from './backend/reconcile-usage.js';
export { withCopilotUsageReceipt, type CopilotUsageReceipt } from './backend/usage-receipt.js';
export * from './backend/factory.js';
export * from './launcher/agent-launcher.js';
export * from './launcher/rate-limit-gate.js';
export * from './process/index.js';
export * from './sandbox/index.js';
export * from './logs/index.js';

export type {
  MountSpec,
  UlimitSpec,
  ResourceLimits,
  SecretBinding,
  NetworkMode,
  IsolationPolicy,
  IsolationCapabilities,
  ExecOptions,
  ExecResult,
  IsolationSession,
  IsolationProvider,
  IsolationProviderHealthCheckResult,
} from './types.js';

export { ProviderRegistry } from './registry.js';
export type { ProviderFactory, ProviderRegistration, ProviderDescriptor } from './registry.js';

// === From command-diagnostics ===
export { extractFailures } from './commands/parse-failures.js';
export { type RegressionResult, computeRegressions } from './commands/regression.js';
export { execShell } from './commands/exec.js';
export {
  type ErrorClassificationRule,
  type ErrorClassifierOptions,
  UNAMBIGUOUS_INFRA_ERROR_RULES,
  GENERAL_INFRA_ERROR_RULES,
  DEFAULT_INFRA_ERROR_RULES,
  classifyCommandError,
} from './commands/error-classifier.js';
export {
  type VerifyCommandConfig,
  type VerifyCommandResult,
  verifyCommand,
} from './commands/verify.js';
export {
  baselineResultsSchema,
  type BaselineResults,
  type CaptureBaselineConfig,
  captureBaseline,
} from './commands/baseline.js';

// === From agent-runtime-provider-host ===
export { HostProvider } from './providers/host/host-provider.js';
export { HostSession } from './providers/host/host-session.js';
