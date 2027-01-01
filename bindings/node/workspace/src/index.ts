// @cadre-dev/workspace — Rust-backed Copy-on-Write seed caches and isolated Git workspaces

export {
  CowFs,
  SeedCache,
  type CacheKeyInput,
  type CloneOptions,
  type CloneOutcome,
  type ReflinkMode,
  type SeedApplyOptions,
  type SeedPromoteOptions,
} from './cow.js';
export {
  GitWorkspace,
  WorkspaceLease,
  type CheckoutMode,
  type CheckoutStrategy,
  type CommitAuthor,
  type CommitChangesOptions,
  type DisposeOptions,
  type GitWorkspaceConfig,
  type PruneOrphansOptions,
  type SeedSpec,
  type WorkspaceTimeoutPolicy,
} from './workspace.js';
export {
  WorkspaceError,
  type WorkspaceErrorCode,
  type WorkspaceErrorOptions,
} from './errors.js';
