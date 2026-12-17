export interface RegressionResult {
    /** Failures present in the current run but absent from the baseline. */
    regressions: string[];
}
/**
 * Compute regressions by filtering current failures against a known baseline set.
 */
export declare function computeRegressions(currentFailures: string[], baseline: Set<string>): string[];
//# sourceMappingURL=regression.d.ts.map