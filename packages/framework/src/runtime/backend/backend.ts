// Barrel module preserving the existing `@cadre-dev/framework/runtime` backend exports.
// Each built-in backend and its descriptor now live in their own module.

export type {
  AgentBackend,
  AgentBackendAgentFilesSpec,
  AgentBackendDescriptor,
  AgentBackendMcpConfigSpec,
  AgentBackendWorkspaceSpec,
  AgentFileTemplateInput,
  AgentInvocationOptions,
  AgentOutputEventFormatter,
  AgentOutputFormatContext,
  AgentOutputMessageSegment,
  AgentOutputSegment,
  AntigravityBackendOptions,
  AntigravityEffortLevel,
  AntigravityMode,
  AntigravityOutputFormat,
  BackendLoggerLike,
  BackendRuntimeConfig,
  CopilotBackendOptions,
  ClaudeBackendOptions,
  DeepSeekHarnessBackendOptions,
  DeepSeekHarnessApprovalPolicy,
  DshBackendOptions,
  CopilotContextTier,
  CopilotEffortLevel,
  FormattedAgentFile,
  LoggerLike,
} from './contract.js';

export {
  classifyTransientFailure,
  parseRetryAfterMs,
  runCliInvocation,
  writeAgentLog,
  type CliInvocationParams,
  type ParsedCliInvocationResult,
  type TransientFailureDetail,
} from './cli-runner.js';

export {
  CopilotBackend,
  copilotBackendDescriptor,
  isCopilotCliInvocationError,
} from './copilot-backend.js';

export {
  ClaudeBackend,
  claudeBackendDescriptor,
  parseClaudeJsonEnvelope,
  type ParsedClaudeJsonEnvelope,
} from './claude-backend.js';

export {
  DeepSeekHarnessBackend,
  deepseekBackendDescriptor,
} from './deepseek-backend.js';

export {
  AntigravityBackend,
  antigravityBackendDescriptor,
} from './antigravity-backend.js';

export {
  createCopilotProgressTracker,
  parseCopilotJsonl,
  parseCopilotUsageFile,
  type CopilotJsonlEvent,
  type CopilotToolCall,
  type CopilotSessionError,
  type CopilotCodeChanges,
  type CopilotResultSummary,
  type ParsedCopilotJsonl,
  type ParsedCopilotUsageFile,
} from './copilot-jsonl.js';

export {
  parseDshJsonl,
  type DshJsonlEvent,
  type DshToolCall,
  type DshTurnReason,
  type ParsedDshJsonl,
} from './dsh-jsonl.js';

export {
  parseAntigravityJsonEnvelope,
  parseAntigravityStreamJson,
  type AntigravityStreamEvent,
  type AntigravityToolCall,
  type ParsedAntigravityJsonEnvelope,
  type ParsedAntigravityStreamJson,
} from './antigravity-json.js';
