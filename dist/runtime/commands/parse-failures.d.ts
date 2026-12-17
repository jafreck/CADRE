/**
 * Extracts failing test/build identifiers from command output using line-based heuristics.
 *
 * Patterns matched:
 * - Lines starting with FAIL, FAILED, ✗, or × (test runners)
 * - TypeScript compiler errors (`error TS\d+:`)
 * - Generic `error:` / `Error:` lines (under 200 chars)
 */
export declare function extractFailures(output: string, options?: {
    includeTypeScriptErrors?: boolean;
}): string[];
//# sourceMappingURL=parse-failures.d.ts.map