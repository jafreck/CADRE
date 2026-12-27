/**
 * Transient failure classification, Retry-After parsing, and plain-text usage fallback.
 *
 * @module agent/internal/transient
 */

import { readFiniteNumber } from '../../internal/guards.js';
import type { AgentErrorKind, TokenUsage } from '../types.js';

export interface TransientFailureDetail {
  readonly errorType?: string;
  readonly message?: string;
  readonly statusCode?: number;
  readonly data?: Record<string, unknown>;
}

export function parseRetryAfterMs(
  text: string,
  now: () => number = () => Date.now(),
): number | undefined {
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
    const targetMs = Date.parse(httpDateMatch[1]!);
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
    const unit = tryAgainMatch[2]!.toLowerCase();
    if (Number.isFinite(numeric) && numeric > 0) {
      if (unit === 'ms' || unit.startsWith('millisecond')) return Math.round(numeric);
      if (unit === 'h' || unit.startsWith('hr') || unit.startsWith('hour')) return Math.round(numeric * 3_600_000);
      if (unit === 'm' || unit.startsWith('min')) return Math.round(numeric * 60_000);
      return Math.round(numeric * 1_000);
    }
  }

  return undefined;
}

const RATE_LIMIT_RE = /\b429\b|rate[\s_-]?limit|too many requests|quota exceeded|throttl/i;
const AUTH_RE = /\b(?:401|403)\b|unauthorized|invalid api key|authentication failed|not logged in|expired token/i;
const TRANSPORT_RE =
  /\b(?:502|503|504|529)\b|\bgoaway\b|failed to get response from the ai model|econnreset|econnrefused|etimedout|epipe|enotfound|eai_again|socket hang up|fetch failed|network error|connection (?:reset|refused|terminated|closed|error)|bad gateway|service (?:temporarily )?unavailable|gateway timeout|overloaded|transport/i;
const TRANSPORT_STATUS_CODES = new Set([500, 502, 503, 504, 520, 522, 524, 529]);

export function classifyErrorKind(
  stderr: string,
  details: readonly TransientFailureDetail[] = [],
  extraText = '',
): { readonly kind: AgentErrorKind; readonly retryAfterMs?: number } {
  let kind: AgentErrorKind | undefined;
  let retryAfterMs: number | undefined;

  for (const err of details) {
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
      kind = 'rate-limit';
    } else if (
      kind === undefined
      && (err.statusCode === 401 || err.statusCode === 403 || (combinedErrText && AUTH_RE.test(combinedErrText)))
    ) {
      kind = 'auth';
    } else if (
      kind === undefined
      && (
        (err.statusCode !== undefined && TRANSPORT_STATUS_CODES.has(err.statusCode))
        || (combinedErrText && TRANSPORT_RE.test(combinedErrText))
      )
    ) {
      kind = 'transport';
    }
  }

  const combinedText = [stderr, extraText].filter(Boolean).join('\n');
  if (combinedText) {
    if (retryAfterMs === undefined) retryAfterMs = parseRetryAfterMs(combinedText);
    if (kind !== 'rate-limit' && RATE_LIMIT_RE.test(combinedText)) {
      kind = 'rate-limit';
    } else if (kind === undefined && AUTH_RE.test(combinedText)) {
      kind = 'auth';
    } else if (kind === undefined && TRANSPORT_RE.test(combinedText)) {
      kind = 'transport';
    }
  }

  return {
    kind: kind ?? 'unknown',
    ...(retryAfterMs !== undefined ? { retryAfterMs } : {}),
  };
}

export function parsePlainTextTokenUsage(
  stdout: string,
  stderr: string,
  model?: string,
  structuredUsageOnly = false,
): TokenUsage | null {
  if (structuredUsageOnly) return null;
  const combined = `${stdout}\n${stderr}`;
  const patterns = [
    /total[_\s]?tokens?[:\s]+(\d[\d,]*)/i,
    /tokens?[_\s]?used[:\s]+(\d[\d,]*)/i,
    /usage[:\s]+(\d[\d,]*)\s*tokens?/i,
  ];
  for (const pattern of patterns) {
    const match = combined.match(pattern);
    if (match) {
      const count = Number(match[1]!.replace(/,/g, ''));
      if (Number.isSafeInteger(count) && count >= 0) {
        return {
          input: count,
          output: 0,
          model: model?.trim() || 'unknown',
          status: 'estimated',
        };
      }
    }
  }
  return null;
}

export function isTransientErrorKind(kind: AgentErrorKind | undefined): boolean {
  return kind === 'rate-limit' || kind === 'transport';
}
