/**
 * Internal named-lane priority queue with head-of-line multi-slot reservation
 * and atomic batch submission/handoff.
 *
 * @module graph/lane-pool
 */

import type { DagNodeMetrics, ReadyTaskComparator, ReadyTaskInfo, SchedulerOptions } from './types.js';

export interface SlotLease {
  release(): void;
}

export interface LaneWaiter {
  readonly lane: string;
  readonly slots: number;
  info: ReadyTaskInfo;
  exactTail?: bigint;
  exactWeight?: bigint;
  readonly signal: AbortSignal;
  onAbort?: () => void;
  granted: boolean;
  grant(): void;
  abort(error: Error): void;
}

export interface LaneState {
  readonly capacity: number;
  activeSlots: number;
  batchDepth: number;
  readonly waiters: LaneWaiter[];
}

export function normalizeCapacity(value: number | undefined): number {
  if (value === undefined || value === Number.POSITIVE_INFINITY) return Number.POSITIVE_INFINITY;
  if (!Number.isFinite(value) || value < 1) {
    throw new RangeError(`Scheduler lane capacity must be >= 1 or Infinity (received ${value})`);
  }
  return Math.floor(value);
}

export function abortError(signal: AbortSignal): Error {
  if (signal.reason instanceof Error) return signal.reason;
  const err = new Error('Scheduler operation aborted');
  err.name = 'AbortError';
  return err;
}

export function compareWaiters(
  a: LaneWaiter,
  b: LaneWaiter,
  custom?: ReadyTaskComparator,
): number {
  if (custom) {
    const cmp = custom(a.info, b.info);
    if (cmp !== 0) return cmp;
    return a.info.declarationOrder - b.info.declarationOrder;
  }
  if (
    a.info.graphId === b.info.graphId
    && a.exactTail !== undefined
    && b.exactTail !== undefined
    && a.exactTail !== b.exactTail
  ) {
    return a.exactTail > b.exactTail ? -1 : 1;
  }
  const tailDiff = b.info.metrics.criticalPathTail - a.info.metrics.criticalPathTail;
  if (tailDiff !== 0) return tailDiff < 0 ? -1 : 1;
  const serialDiff = b.info.metrics.remainingSerialSteps - a.info.metrics.remainingSerialSteps;
  if (serialDiff !== 0) return serialDiff;
  const downDiff = b.info.metrics.downstreamCount - a.info.metrics.downstreamCount;
  if (downDiff !== 0) return downDiff;
  if (
    a.info.graphId === b.info.graphId
    && a.exactWeight !== undefined
    && b.exactWeight !== undefined
    && a.exactWeight !== b.exactWeight
  ) {
    return a.exactWeight > b.exactWeight ? -1 : 1;
  }
  const weightDiff = b.info.weight - a.info.weight;
  if (weightDiff !== 0) return weightDiff < 0 ? -1 : 1;
  return a.info.declarationOrder - b.info.declarationOrder;
}

export class LanePool {
  private readonly lanes = new Map<string, LaneState>();
  private readonly compareReady?: ReadyTaskComparator;
  private externalSeq = 0;

  constructor(options: SchedulerOptions = {}) {
    this.compareReady = options.compareReady;
    if (options.lanes && Object.keys(options.lanes).length > 0) {
      for (const [name, cap] of Object.entries(options.lanes)) {
        this.lanes.set(name, {
          capacity: normalizeCapacity(cap),
          activeSlots: 0,
          batchDepth: 0,
          waiters: [],
        });
      }
      if (!this.lanes.has('default')) {
        this.lanes.set('default', {
          capacity: normalizeCapacity(options.concurrency),
          activeSlots: 0,
          batchDepth: 0,
          waiters: [],
        });
      }
    } else {
      this.lanes.set('default', {
        capacity: normalizeCapacity(options.concurrency),
        activeSlots: 0,
        batchDepth: 0,
        waiters: [],
      });
    }
  }

  getLane(name: string): LaneState {
    const lane = this.lanes.get(name);
    if (!lane) {
      throw new Error(`Unknown scheduler lane '${name}'. Configured lanes: ${[...this.lanes.keys()].join(', ')}`);
    }
    return lane;
  }

  getLaneStats(lane = 'default'): { readonly capacity: number; readonly activeSlots: number; readonly queued: number } {
    const state = this.getLane(lane);
    return {
      capacity: state.capacity,
      activeSlots: state.activeSlots,
      queued: state.waiters.length,
    };
  }

