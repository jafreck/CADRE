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
export const UNAMBIGUOUS_INFRA_ERROR_RULES: readonly ErrorClassificationRule[] = Object.freeze([
  { pattern: /blocking waiting for file lock/i, label: 'file-lock' },
  { pattern: /could not acquire lock/i, label: 'file-lock' },
  { pattern: /lock file .* is locked/i, label: 'file-lock' },
  { pattern: /\b(?:ELOCK|ELOCKED)\b/i, label: 'file-lock' },
  { pattern: /signal:\s*killed|\bSIGKILL\b|killed by signal 9/i, label: 'process-killed' },
  { pattern: /Cannot allocate memory|\bOOM[- ]?killer\b|fatal error:\s*out of memory|JavaScript heap out of memory/i, label: 'oom' },
  { pattern: /no space left on device|\bENOSPC\b/i, label: 'disk-full' },
  { pattern: /read-only file system|\bEROFS\b/i, label: 'fs-readonly' },
  { pattern: /could not resolve host|DNS resolution failed/i, label: 'network' },
  { pattern: /failed to download|registry .* unavailable/i, label: 'network' },
  { pattern: /HTTP\/2 GOAWAY/i, label: 'network' },
  { pattern: /command hung|timed out.*command/i, label: 'hung' },
]);

/**
 * General infrastructure/transport rules that are excluded for `label: 'test'`
 * because test suites routinely contain test names or assertions referencing
 * timeouts, 429s, connection refused, permission denied, or OOM.
 */
export const GENERAL_INFRA_ERROR_RULES: readonly ErrorClassificationRule[] = Object.freeze([
  {
    pattern: /(?:HTTP(?:\/[\d.]+)?|Error)\s+429\b|\b429\s+Too Many Requests|rate[ _-]?limit(?:ed|ing)?|too many requests|quota exceeded|hit a rate limit/i,
    label: 'rate-limit',
    excludeLabels: ['test'],
  },
  {
    pattern: /\bout of memory\b/i,
    label: 'oom',
    excludeLabels: ['test'],
  },
  {
    pattern: /network error|connection (?:refused|reset|timed out|terminated|closed)/i,
    label: 'network',
    excludeLabels: ['test'],
  },
  {
    pattern: /\bGOAWAY\b|connection_error|(?:HTTP(?:\/[\d.]+)?|Error|API returned)\s+(?:502|503|504)\b|\b(?:502|503|504)\s+(?:bad gateway|service (?:temporarily )?unavailable|gateway timeout)|service (?:temporarily )?unavailable|bad gateway|gateway timeout|\bECONNRESET\b|\bETIMEDOUT\b|\bECONNREFUSED\b|socket hang up/i,
    label: 'network',
    excludeLabels: ['test'],
  },
  {
    pattern: /\btimed?\s+out\b|\btimeout\b|deadline exceeded/i,
    label: 'timeout',
    excludeLabels: ['test'],
  },
  {
    pattern: /\bpermission denied\b|\bEACCES\b/i,
    label: 'permission',
    excludeLabels: ['test'],
  },
]);

export const DEFAULT_INFRA_ERROR_RULES: readonly ErrorClassificationRule[] = Object.freeze([
  ...UNAMBIGUOUS_INFRA_ERROR_RULES,
  ...GENERAL_INFRA_ERROR_RULES,
]);

function ruleAppliesToLabel(rule: ErrorClassificationRule, label: string | undefined): boolean {
  if (label !== undefined) {
    if (rule.excludeLabels?.includes(label)) return false;
    if (rule.includeLabels && !rule.includeLabels.includes(label)) return false;
  } else if (rule.includeLabels && rule.includeLabels.length > 0) {
    return false;
  }
  return true;
}

/**
 * Classify command failure output using contextual rules with optional
 * command-label exclusions and custom rule overrides.
 *
 * Returns the first matching classification label (e.g. `'file-lock'`,
 * `'hung'`, `'oom'`, `'network'`, `'timeout'`), or `undefined` if no rule matches.
 */
export function classifyCommandError(
  errorOutput: string,
  options: ErrorClassifierOptions = {},
): string | undefined {
  const { label, killed, timedOut, cancelled, rules, replaceDefaults = false } = options;

  if (rules) {
    for (const rule of rules) {
      if (ruleAppliesToLabel(rule, label) && rule.pattern.test(errorOutput)) {
        return rule.label;
      }
    }
  }

  if (!replaceDefaults) {
    for (const rule of UNAMBIGUOUS_INFRA_ERROR_RULES) {
      if (ruleAppliesToLabel(rule, label) && rule.pattern.test(errorOutput)) {
        return rule.label;
      }
    }
  }

  if (cancelled) return 'cancelled';
  if (killed || timedOut) return 'hung';

  if (!replaceDefaults) {
    for (const rule of GENERAL_INFRA_ERROR_RULES) {
      if (ruleAppliesToLabel(rule, label) && rule.pattern.test(errorOutput)) {
        return rule.label;
      }
    }
  }

  return undefined;
}
