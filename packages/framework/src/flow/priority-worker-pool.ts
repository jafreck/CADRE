export type PriorityComparator<TPriority> = (a: TPriority, b: TPriority) => number;

export interface PriorityWorkerPoolOptions<TPriority = number> {
  readonly capacity: number;
  /** Negative means `a` is higher priority; equal priorities retain FIFO order. */
  readonly compare?: PriorityComparator<TPriority>;
}

export interface PriorityWorkerLease<TPriority = number> {
  /** Keep the slot unless a strictly higher-priority waiter is queued. */
  yieldTo(
    nextPriority: TPriority,
    signal?: AbortSignal,
    onBeforeWait?: () => void | Promise<void>,
  ): Promise<void>;
  /** Release the slot, including any pending reacquisition. Safe to call repeatedly. */
  release(): void;
}

interface Waiter<TPriority> {
  readonly priority: TPriority;
  readonly grant: () => void;
  readonly abort: (error: Error) => void;
  readonly signal?: AbortSignal;
  onAbort?: () => void;
  granted: boolean;
}

interface SlotRequest {
  readonly promise: Promise<void>;
  readonly cancel: (error: Error) => void;
}

function abortError(signal?: AbortSignal): Error {
  if (signal?.reason instanceof Error) return signal.reason;
  const error = new Error('Priority worker pool aborted');
  error.name = 'AbortError';
  return error;
}

function releasedError(): Error {
  return new Error('Priority worker lease has already been released');
}

function compareNumbers(a: unknown, b: unknown): number {
  if (typeof a !== 'number' || typeof b !== 'number') return 0;
  if (Number.isNaN(a) || Number.isNaN(b)) throw new RangeError('Numeric worker priorities must not be NaN');
  return a === b ? 0 : a < b ? -1 : 1;
}

// Public method `batchAdmission` lets flow schedulers publish a dependency
// frontier before granting slots back to existing waiters.

/**
 * Bounded, abortable worker slots with stable priority admission and cooperative
 * yielding. Lower numeric priorities win by default; supply `compare` for
 * domain-specific keys. Work may share this pool across nested flows.
 */
export class PriorityWorkerPool<TPriority = number> {
  private readonly capacity: number;
  private readonly compare: PriorityComparator<TPriority>;
  private readonly queue: Waiter<TPriority>[] = [];
  private active = 0;
  private batchDepth = 0;

  constructor(options: PriorityWorkerPoolOptions<TPriority> | number, compare?: PriorityComparator<TPriority>) {
    const capacity = typeof options === 'number' ? options : options.capacity;
    this.capacity = capacity === Number.POSITIVE_INFINITY
      ? capacity
      : Number.isFinite(capacity) ? Math.max(1, Math.floor(capacity)) : 1;
    this.compare = (typeof options === 'number' ? compare : options.compare) ?? compareNumbers;
  }

  get activeCount(): number {
    return this.active;
  }

  get pendingCount(): number {
    return this.queue.length;
  }

  async acquire(
    priority: TPriority,
    signal?: AbortSignal,
    onBeforeWait?: () => void | Promise<void>,
  ): Promise<PriorityWorkerLease<TPriority>> {
    if (signal?.aborted) throw abortError(signal);
    if (this.active >= this.capacity && onBeforeWait) {
      await onBeforeWait();
      if (signal?.aborted) throw abortError(signal);
    }

    const request = this.requestSlot(priority, signal);
    await request.promise;
    if (signal?.aborted) {
      this.releaseSlot();
      throw abortError(signal);
    }

    let held = true;
    let released = false;
    let yielding = false;
    let pending: SlotRequest | undefined;

    const release = (): void => {
      if (released) return;
      released = true;
      if (held) {
        held = false;
        this.releaseSlot();
      } else if (pending) {
        pending.cancel(releasedError());
      }
    };

    const yieldTo = async (
      nextPriority: TPriority,
      yieldSignal?: AbortSignal,
      yieldOnBeforeWait?: () => void | Promise<void>,
    ): Promise<void> => {
      if (released) throw releasedError();
      if (!held || yielding) throw new Error('Priority worker lease cannot yield while already yielding or not holding a slot');
      if (yieldSignal?.aborted) {
        release();
        throw abortError(yieldSignal);
      }

      const top = this.bestWaiter();
      if (!top || this.compare(nextPriority, top.priority) <= 0) return;

      yielding = true;
      try {
        if (yieldOnBeforeWait) {
          try {
            await yieldOnBeforeWait();
          } catch (error) {
            release();
            throw error;
          }
        }
        if (released) throw releasedError();
        if (yieldSignal?.aborted) {
          release();
          throw abortError(yieldSignal);
        }

        const topAfter = this.bestWaiter();
        if (!topAfter || this.compare(nextPriority, topAfter.priority) <= 0) return;

        held = false;
        this.releaseSlot();
        pending = this.requestSlot(nextPriority, yieldSignal);
        try {
          await pending.promise;
          if (released) throw releasedError();
          if (yieldSignal?.aborted) {
            released = true;
            this.releaseSlot();
            throw abortError(yieldSignal);
          }
          held = true;
        } finally {
          pending = undefined;
        }
      } finally {
        yielding = false;
      }
    };

    return { yieldTo, release };
  }