  async acquireSlot(options?: {
    readonly lane?: string;
    readonly weight?: number;
    readonly slots?: number;
    readonly signal?: AbortSignal;
  }): Promise<SlotLease> {
    const laneName = options?.lane ?? 'default';
    const lane = this.getLane(laneName);
    const slots = options?.slots ?? 1;
    const weight = options?.weight ?? 1;
    if (!Number.isInteger(slots) || slots < 1 || slots > lane.capacity) {
      throw new RangeError(`Requested slots (${slots}) must be an integer in [1, ${lane.capacity}]`);
    }
    const signal = options?.signal ?? new AbortController().signal;
    if (signal.aborted) throw abortError(signal);

    const metrics: DagNodeMetrics = {
      weight,
      criticalPathTail: weight,
      remainingSerialSteps: 1,
      downstreamIds: [],
      downstreamCount: 0,
    };
    const info: ReadyTaskInfo = {
      graphId: '__external__',
      nodeId: `slot-${++this.externalSeq}`,
      executionPath: `__external__/slot-${this.externalSeq}`,
      lane: laneName,
      slots,
      weight,
      metrics,
      declarationOrder: this.externalSeq,
    };
    await this.enqueueWaiter(lane, { slots, info, signal });
    let released = false;
    return {
      release: () => {
        if (released) return;
        released = true;
        lane.activeSlots -= slots;
        this.drainLane(lane);
      },
    };
  }

  async runSlot<T>(
    fn: () => T | Promise<T>,
    options?: { readonly lane?: string; readonly weight?: number; readonly slots?: number; readonly signal?: AbortSignal },
  ): Promise<T> {
    const lease = await this.acquireSlot(options);
    try {
      return await fn();
    } finally {
      lease.release();
    }
  }

  enqueueWaiter(
    lane: LaneState,
    params: {
      readonly slots: number;
      readonly info: ReadyTaskInfo;
      readonly exactTail?: bigint;
      readonly exactWeight?: bigint;
      readonly signal: AbortSignal;
      readonly onCreated?: (waiter: LaneWaiter) => void;
    },
  ): Promise<void> {
    if (params.signal.aborted) return Promise.reject(abortError(params.signal));
    if (
      lane.batchDepth === 0
      && lane.waiters.length === 0
      && lane.activeSlots + params.slots <= lane.capacity
    ) {
      lane.activeSlots += params.slots;
      return Promise.resolve();
    }

    return new Promise<void>((resolve, reject) => {
      const waiter: LaneWaiter = {
        lane: params.info.lane,
        slots: params.slots,
        info: params.info,
        exactTail: params.exactTail,
        exactWeight: params.exactWeight,
        signal: params.signal,
        granted: false,
        grant: () => {
          if (waiter.granted) return;
          waiter.granted = true;
          if (waiter.onAbort) params.signal.removeEventListener('abort', waiter.onAbort);
          resolve();
        },
        abort: (error: Error) => {
          if (waiter.granted) return;
          const idx = lane.waiters.indexOf(waiter);
          if (idx >= 0) lane.waiters.splice(idx, 1);
          if (waiter.onAbort) params.signal.removeEventListener('abort', waiter.onAbort);
          reject(error);
        },
      };
      waiter.onAbort = () => waiter.abort(abortError(params.signal));
      params.signal.addEventListener('abort', waiter.onAbort, { once: true });
      lane.waiters.push(waiter);
      params.onCreated?.(waiter);
      if (lane.batchDepth === 0) {
        this.drainLane(lane);
      }
    });
  }

  drainLane(lane: LaneState): void {
    if (lane.batchDepth > 0) return;
    while (lane.waiters.length > 0 && lane.activeSlots < lane.capacity) {
      let bestIdx = -1;
      for (let i = 0; i < lane.waiters.length; i++) {
        const candidate = lane.waiters[i]!;
        if (candidate.signal.aborted) {
          candidate.abort(abortError(candidate.signal));
          i -= 1;
          continue;
        }
        if (bestIdx === -1 || compareWaiters(candidate, lane.waiters[bestIdx]!, this.compareReady) < 0) {
          bestIdx = i;
        }
      }
      if (bestIdx === -1) break;
      // Head-of-line reservation: if the highest-priority waiter needs more slots
      // than currently available, wait for running slots to drain rather than
      // starving it with lower-priority 1-slot backfill.
      if (lane.activeSlots + lane.waiters[bestIdx]!.slots > lane.capacity) break;
      const next = lane.waiters.splice(bestIdx, 1)[0]!;
      lane.activeSlots += next.slots;
      next.grant();
    }
  }
}
