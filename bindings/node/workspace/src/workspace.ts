import {
  native,
  type NativeCheckoutMode,
  type NativeCommitAuthor,
  type NativeGitWorkspace,
  type NativeGitWorkspaceConfig,
  type NativeSeedSpec,
  type NativeTimeoutPolicy,
  type NativeWorkspaceLease,
} from '@cadre-dev/native';
import { bridgeWorkspaceSignal } from './cow.js';
import { toWorkspaceError } from './errors.js';

/** Strategy used to populate a Git worktree working tree. */
export type CheckoutStrategy = 'auto' | 'cow-seed' | 'git-worktree';

/** Git commit author identity. */
export interface CommitAuthor {
  readonly name: string;
  readonly email: string;
}

/** Optional build-cache seed hydrated alongside a checked-out workspace lease. */
export interface SeedSpec {
  readonly namespace: string;
  readonly key: string;
  readonly envVar?: string;
  readonly stripPaths?: readonly string[];
}

/** Unified discriminated checkout mode accepted by [`GitWorkspace.checkout`]. */
export type CheckoutMode =
  | {
      readonly mode: 'detached';
      readonly commit: string;
      readonly leaseId?: string;
      readonly seed?: SeedSpec;
    }
  | {
      readonly mode: 'branch';
      readonly name: string;
      readonly baseRef?: string;
      readonly resume?: boolean;
      readonly worktreePath?: string;
      readonly seed?: SeedSpec;
    }
  | {
      readonly mode: 'isolatedCommit';
      readonly commit: string;
      readonly seed?: SeedSpec;
    };

/** Timeout configuration applied to Git subprocesses. */
export interface WorkspaceTimeoutPolicy {
  readonly totalMs?: number;
  readonly inactivityMs?: number;
  readonly progressMs?: number;
}

/** Configuration for [`GitWorkspace`]. */
export interface GitWorkspaceConfig {
  /** Path to the source Git repository working tree or bare `.git` directory. */
  readonly repoRoot: string;
  /** Persistent state directory where OS lockfiles, worktrees, and seed caches live. */
  readonly stateDir: string;
  /** Optional explicit directory under which run worktrees are created. */
  readonly worktreesRoot?: string;
  /** Run identifier isolating sibling runs under `<stateDir>/worktrees/<runId>`. */
  readonly runId?: string;
  /** Worktree checkout acceleration strategy (default: `"auto"`). */
  readonly checkoutStrategy?: CheckoutStrategy;
  /** Optional custom build-cache seed store directory. */
  readonly buildSeedCacheRoot?: string;
  /** Default commit author for [`WorkspaceLease.commitChanges`]. */
  readonly defaultAuthor?: CommitAuthor;
  /** Timeout policy applied to `git` subprocesses. */
  readonly gitTimeout?: WorkspaceTimeoutPolicy;
  /** Timeout in milliseconds applied to copy-on-write clone operations. */
  readonly cowTimeoutMs?: number;
  /** Optional cooperative cancellation signal propagated to locks, CoW, and git operations. */
  readonly signal?: AbortSignal;
}

/** Options controlling [`GitWorkspace.pruneOrphans`]. */
export interface PruneOrphansOptions {
  /** Also remove `branch-*` worktree directories (default: `false`). */
  readonly includeBranches?: boolean;
  /** Optional minimum age in milliseconds before pruning an orphan directory. */
  readonly maxAgeMs?: number;
}

/** Options controlling [`GitWorkspace.dispose`]. */
export interface DisposeOptions {
  /** Also remove persistent seed caches (`checkout-seeds/`, `cache-seeds/`) and lockfiles. */
  readonly removeSeeds?: boolean;
}

/** Options controlling [`WorkspaceLease.commitChanges`]. */
export interface CommitChangesOptions {
  readonly author?: CommitAuthor;
  readonly excludePaths?: readonly string[];
}

function toNativeSeedSpec(spec?: SeedSpec): NativeSeedSpec | undefined {
  if (!spec) return undefined;
  return {
    namespace: spec.namespace,
    key: spec.key,
    ...(spec.envVar !== undefined ? { envVar: spec.envVar } : {}),
    ...(spec.stripPaths !== undefined ? { stripPaths: [...spec.stripPaths] } : {}),
  };
}

function fromNativeSeedSpec(spec?: NativeSeedSpec): SeedSpec | undefined {
  if (!spec) return undefined;
  return {
    namespace: spec.namespace,
    key: spec.key,
    ...(spec.envVar !== undefined ? { envVar: spec.envVar } : {}),
    ...(spec.stripPaths !== undefined ? { stripPaths: Object.freeze([...spec.stripPaths]) } : {}),
  };
}

