/**
 * Disposable detached Git worktree pool with CoW commit-seed checkout
 * acceleration and immutable CoW build-cache seed store.
 *
 * All leases live strictly under `<stateDir>/worktrees/<runId>/<leaseId>/`.
 * Never prunes or mutates worktrees belonging to the operator or other runs.
 *
 * @module workspace/worktree-pool
 */
import type { AcquireWorktreeOptions, WorkspaceCacheSeedSpec, WorktreeCheckoutStrategy, WorktreeLease, WorktreePoolOptions } from './types.js';
export declare class WorktreePool {
    readonly gitDir: string;
    readonly stateDir: string;
    readonly runId: string;
    readonly runWorktreesDir: string;
    readonly cacheSeedsDir: string;
    readonly checkoutStrategy: WorktreeCheckoutStrategy;
    private readonly activeLeases;
    private readonly gitWorktreeLock;
    private buildCache;
    private checkoutSeedCache;
    constructor(options: WorktreePoolOptions);
    /**
     * Acquire a disposable detached Git worktree lease at `baseCommit` under
     * `<stateDir>/worktrees/<runId>/<leaseId>/`.
     */
    acquire(baseCommit: string, options?: AcquireWorktreeOptions): Promise<WorktreeLease>;
    /**
     * Promote a verified private cache directory into the immutable CoW cache
     * seed store. Sanitizes the cloned tree and strips lockfiles (e.g.
     * `.cargo-lock`) before publishing atomically.
     */
    promoteSeed(sourceCacheDir: string, cacheKey: string, cacheSeed: WorkspaceCacheSeedSpec): Promise<boolean>;
    /**
     * Remove only orphaned leases inside `<stateDir>/worktrees/<runId>/` and
     * their matching admin entries under `<gitDir>/worktrees/`. Never prunes or
     * modifies operator worktrees or worktrees belonging to other runs.
     */
    cleanupOrphans(): Promise<number>;
    private getBuildCache;
    private getCheckoutSeedCache;
    private removeSingleWorktree;
    private runGit;
}
//# sourceMappingURL=worktree-pool.d.ts.map