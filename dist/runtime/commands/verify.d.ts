export interface VerifyCommandConfig {
    command: string;
    cwd: string;
    timeout: number;
    maxFixRounds: number;
    /** When provided, enables regression-based mode: only failures absent from the baseline trigger fixes. */
    baseline?: Set<string>;
    /** Fallback failure value when extractFailures returns empty on a non-zero exit. */
    sentinelValue?: string;
    /** Called when fixes are needed. Receives the combined command output and the current round index. */
    onFixNeeded: (output: string, round: number) => Promise<void>;
}
export interface VerifyCommandResult {
    exitCode: number | null;
    failures: string[];
    regressions: string[];
    output: string;
}
/**
 * Run a shell command with an extract-failures / diff-baseline / fix / retry loop.
 *
 * Two modes:
 * - **Regression mode** (baseline provided): regressions = failures not in baseline. Retries while regressions exist.
 * - **Exit-code mode** (no baseline): any non-zero exit triggers the fix callback. Retries while exit code ≠ 0.
 */
export declare function verifyCommand(config: VerifyCommandConfig): Promise<VerifyCommandResult>;
//# sourceMappingURL=verify.d.ts.map