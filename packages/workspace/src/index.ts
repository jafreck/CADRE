// @cadre-dev/workspace — Git worktree management and CoW seed caching

export {
  WorktreeManager,
  type WorktreeCheckoutStrategy,
  type WorkspaceCacheSeedSpec,
  type WorktreeManagerOptions,
  type DetachedLeaseOptions,
  type WorktreeLease,
  type BranchWorktreeOptions,
  type BranchWorktreeSession,
  type PrivateWorktree,
  type PruneOrphansOptions,
  type WorktreeDisposeOptions,
} from './worktree-manager.js';

export {
  CowSeedCache,
  cloneDirCow,
  sanitizeClonedSeedTree,
  hasDisallowedSeedEntries,
  makeTreeRemovable,
  assertCanonicalRealDir,
  computeCacheSeedKey,
  hashLockfiles,
  type CloneDirCowOptions,
  type CacheKeyInput,
  type CowSeedPromoteOptions,
  type CowSeedApplyOptions,
} from './cow.js';

export {
  GitWorktreeError,
  runGitInCwd,
  runGitWithGitDir,
  runGitStatusCode,
  canonicalPath,
} from './git.js';
