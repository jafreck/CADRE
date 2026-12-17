/**
 * Compute regressions by filtering current failures against a known baseline set.
 */
export function computeRegressions(currentFailures, baseline) {
    return currentFailures.filter((f) => !baseline.has(f));
}
//# sourceMappingURL=regression.js.map