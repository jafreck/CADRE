import { readFiniteNumber } from '../../internal/guards.js';

/** Structured error detail accepted by {@link classifyTransientFailure}. */
export interface TransientFailureDetail {
  errorType?: string;
  message?: string;
  statusCode?: number;
  data?: Record<string, unknown>;
}

/**
 * Parse a retry-after delay in milliseconds from error text or HTTP headers.
 * Supports `retry-after-ms`, `retry-after: <num> [ms|s|m|h]`, HTTP-date values,
 * and natural-language hints like `"try again in 2 hours"`.
 */
export function parseRetryAfterMs(text: string, now: () => number = () => Date.now()): number | undefined {
  const retryAfterMatch = text.match(
    /retry[-_\s]?after(?:([-_\s]?ms))?[:=\s]+(\d+(?:\.\d+)?)\s*(ms|milliseconds?|s|sec|seconds?|m|min|minutes?|h|hr|hrs|hours?)?/i,
  );
  if (retryAfterMatch) {
    const isMsKey = Boolean(retryAfterMatch[1]);
    const numeric = Number(retryAfterMatch[2]);
    const unit = retryAfterMatch[3]?.toLowerCase();
    if (Number.isFinite(numeric) && numeric > 0) {
      if (isMsKey || unit === 'ms' || unit?.startsWith('millisecond')) return Math.round(numeric);
      if (unit === 'h' || unit?.startsWith('hr') || unit?.startsWith('hour')) return Math.round(numeric * 3_600_000);
      if (unit === 'm' || unit?.startsWith('min')) return Math.round(numeric * 60_000);
      return Math.round(numeric * 1_000);
    }
  }

  const httpDateMatch = text.match(
    /retry[-_\s]?after\s*[:=]\s*([A-Z][a-z]{2},\s+\d{1,2}\s+[A-Z][a-z]{2}\s+\d{4}\s+\d{2}:\d{2}:\d{2}\s+GMT)/i,
  );
  if (httpDateMatch) {
    const targetMs = Date.parse(httpDateMatch[1]);
    if (Number.isFinite(targetMs)) {
      const delta = targetMs - now();
      if (delta > 0) return Math.round(delta);
    }
  }

  const tryAgainMatch = text.match(
    /(?:try again|retry|wait|available)\s+in\s+(?:about\s+|approximately\s+)?(\d+(?:\.\d+)?)\s*(ms|milliseconds?|s|sec|seconds?|m|min|minutes?|h|hr|hrs|hours?)/i,
  );
  if (tryAgainMatch) {
    const numeric = Number(tryAgainMatch[1]);
    const unit = tryAgainMatch[2].toLowerCase();
    if (Number.isFinite(numeric) && numeric > 0) {
      if (unit === 'ms' || unit.startsWith('millisecond')) return Math.round(numeric);
      if (unit === 'h' || unit.startsWith('hr') || unit.startsWith('hour')) return Math.round(numeric * 3_600_000);
      if (unit === 'm' || unit.startsWith('min')) return Math.round(numeric * 60_000);
      return Math.round(numeric * 1_000);
    }
  }

  return undefined;
}

/**
 * Classify a failed agent invocation's stderr / structured errors into a
 * normalized transient failure kind (`'rate-limit' | 'transport'`) and optional
 * server-hinted `retryAfterMs`.
 */
export function classifyTransientFailure(
  stderr: string,
  sessionErrors: readonly TransientFailureDetail[] = [],
  extraText = '',
): { failureKind?: 'rate-limit' | 'transport'; retryAfterMs?: number } {
  const RATE_LIMIT_RE = /\b429\b|rate[\s_-]?limit|too many requests|quota exceeded|throttl/i;
  const TRANSPORT_RE =
    /\b(?:502|503|504|529)\b|\bgoaway\b|failed to get response from the ai model|econnreset|econnrefused|etimedout|epipe|enotfound|eai_again|socket hang up|fetch failed|network error|connection (?:reset|refused|terminated|closed|error)|bad gateway|service (?:temporarily )?unavailable|gateway timeout|overloaded|transport/i;
  const TRANSPORT_STATUS_CODES = new Set([500, 502, 503, 504, 520, 522, 524, 529]);

  let failureKind: 'rate-limit' | 'transport' | undefined;
  let retryAfterMs: number | undefined;

  for (const err of sessionErrors) {
    if (retryAfterMs === undefined && err.data) {
      const msVal = readFiniteNumber(err.data, ['retryAfterMs', 'retry_after_ms']);
      if (msVal !== undefined && msVal > 0) {
        retryAfterMs = Math.round(msVal);
      } else {
        const secVal = readFiniteNumber(err.data, ['retryAfter', 'retry_after']);
        if (secVal !== undefined && secVal > 0) {
          retryAfterMs = Math.round(secVal * 1_000);
        }
      }
    }

    const combinedErrText = [err.errorType, err.message].filter(Boolean).join(' ');
    if (retryAfterMs === undefined && combinedErrText) {
      retryAfterMs = parseRetryAfterMs(combinedErrText);
    }

    if (err.statusCode === 429 || (combinedErrText && RATE_LIMIT_RE.test(combinedErrText))) {
      failureKind = 'rate-limit';
    } else if (
      failureKind === undefined &&
      ((err.statusCode !== undefined && TRANSPORT_STATUS_CODES.has(err.statusCode)) ||
        (combinedErrText && TRANSPORT_RE.test(combinedErrText)))
    ) {
      failureKind = 'transport';
    }
  }

  const combinedText = [stderr, extraText].filter(Boolean).join('\n');
  if (combinedText) {
    if (retryAfterMs === undefined) {
      retryAfterMs = parseRetryAfterMs(combinedText);
    }
    if (failureKind !== 'rate-limit' && RATE_LIMIT_RE.test(combinedText)) {
      failureKind = 'rate-limit';
    } else if (failureKind === undefined && TRANSPORT_RE.test(combinedText)) {
      failureKind = 'transport';
    }
  }

  return {
    ...(failureKind !== undefined ? { failureKind } : {}),
    ...(retryAfterMs !== undefined ? { retryAfterMs } : {}),
  };
}
