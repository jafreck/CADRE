export type PriorityComparator<TPriority> = (a: TPriority, b: TPriority) => number;
export interface PriorityWorkerPoolOptions<TPriority = number> {
    readonly capacity: number;
    /** Negative means `a` is higher priority; equal priorities retain FIFO order. */
    readonly compare?: PriorityComparator<TPriority>;
}
export interface PriorityWorkerLease<TPriority = number> {
    /** Keep the slot unless a strictly higher-priority waiter is queued. */
    yieldTo(nextPriority: TPriority, signal?: AbortSignal, onBeforeWait?: () => void | Promise<void>): Promise<void>;
    /** Release the slot, including any pending reacquisition. Safe to call repeatedly. */
    release(): void;
}
/**
 * Bounded, abortable worker slots with stable priority admission and cooperative
 * yielding. Lower numeric priorities win by default; supply `compare` for
 * domain-specific keys. Work may share this pool across nested flows.
 */
export declare class PriorityWorkerPool<TPriority = number> {
    private readonly capacity;
    private readonly compare;
    private readonly queue;
    private active;
    constructor(options: PriorityWorkerPoolOptions<TPriority> | number, compare?: PriorityComparator<TPriority>);
    get activeCount(): number;
    get pendingCount(): number;
    acquire(priority: TPriority, signal?: AbortSignal, onBeforeWait?: () => void | Promise<void>): Promise<PriorityWorkerLease<TPriority>>;
    run<T>(priority: TPriority, fn: () => T | Promise<T>, signal?: AbortSignal): Promise<T>;
    private requestSlot;
    private bestWaiter;
    private releaseSlot;
}
//# sourceMappingURL=priority-worker-pool.d.ts.map