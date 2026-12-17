import { execShell } from './exec.js';
import { extractFailures } from './parse-failures.js';
import { computeRegressions } from './regression.js';
/**
 * Run a shell command with an extract-failures / diff-baseline / fix / retry loop.
 *
 * Two modes:
 * - **Regression mode** (baseline provided): regressions = failures not in baseline. Retries while regressions exist.
 * - **Exit-code mode** (no baseline): any non-zero exit triggers the fix callback. Retries while exit code ≠ 0.
 */
export async function verifyCommand(config) {
    const { command, cwd, timeout, maxFixRounds, baseline, sentinelValue, onFixNeeded } = config;
    let result = await execShell(command, { cwd, timeout });
    let output = result.stderr + result.stdout;
    let failures = extractFailures(output);
    // When the command passes (exit code 0), discard any "failures" extracted
    // from benign stderr noise (e.g. CLI help text, deprecation warnings).
    // A passing command has no actionable failures by definition.
    if (result.exitCode === 0) {
        failures = [];
    }
    if (result.exitCode !== 0 && failures.length === 0 && sentinelValue) {
        failures = [sentinelValue];
    }
    let regressions = baseline ? computeRegressions(failures, baseline) : [];
    const shouldRetry = () => {
        if (baseline)
            return regressions.length > 0;
        return result.exitCode !== 0;
    };
    for (let round = 0; round < maxFixRounds && shouldRetry(); round++) {
        await onFixNeeded(output, round);
        result = await execShell(command, { cwd, timeout });
        output = result.stderr + result.stdout;
        failures = extractFailures(output);
        if (result.exitCode === 0) {
            failures = [];
        }
        if (result.exitCode !== 0 && failures.length === 0 && sentinelValue) {
            failures = [sentinelValue];
        }
        regressions = baseline ? computeRegressions(failures, baseline) : [];
    }
    return {
        exitCode: result.exitCode,
        failures,
        regressions,
        output,
    };
}
//# sourceMappingURL=verify.js.map