function toNativeCheckoutMode(mode: CheckoutMode): NativeCheckoutMode {
  const seed = toNativeSeedSpec(mode.seed);
  if (mode.mode === 'detached') {
    return {
      mode: 'detached',
      commit: mode.commit,
      ...(mode.leaseId !== undefined ? { leaseId: mode.leaseId } : {}),
      ...(seed !== undefined ? { seed } : {}),
    };
  }
  if (mode.mode === 'branch') {
    return {
      mode: 'branch',
      name: mode.name,
      ...(mode.baseRef !== undefined ? { baseRef: mode.baseRef } : {}),
      ...(mode.resume !== undefined ? { resume: mode.resume } : {}),
      ...(mode.worktreePath !== undefined ? { worktreePath: mode.worktreePath } : {}),
      ...(seed !== undefined ? { seed } : {}),
    };
  }
  return {
    mode: 'isolatedCommit',
    commit: mode.commit,
    ...(seed !== undefined ? { seed } : {}),
  };
}

function fromNativeCheckoutMode(raw: NativeCheckoutMode): CheckoutMode {
  const seed = fromNativeSeedSpec(raw.seed);
  if (raw.mode === 'branch') {
    return {
      mode: 'branch',
      name: raw.name ?? '',
      ...(raw.baseRef !== undefined ? { baseRef: raw.baseRef } : {}),
      ...(raw.resume !== undefined ? { resume: raw.resume } : {}),
      ...(raw.worktreePath !== undefined ? { worktreePath: raw.worktreePath } : {}),
      ...(seed !== undefined ? { seed } : {}),
    };
  }
  if (raw.mode === 'isolatedCommit') {
    return {
      mode: 'isolatedCommit',
      commit: raw.commit ?? '',
      ...(seed !== undefined ? { seed } : {}),
    };
  }
  return {
    mode: 'detached',
    commit: raw.commit ?? '',
    ...(raw.leaseId !== undefined ? { leaseId: raw.leaseId } : {}),
    ...(seed !== undefined ? { seed } : {}),
  };
}

/**
 * RAII handle owning a checked-out Git worktree or isolated single-commit repository.
 *
 * Implements `AsyncDisposable` (`await using lease = await workspace.checkout(...)`)
 * for deterministic async cleanup.
 */
export class WorkspaceLease implements AsyncDisposable {
  readonly #native: NativeWorkspaceLease;
  readonly #mode: CheckoutMode;

  constructor(nativeLease: NativeWorkspaceLease) {
    this.#native = nativeLease;
    this.#mode = Object.freeze(fromNativeCheckoutMode(nativeLease.mode));
  }

  /** Unique identifier for this lease. */
  get leaseId(): string {
    return this.#native.leaseId;
  }

  /** Working tree directory path. */
  get path(): string {
    return this.#native.path;
  }

  /** Enclosing lease root directory. */
  get leaseRoot(): string {
    return this.#native.leaseRoot;
  }

  /** Checkout mode used to provision this lease. */
  get mode(): CheckoutMode {
    return this.#mode;
  }

  /** Resolved commit SHA that this checkout started from. */
  get baseCommit(): string {
    return this.#native.baseCommit;
  }

  /** Whether copy-on-write commit-seed acceleration was used. */
  get usedCowCheckout(): boolean {
    return this.#native.usedCowCheckout;
  }

  /** Optional hydrated build-cache directory associated with this lease. */
  get cacheDir(): string | undefined {
    return this.#native.cacheDir ?? undefined;
  }

