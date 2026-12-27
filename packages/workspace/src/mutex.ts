/**
 * Minimal zero-dependency async mutex for serializing per-key filesystem and Git operations.
 *
 * @module workspace/mutex
 */

export type SerialRunner = <T>(fn: () => Promise<T>) => Promise<T>;

export function createMutex(): SerialRunner {
  let tail: Promise<void> = Promise.resolve();
  return <T>(fn: () => Promise<T>): Promise<T> => {
    const run = tail.then(fn, fn);
    tail = run.then(() => undefined, () => undefined);
    return run;
  };
}