  async run<T>(
    priority: TPriority,
    fn: () => T | Promise<T>,
    signal?: AbortSignal,
  ): Promise<T> {
    const lease = await this.acquire(priority, signal);
    try {
      if (signal?.aborted) throw abortError(signal);
      return await fn();
    } finally {
      lease.release();
    }
  }

  /**
   * Defer slot draining while submitting a batch of ready requests so newly
   * ready higher-priority work competes fairly with existing waiters.
   */
  batchAdmission(submit: () => void): void {
    this.batchDepth += 1;
    try {
      submit();
    } finally {
      this.batchDepth -= 1;
      this.drain();
    }
  }

  private requestSlot(priority: TPriority, signal?: AbortSignal): SlotRequest {
    if (signal?.aborted) return { promise: Promise.reject(abortError(signal)), cancel: () => undefined };
    if (this.batchDepth === 0 && this.active < this.capacity) {
      this.active += 1;
      let cancelled = false;
      return {
        promise: Promise.resolve(),
        cancel: () => {
          if (cancelled) return;
          cancelled = true;
          this.releaseSlot();
        },
      };
    }

    let resolve!: () => void;
    let reject!: (error: Error) => void;
    const promise = new Promise<void>((res, rej) => { resolve = res; reject = rej; });
    const waiter: Waiter<TPriority> = {
      priority,
      granted: false,
      grant: () => {
        if (waiter.granted) return;
        waiter.granted = true;
        if (signal && waiter.onAbort) signal.removeEventListener('abort', waiter.onAbort);
        resolve();
      },
      abort: (error) => {
        if (waiter.granted) return;
        const index = this.queue.indexOf(waiter);
        if (index < 0) return;
        this.queue.splice(index, 1);
        if (signal && waiter.onAbort) signal.removeEventListener('abort', waiter.onAbort);
        reject(error);
      },
      ...(signal ? { signal } : {}),
    };
    if (signal) {
      waiter.onAbort = () => waiter.abort(abortError(signal));
      signal.addEventListener('abort', waiter.onAbort, { once: true });
    }
    this.queue.push(waiter);

    return {
      promise,
      cancel: (error) => {
        if (waiter.granted) {
          this.releaseSlot();
          return;
        }
        waiter.abort(error);
      },
    };
  }

  private bestWaiter(): Waiter<TPriority> | undefined {
    let best: Waiter<TPriority> | undefined;
    for (const waiter of this.queue) {
      if (!best || this.compare(waiter.priority, best.priority) < 0) best = waiter;
    }
    return best;
  }

  private releaseSlot(): void {
    this.active -= 1;
    this.drain();
  }

  private drain(): void {
    while (this.batchDepth === 0 && this.active < this.capacity && this.queue.length > 0) {
      const next = this.bestWaiter()!;
      if (next.signal?.aborted) {
        next.abort(abortError(next.signal));
        continue;
      }
      this.queue.splice(this.queue.indexOf(next), 1);
      this.active += 1;
      next.grant();
    }
  }
}
