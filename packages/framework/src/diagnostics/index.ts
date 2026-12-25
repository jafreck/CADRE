// @cadre-dev/framework/diagnostics — command failure extraction, regression diffing, error classification, and verification

export { extractFailures } from '../runtime/commands/parse-failures.js';
export { type RegressionResult, computeRegressions } from '../runtime/commands/regression.js';
export {
  type ErrorClassificationRule,
  type ErrorClassifierOptions,
  UNAMBIGUOUS_INFRA_ERROR_RULES,
  GENERAL_INFRA_ERROR_RULES,
  DEFAULT_INFRA_ERROR_RULES,
  classifyCommandError,
} from '../runtime/commands/error-classifier.js';
export {
  type VerifyCommandConfig,
  type VerifyCommandResult,
  verifyCommand,
} from '../runtime/commands/verify.js';
export {
  baselineResultsSchema,
  type BaselineResults,
  type CaptureBaselineConfig,
  captureBaseline,
} from '../runtime/commands/baseline.js';
