export { type ProcessResult, type SpawnOpts, ProcessExecutionError, assertProcessSuccess, stripVSCodeEnv, spawnProcess, exec, execOrThrow, execShell, trackProcess, killAllTrackedProcesses, getTrackedProcessCount, } from './exec.js';
export { type ErrorClassificationRule, type ErrorClassifierOptions, UNAMBIGUOUS_INFRA_ERROR_RULES, GENERAL_INFRA_ERROR_RULES, DEFAULT_INFRA_ERROR_RULES, classifyCommandError, } from './error-classifier.js';
export { extractFailures } from './parse-failures.js';
export { type RegressionResult, computeRegressions } from './regression.js';
export { type VerifyCommandConfig, type VerifyCommandResult, verifyCommand, } from './verify.js';
export { baselineResultsSchema, type BaselineResults, type CaptureBaselineConfig, captureBaseline, } from './baseline.js';
//# sourceMappingURL=index.d.ts.map