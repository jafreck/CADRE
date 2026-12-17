function abortError(signal) {
    if (signal?.reason instanceof Error)
        return signal.reason;
    const error = new Error('Priority worker pool aborted');
    error.name = 'AbortError';
    return error;
}
function releasedError() {
    return new Error('Priority worker lease has already been released');
}
function compareNumbers(a, b) {
    if (typeof a !== 'number' || typeof b !== 'number')
        return 0;
    if (Number.isNaN(a) || Number.isNaN(b))
        throw new RangeError('Numeric worker priorities must not be NaN');
    return a === b ? 0 : a < b ? -1 : 1;
}
/**
 * Bounded, abortable worker slots with stable priority admission and cooperative
 * yielding. Lower numeric priorities win by default; supply `compare` for
 * domain-specific keys. Work may share this pool across nested flows.
 */
export class PriorityWorkerPool {
    capacity;
    compare;
    queue = [];
    active = 0;
    constructor(options, compare) {
        const capacity = typeof options === 'number' ? options : options.capacity;
        this.capacity = capacity === Number.POSITIVE_INFINITY
            ? capacity
            : Number.isFinite(capacity) ? Math.max(1, Math.floor(capacity)) : 1;
        this.compare = (typeof options === 'number' ? compare : options.compare) ?? compareNumbers;
    }
    get activeCount() {
        return this.active;
    }
    get pendingCount() {
        return this.queue.length;
    }
    async acquire(priority, signal, onBeforeWait) {
        if (signal?.aborted)
            throw abortError(signal);
        if (this.active >= this.capacity && onBeforeWait) {
            await onBeforeWait();
            if (signal?.aborted)
                throw abortError(signal);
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
        let pending;
        const release = () => {
            if (released)
                return;
            released = true;
            if (held) {
                held = false;
                this.releaseSlot();
            }
            else if (pending) {
                pending.cancel(releasedError());
            }
        };
        const yieldTo = async (nextPriority, yieldSignal, yieldOnBeforeWait) => {
            if (released)
                throw releasedError();
            if (!held || yielding)
                throw new Error('Priority worker lease cannot yield while already yielding or not holding a slot');
            if (yieldSignal?.aborted) {
                release();
                throw abortError(yieldSignal);
            }
            const top = this.bestWaiter();
            if (!top || this.compare(nextPriority, top.priority) <= 0)
                return;
            yielding = true;
            try {
                if (yieldOnBeforeWait) {
                    try {
                        await yieldOnBeforeWait();
                    }
                    catch (error) {
                        release();
                        throw error;
                    }
                }
                if (released)
                    throw releasedError();
                if (yieldSignal?.aborted) {
                    release();
                    throw abortError(yieldSignal);
                }
                const topAfter = this.bestWaiter();
                if (!topAfter || this.compare(nextPriority, topAfter.priority) <= 0)
                    return;
                held = false;
                this.releaseSlot();
                pending = this.requestSlot(nextPriority, yieldSignal);
                try {
                    await pending.promise;
                    if (released)
                        throw releasedError();
                    if (yieldSignal?.aborted) {
                        released = true;
                        this.releaseSlot();
                        throw abortError(yieldSignal);
                    }
                    held = true;
                }
                finally {
                    pending = undefined;
                }
            }
            finally {
                yielding = false;
            }
        };
        return { yieldTo, release };
    }
    async run(priority, fn, signal) {
        const lease = await this.acquire(priority, signal);
        try {
            if (signal?.aborted)
                throw abortError(signal);
            return await fn();
        }
        finally {
            lease.release();
        }
    }
    requestSlot(priority, signal) {
        if (signal?.aborted)
            return { promise: Promise.reject(abortError(signal)), cancel: () => undefined };
        if (this.active < this.capacity) {
            this.active += 1;
            let cancelled = false;
            return {
                promise: Promise.resolve(),
                cancel: () => {
                    if (cancelled)
                        return;
                    cancelled = true;
                    this.releaseSlot();
                },
            };
        }
        let resolve;
        let reject;
        const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
        const waiter = {
            priority,
            granted: false,
            grant: () => {
                if (waiter.granted)
                    return;
                waiter.granted = true;
                if (signal && waiter.onAbort)
                    signal.removeEventListener('abort', waiter.onAbort);
                resolve();
            },
            abort: (error) => {
                if (waiter.granted)
                    return;
                const index = this.queue.indexOf(waiter);
                if (index < 0)
                    return;
                this.queue.splice(index, 1);
                if (signal && waiter.onAbort)
                    signal.removeEventListener('abort', waiter.onAbort);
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
    bestWaiter() {
        let best;
        for (const waiter of this.queue) {
            if (!best || this.compare(waiter.priority, best.priority) < 0)
                best = waiter;
        }
        return best;
    }
    releaseSlot() {
        while (this.queue.length > 0) {
            const next = this.bestWaiter();
            if (next.signal?.aborted) {
                next.abort(abortError(next.signal));
                continue;
            }
            this.queue.splice(this.queue.indexOf(next), 1);
            next.grant();
            return;
        }
        this.active -= 1;
    }
}
//# sourceMappingURL=priority-worker-pool.js.map