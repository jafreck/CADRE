/**
 * `@cadre-dev/framework/workspace` — Git worktree provisioning, disposable
 * detached worktree pooling, and Copy-on-Write (CoW) commit & build-cache
 * seeding utilities.
 *
 * @module workspace
 */
export { GitWorktreeError, } from './types.js';
export { WorktreePool } from './worktree-pool.js';
export { GitWorktreeProvisioner } from './git-worktree-provisioner.js';
export { CowSeedCache, cloneDirCow, computeCacheSeedKey, hashLockfiles, makeTreeRemovable, sanitizeClonedSeedTree, } from '../util/cow.js';
//# sourceMappingURL=index.js.map