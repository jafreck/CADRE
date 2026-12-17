/**
 * Contextual command error classification with command-specific exclusions.
 *
 * Distinguishes transient infrastructure / OS / toolchain errors (file locks,
 * OOM, disk full, hung commands, network/registry outages) from genuine
 * code/test failures, while letting callers exclude noisy patterns for
 * specific command labels (such as unit test runs that mention "timeout" or
 * "429" inside test names or assertions).
 */
export interface ErrorClassificationRule {
    /** Regex tested against combined command output. */
    readonly pattern: RegExp;
    /** Canonical classification label returned on match (e.g. `'file-lock'`, `'oom'`, `'network'`). */
    readonly label: string;
    /** Command labels where this rule MUST NOT apply (e.g. `['test']`). */
    readonly excludeLabels?: readonly string[];
    /** When provided, this rule ONLY applies to these command labels. */
    readonly includeLabels?: readonly string[];
}
export interface ErrorClassifierOptions {
    /** Command label context (e.g. `'build'`, `'test'`, `'lint'`, `'format'`). */
    label?: string;
    /** True when the process was killed due to timeout or signal. */
    killed?: boolean;
    /** True when the process exceeded its timeout. */
    timedOut?: boolean;
    /** True when the process was cancelled via AbortSignal. */
    cancelled?: boolean;
    /** Additional rules evaluated before defaults (or instead of defaults when `replaceDefaults: true`). */
    rules?: readonly ErrorClassificationRule[];
    /** When true, only `rules` are evaluated (built-in default rules are omitted). */
    replaceDefaults?: boolean;
}
/**
 * Unambiguous OS, filesystem, process, and toolchain infrastructure rules
 * that apply across all commands (including test runs).
 */
export declare const UNAMBIGUOUS_INFRA_ERROR_RULES: readonly ErrorClassificationRule[];
/**
 * General infrastructure/transport rules that are excluded for `label: 'test'`
 * because test suites routinely contain test names or assertions referencing
 * timeouts, 429s, connection refused, permission denied, or OOM.
 */
export declare const GENERAL_INFRA_ERROR_RULES: readonly ErrorClassificationRule[];
export declare const DEFAULT_INFRA_ERROR_RULES: readonly ErrorClassificationRule[];
/**
 * Classify command failure output using contextual rules with optional
 * command-label exclusions and custom rule overrides.
 *
 * Returns the first matching classification label (e.g. `'file-lock'`,
 * `'hung'`, `'oom'`, `'network'`, `'timeout'`), or `undefined` if no rule matches.
 */
export declare function classifyCommandError(errorOutput: string, options?: ErrorClassifierOptions): string | undefined;
//# sourceMappingURL=error-classifier.d.ts.map