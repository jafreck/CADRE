import type { AgentProgressEventPredicate } from './contract.js';
import { isRecord } from './cli-runner.js';

const MAX_PARTIAL_LINE_BYTES = 128 * 1024;

/**
 * Create a stateful chunk predicate that buffers partial JSONL lines on `stdout`
 * (ignoring `stderr`) and returns `true` when any complete line parses to a
 * JSON object accepted by `isProgressEvent`.
 */
export function createJsonlProgressTracker(
  isProgressEvent: AgentProgressEventPredicate,
): (chunk: string, stream: 'stdout' | 'stderr') => boolean {
  let partial = '';
  return (chunk: string, stream: 'stdout' | 'stderr'): boolean => {
    if (stream !== 'stdout') return false;
    const lines = (partial + chunk).split('\n');
    partial = (lines.pop() ?? '').slice(-MAX_PARTIAL_LINE_BYTES);
    return lines.some((line) => {
      let parsed: unknown;
      try {
        parsed = JSON.parse(line);
      } catch {
        return false;
      }
      return isRecord(parsed) && isProgressEvent(parsed);
    });
  };
}
