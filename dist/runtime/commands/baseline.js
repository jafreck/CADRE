import { z } from 'zod';
import { execShell } from './exec.js';
import { extractFailures } from './parse-failures.js';
export const baselineResultsSchema = z.object({
    buildExitCode: z.number(),
    testExitCode: z.number(),
    buildFailures: z.array(z.string()),
    testFailures: z.array(z.string()),
});
/**
 * Run build and test commands and collect baseline results.
 * Pure command-running logic — no file I/O.
 */
export async function captureBaseline(config) {
    const { cwd, buildCommand, testCommand, timeout = 300_000 } = config;
    let buildExitCode = 0;
    let testExitCode = 0;
    let buildFailures = [];
    let testFailures = [];
    if (buildCommand) {
        const result = await execShell(buildCommand, { cwd, timeout });
        buildExitCode = result.exitCode ?? 1;
        if (buildExitCode !== 0) {
            buildFailures = extractFailures(result.stderr + result.stdout);
        }
    }
    if (testCommand) {
        const result = await execShell(testCommand, { cwd, timeout });
        testExitCode = result.exitCode ?? 1;
        if (testExitCode !== 0) {
            testFailures = extractFailures(result.stderr + result.stdout);
        }
    }
    return { buildExitCode, testExitCode, buildFailures, testFailures };
}
//# sourceMappingURL=baseline.js.map