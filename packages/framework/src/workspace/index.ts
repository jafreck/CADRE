/**
 * `@cadre-dev/framework/workspace` — Git worktree provisioning, disposable
 * detached worktree pooling, and Copy-on-Write (CoW) commit & build-cache
 * seeding utilities.
 *
 * @module workspace
 */

export {
  GitWorktreeError,
  type AcquireWorktreeOptions,
  type GitWorktreeDiffEntry,
  type GitWorktreeProvisionerOptions,
  type GitWorktreeSession,
  type PrepareGitWorktreeOptions,
  type WorkspaceCacheSeedSpec,
  type WorktreeCheckoutStrategy,
  type WorktreeLease,
  type WorktreePoolOptions,
} from './types.js';

export { WorktreePool } from './worktree-pool.js';
export { PrivateWorktreePool, type PrivateWorktree, type PrivateWorktreePoolOptions } from './private-worktree-pool.js';

export { GitWorktreeProvisioner } from './git-worktree-provisioner.js';

export {
  CowSeedCache,
  cloneDirCow,
  computeCacheSeedKey,
  hashLockfiles,
  makeTreeRemovable,
  sanitizeClonedSeedTree,
  type CacheKeyInput,
  type CloneDirCowOptions,
  type CowSeedApplyOptions,
  type CowSeedPromoteOptions,
} from '../util/cow.js';