  /** Environment variables exported for this lease (e.g. build-cache env var). */
  get env(): Readonly<Record<string, string>> {
    return Object.freeze({ ...this.#native.env });
  }

  /** Whether `release()` or `persist()` has already been called. */
  get isReleased(): boolean {
    return this.#native.isReleased;
  }

  /**
   * Verify `.git` pointer integrity (and shallow/alternates isolation for `isolatedCommit`),
   * throwing `WorkspaceError` with `code: "WORKSPACE_TAMPER_DETECTED"` if tampered.
   */
  async validate(): Promise<void> {
    try {
      await this.#native.validate();
    } catch (err) {
      throw toWorkspaceError(err);
    }
  }

  /**
   * Stage all changes (unstage optional `excludePaths`), validate `.git` integrity,
   * and commit them if staged changes remain. Returns the new commit SHA or `null`.
   */
  async commitChanges(
    message: string,
    options?: CommitChangesOptions,
  ): Promise<string | null> {
    const author: NativeCommitAuthor | null = options?.author
      ? { name: options.author.name, email: options.author.email }
      : null;
    const excludes = options?.excludePaths ? [...options.excludePaths] : null;
    try {
      return await this.#native.commitChanges(message, author, excludes);
    } catch (err) {
      throw toWorkspaceError(err);
    }
  }

  /** Retain this worktree on disk (disarming RAII cleanup) and return its path. */
  persist(): string {
    try {
      return this.#native.persist();
    } catch (err) {
      throw toWorkspaceError(err);
    }
  }

  /** Explicitly tear down this workspace lease asynchronously (idempotent). */
  async release(): Promise<void> {
    try {
      await this.#native.release();
    } catch (err) {
      throw toWorkspaceError(err);
    }
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.release();
  }
}

/**
 * Unified Git workspace manager supporting `detached`, `branch`, and `isolatedCommit`
 * checkouts backed by cross-process OS file locks and Copy-on-Write seeds.
 *
 * Implements `AsyncDisposable` (`await using workspace = new GitWorkspace(...)`)
 * delegating to [`GitWorkspace.dispose`].
 */
export class GitWorkspace implements AsyncDisposable {
  readonly #native: NativeGitWorkspace;
  readonly #cleanupSignal: () => void;

  constructor(config: GitWorkspaceConfig) {
    const { token, cleanup } = bridgeWorkspaceSignal(config.signal);
    const gitTimeout: NativeTimeoutPolicy | undefined = config.gitTimeout
      ? { ...config.gitTimeout }
      : undefined;
    const nativeCfg: NativeGitWorkspaceConfig = {
      repoRoot: config.repoRoot,
      stateDir: config.stateDir,
      ...(config.worktreesRoot !== undefined ? { worktreesRoot: config.worktreesRoot } : {}),
      ...(config.runId !== undefined ? { runId: config.runId } : {}),
      ...(config.checkoutStrategy !== undefined
        ? { checkoutStrategy: config.checkoutStrategy }
        : {}),
      ...(config.buildSeedCacheRoot !== undefined
        ? { buildSeedCacheRoot: config.buildSeedCacheRoot }
        : {}),
      ...(config.defaultAuthor !== undefined
        ? {
            defaultAuthor: {
              name: config.defaultAuthor.name,
              email: config.defaultAuthor.email,
            },
          }
        : {}),
      ...(gitTimeout !== undefined ? { gitTimeout } : {}),
      ...(config.cowTimeoutMs !== undefined ? { cowTimeoutMs: config.cowTimeoutMs } : {}),
    };

    try {
      this.#native = new native.NativeGitWorkspace(nativeCfg, token);
      this.#cleanupSignal = cleanup;
    } catch (err) {
      cleanup();
      throw toWorkspaceError(err);
    }
  }

  get repoRoot(): string {
    return this.#native.repoRoot;
  }

  get stateDir(): string {
    return this.#native.stateDir;
  }

  get worktreesRoot(): string {
    return this.#native.worktreesRoot;
  }

  get runId(): string {
    return this.#native.runId;
  }

  get strategy(): CheckoutStrategy {
    return this.#native.strategy as CheckoutStrategy;
  }

  /** Provision a workspace according to `mode` and return an RAII [`WorkspaceLease`]. */
  async checkout(mode: CheckoutMode): Promise<WorkspaceLease> {
    try {
      const lease = await this.#native.checkout(toNativeCheckoutMode(mode));
      return new WorkspaceLease(lease);
    } catch (err) {
      throw toWorkspaceError(err);
    }
  }

  /** Remove a worktree directory cleanly under the repository OS lock. */
  async removeWorktree(worktreePath: string): Promise<void> {
    try {
      await this.#native.removeWorktree(worktreePath);
    } catch (err) {
      throw toWorkspaceError(err);
    }
  }

  /** Prune orphaned directories under `worktreesRoot`, preserving active leases. */
  async pruneOrphans(options?: PruneOrphansOptions): Promise<string[]> {
    try {
      return await this.#native.pruneOrphans(
        options
          ? {
              ...(options.includeBranches !== undefined
                ? { includeBranches: options.includeBranches }
                : {}),
              ...(options.maxAgeMs !== undefined ? { maxAgeMs: options.maxAgeMs } : {}),
            }
          : null,
      );
    } catch (err) {
      throw toWorkspaceError(err);
    }
  }

  /** Clean up run worktrees (when no leases are active) and optionally remove seed caches. */
  async dispose(options?: DisposeOptions): Promise<void> {
    try {
      await this.#native.dispose(
        options
          ? {
              ...(options.removeSeeds !== undefined
                ? { removeSeeds: options.removeSeeds }
                : {}),
            }
          : null,
      );
    } catch (err) {
      throw toWorkspaceError(err);
    } finally {
      this.#cleanupSignal();
    }
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.dispose();
  }
}
