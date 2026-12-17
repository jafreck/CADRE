// @cadre-dev/framework runtime/commands barrel — previously @cadre/command-diagnostics
// exec
export { ProcessExecutionError, assertProcessSuccess, stripVSCodeEnv, spawnProcess, exec, execOrThrow, execShell, trackProcess, killAllTrackedProcesses, getTrackedProcessCount, } from './exec.js';
// error-classifier
export { UNAMBIGUOUS_INFRA_ERROR_RULES, GENERAL_INFRA_ERROR_RULES, DEFAULT_INFRA_ERROR_RULES, classifyCommandError, } from './error-classifier.js';
// parse-failures
export { extractFailures } from './parse-failures.js';
// regression
export { computeRegressions } from './regression.js';
// verify
export { verifyCommand, } from './verify.js';
// baseline
export { baselineResultsSchema, captureBaseline, } from './baseline.js';
//# sourceMappingURL=index.js.map