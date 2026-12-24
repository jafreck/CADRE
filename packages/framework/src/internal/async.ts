/**
 * Abort-aware sleep utility shared across retry, rate-limit, launcher, and flow modules.
 */
export function abortableSleep(
  ms: number,
  signal?: AbortSignal,
  abortMessage = 'Sleep aborted',
): Promise<void> {
  if (ms <= 0) return Promise.resolve();
  if (signal?.aborted) {
    return Promise.reject(signal.reason ?? new Error(abortMessage));
  }
  return new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => {
      signal?.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    const onAbort = (): void => {
      clearTimeout(timer);
      reject(signal?.reason ?? new Error(abortMessage));
    };
    signal?.addEventListener('abort', onAbort, { once: true });
  });
}
