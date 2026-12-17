/**
 * Disposable detached Git worktree pool with CoW commit-seed checkout
 * acceleration and immutable CoW build-cache seed store.
 *
 * All leases live strictly under `<stateDir>/worktrees/<runId>/<leaseId>/`.
 * Never prunes or mutates worktrees belonging to the operator or other runs.
 *
 * @module workspace/worktree-pool
 */
import * as childProcess from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { lstat, mkdir, readdir, readFile, realpath, rm } from 'node:fs/promises';
import { isAbsolute, join, relative, resolve, sep } from 'node:path';
import { promisify } from 'node:util';
import pLimit from 'p-limit';
import { CowSeedCache, makeTreeRemovable } from '../util/cow.js';
import { checkoutWorktreeWithCowSeed } from './git-worktree-provisioner.js';
function execFileAsync(file, args, options) {
    return promisify(childProcess.execFile)(file, args, options);
}
const ignore = () => undefined;
const emptyList = () => [];
async function safeLstat(p) {
    return lstat(p).catch(ignore);
}
async function safeReaddir(p) {
    return readdir(p).catch(emptyList);
}
async function safeRealpath(p) {
    return realpath(p).catch(ignore);
}
async function safeRm(p) {
    await rm(p, { recursive: true, force: true }).catch(ignore);
}
function isInside(root, candidate) {
    const rel = relative(root, candidate);
    return rel === '' || (rel !== '..' && !rel.startsWith(`..${sep}`) && !isAbsolute(rel));
}
export class WorktreePool {
    gitDir;
    stateDir;
    runId;
    runWorktreesDir;
    cacheSeedsDir;
    checkoutStrategy;
    activeLeases = new Set();
    gitWorktreeLock = pLimit(1);
    buildCache;
    checkoutSeedCache;
    constructor(options) {
        this.gitDir = resolve(options.gitDir);
        this.stateDir = resolve(options.stateDir);
        this.runId = options.runId;
        this.runWorktreesDir = join(this.stateDir, 'worktrees', this.runId);
        this.cacheSeedsDir = join(this.stateDir, 'cache-seeds');
        this.checkoutStrategy = options.checkoutStrategy ?? 'auto';
    }
    /**
     * Acquire a disposable detached Git worktree lease at `baseCommit` under
     * `<stateDir>/worktrees/<runId>/<leaseId>/`.
     */
    async acquire(baseCommit, options) {
        const leaseId = options?.leaseId ?? `lease-${randomUUID().slice(0, 12)}`;
        if (!/^[A-Za-z0-9._-]+$/.test(leaseId)) {
            throw new Error(`Invalid worktree leaseId: ${leaseId}`);
        }
        await mkdir(this.runWorktreesDir, { recursive: true, mode: 0o700 });
        const leaseRoot = join(this.runWorktreesDir, leaseId);
        const checkoutPath = join(leaseRoot, `wt-${leaseId}`);
        await mkdir(leaseRoot, { recursive: true, mode: 0o700 });
        this.activeLeases.add(leaseId);
        try {
            const checkoutSeedCache = await this.getCheckoutSeedCache(this.checkoutStrategy !== 'git-worktree');
            const checkoutResult = await checkoutWorktreeWithCowSeed({
                gitDir: this.gitDir,
                seedCache: checkoutSeedCache,
                commitRef: baseCommit,
                checkoutPath,
                mode: { kind: 'detach' },
                strategy: this.checkoutStrategy,
                worktreeLock: this.gitWorktreeLock,
            });
            const env = {};
            let cacheDir;
            if (options?.cacheSeed) {
                cacheDir = join(leaseRoot, 'cache', options.cacheSeed.seedSubdir);
                await mkdir(cacheDir, { recursive: true, mode: 0o700 });
                if (options.cacheKey) {
                    const buildCache = await this.getBuildCache(false);
                    const canonicalCacheDir = (await safeRealpath(cacheDir)) ?? resolve(cacheDir);
                    await buildCache.seedTo(options.cacheSeed.seedSubdir, options.cacheKey, canonicalCacheDir, options.cacheSeed.stripPaths !== undefined
                        ? { stripPaths: options.cacheSeed.stripPaths }
                        : undefined);
                }
                env[options.cacheSeed.envVar] = cacheDir;
            }
            let released = false;
            const release = async () => {
                if (released)
                    return;
                released = true;
                try {
                    await this.removeSingleWorktree(leaseRoot, checkoutPath);
                }
                finally {
                    this.activeLeases.delete(leaseId);
                }
            };
            return {
                leaseId,
                path: checkoutPath,
                leaseRoot,
                baseCommit,
                ...(cacheDir !== undefined ? { cacheDir } : {}),
                env,
                usedCowCheckout: checkoutResult.usedCowCheckout,
                release,
            };
        }
        catch (err) {
            this.activeLeases.delete(leaseId);
            await this.removeSingleWorktree(leaseRoot, checkoutPath).catch(ignore);
            throw err;
        }
    }
    /**
     * Promote a verified private cache directory into the immutable CoW cache
     * seed store. Sanitizes the cloned tree and strips lockfiles (e.g.
     * `.cargo-lock`) before publishing atomically.
     */
    async promoteSeed(sourceCacheDir, cacheKey, cacheSeed) {
        const buildCache = await this.getBuildCache(true);
        const canonicalSource = (await safeRealpath(sourceCacheDir)) ?? resolve(sourceCacheDir);
        return buildCache.promoteFrom(cacheSeed.seedSubdir, cacheKey, canonicalSource, cacheSeed.stripPaths !== undefined ? { stripPaths: cacheSeed.stripPaths } : undefined);
    }
    /**
     * Remove only orphaned leases inside `<stateDir>/worktrees/<runId>/` and
     * their matching admin entries under `<gitDir>/worktrees/`. Never prunes or
     * modifies operator worktrees or worktrees belonging to other runs.
     */
    async cleanupOrphans() {
        let removed = 0;
        // 1. Remove inactive lease directories inside `<stateDir>/worktrees/<runId>/`.
        for (const leaseId of await safeReaddir(this.runWorktreesDir)) {
            if (this.activeLeases.has(leaseId))
                continue;
            const leaseRoot = join(this.runWorktreesDir, leaseId);
            const uniquePath = join(leaseRoot, `wt-${leaseId}`);
            const checkoutPath = (await safeLstat(uniquePath)) ? uniquePath : join(leaseRoot, 'tree');
            await this.removeSingleWorktree(leaseRoot, checkoutPath);
            removed += 1;
        }
        // 2. Clean up stale `<gitDir>/worktrees/<name>` admin dirs pointing strictly
        //    into `<stateDir>/worktrees/<runId>/` for non-active leases.
        await this.gitWorktreeLock(async () => {
            const realRunDir = (await safeRealpath(this.runWorktreesDir)) ?? this.runWorktreesDir;
            const adminRoot = join(this.gitDir, 'worktrees');
            for (const name of await safeReaddir(adminRoot)) {
                const adminDir = join(adminRoot, name);
                const rawPointer = await readFile(join(adminDir, 'gitdir'), 'utf-8').catch(ignore);
                if (!rawPointer)
                    continue;
                const target = resolve(adminDir, rawPointer.trim());
                if (!isInside(this.runWorktreesDir, target) && !isInside(realRunDir, target)) {
                    continue; // Belongs to operator or another run — NEVER touch.
                }
                const rel = isInside(realRunDir, target)
                    ? relative(realRunDir, target)
                    : relative(this.runWorktreesDir, target);
                const leaseId = rel.split(sep)[0];
                if (leaseId && this.activeLeases.has(leaseId))
                    continue;
                await makeTreeRemovable(adminDir);
                await safeRm(adminDir);
                removed += 1;
            }
        });
        return removed;
    }
    // ─── Internal Helpers ─────────────────────────────────────────────────────
    async getBuildCache(createIfMissing) {
        if (createIfMissing) {
            await mkdir(this.cacheSeedsDir, { recursive: true, mode: 0o700 });
        }
        const canonicalRoot = (await safeRealpath(this.cacheSeedsDir)) ?? this.cacheSeedsDir;
        if (!this.buildCache || this.buildCache.rootDir !== canonicalRoot) {
            this.buildCache = new CowSeedCache(canonicalRoot);
        }
        return this.buildCache;
    }
    async getCheckoutSeedCache(createIfMissing) {
        const checkoutSeedsDir = join(this.stateDir, 'checkout-seeds');
        if (createIfMissing) {
            await mkdir(checkoutSeedsDir, { recursive: true, mode: 0o700 });
        }
        const canonicalRoot = (await safeRealpath(checkoutSeedsDir)) ?? checkoutSeedsDir;
        if (!this.checkoutSeedCache || this.checkoutSeedCache.rootDir !== canonicalRoot) {
            this.checkoutSeedCache = new CowSeedCache(canonicalRoot);
        }
        return this.checkoutSeedCache;
    }
    async removeSingleWorktree(leaseRoot, checkoutPath) {
        if (!isInside(this.runWorktreesDir, leaseRoot)) {
            throw new Error(`Refusing to remove worktree outside run pool: ${leaseRoot}`);
        }
        await this.gitWorktreeLock(async () => {
            await makeTreeRemovable(checkoutPath).catch(ignore);
            await this.runGit(['worktree', 'remove', '--force', checkoutPath]).catch(ignore);
            const realLeaseRoot = (await safeRealpath(leaseRoot)) ?? leaseRoot;
            const adminRoot = join(this.gitDir, 'worktrees');
            for (const name of await safeReaddir(adminRoot)) {
                const adminDir = join(adminRoot, name);
                const pointer = await readFile(join(adminDir, 'gitdir'), 'utf-8').catch(ignore);
                if (!pointer)
                    continue;
                const target = resolve(adminDir, pointer.trim());
                if (isInside(leaseRoot, target) || isInside(realLeaseRoot, target)) {
                    await makeTreeRemovable(adminDir);
                    await safeRm(adminDir);
                }
            }
        });
        await makeTreeRemovable(leaseRoot);
        await safeRm(leaseRoot);
    }
    async runGit(args) {
        const env = {
            ...process.env,
            GIT_CONFIG_GLOBAL: '/dev/null',
            GIT_CONFIG_NOSYSTEM: '1',
            GIT_OPTIONAL_LOCKS: '0',
            GIT_TERMINAL_PROMPT: '0',
        };
        const { stdout } = await execFileAsync('git', [`--git-dir=${this.gitDir}`, ...args], {
            env,
            encoding: 'utf-8',
        });
        return stdout;
    }
}
//# sourceMappingURL=worktree-pool.js.map