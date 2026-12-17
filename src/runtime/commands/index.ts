// @cadre-dev/framework runtime/commands barrel — previously @cadre/command-diagnostics

// exec
export {
  type ProcessResult,
  type SpawnOpts,
  ProcessExecutionError,
  assertProcessSuccess,
  stripVSCodeEnv,
  spawnProcess,
  exec,
  execOrThrow,
  execShell,
  trackProcess,
  killAllTrackedProcesses,
  getTrackedProcessCount,
} from './exec.js';

// error-classifier
export {
  type ErrorClassificationRule,
  type ErrorClassifierOptions,
  UNAMBIGUOUS_INFRA_ERROR_RULES,
  GENERAL_INFRA_ERROR_RULES,
  DEFAULT_INFRA_ERROR_RULES,
  classifyCommandError,
} from './error-classifier.js';

// parse-failures
export { extractFailures } from './parse-failures.js';

// regression
export { type RegressionResult, computeRegressions } from './regression.js';

// verify
export {
  type VerifyCommandConfig,
  type VerifyCommandResult,
  verifyCommand,
} from './verify.js';

// baseline
export {
  baselineResultsSchema,
  type BaselineResults,
  type CaptureBaselineConfig,
  captureBaseline,
} from './baseline.js';
