import {
  native,
  type NativeCancelToken,
  type NativeCloneOptions,
  type NativeSeedApplyOptions,
  type NativeSeedCache,
  type NativeSeedPromoteOptions,
} from '@cadre-dev/native';
import { toWorkspaceError } from './errors.js';

/** Reflink enforcement policy for [`CowFs`] operations. */
export type ReflinkMode = 'auto' | 'always';

/** Options controlling [`CowFs.cloneDir`] and [`CowFs.cloneFile`]. */
export interface CloneOptions {
  /** Reflink enforcement mode (default: `"auto"`). */
  readonly reflinkMode?: ReflinkMode;
  /** Maximum wall-clock duration in milliseconds (default: 30_000ms). */
  readonly timeoutMs?: number;
  /** When true, disables the default clone timeout. */
  readonly noTimeout?: boolean;
  /** Optional cooperative cancellation signal. */
  readonly signal?: AbortSignal;
}

/** Result returned by [`CowFs.cloneDir`] and [`CowFs.cloneFile`]. */
export interface CloneOutcome {
  /** `true` iff every cloned entry used native OS Copy-on-Write reflinks without fallback. */
  readonly usedCow: boolean;
}

/** Inputs hashed deterministically to compute a content-addressed seed cache key. */
export interface CacheKeyInput {
  readonly toolchainVersion: string;
  readonly lockfileHashes: Readonly<Record<string, string>>;
  readonly buildProfile: string;
}

/** Options controlling [`SeedCache.promoteSeed`]. */
export interface SeedPromoteOptions {
  readonly stripPaths?: readonly string[];
  readonly skipSanitize?: boolean;
  readonly cloneOptions?: CloneOptions;
  readonly lockTimeoutMs?: number;
  readonly signal?: AbortSignal;
}

/** Options controlling [`SeedCache.applySeed`]. */
export interface SeedApplyOptions {
  readonly stripPaths?: readonly string[];
  readonly skipValidation?: boolean;
  readonly cloneOptions?: CloneOptions;
  readonly lockTimeoutMs?: number;
  readonly signal?: AbortSignal;
}

export function bridgeWorkspaceSignal(signal?: AbortSignal): {
  token: NativeCancelToken | null;
  cleanup: () => void;
} {
  if (!signal) {
    return { token: null, cleanup: () => {} };
  }
  const token = new native.NativeCancelToken();
  const onAbort = () => {
    const reason =
      signal.reason instanceof Error
        ? signal.reason.message
        : signal.reason !== undefined
          ? String(signal.reason)
          : null;
    token.cancel(reason);
  };
  if (signal.aborted) {
    onAbort();
    return { token, cleanup: () => {} };
  }
  signal.addEventListener('abort', onAbort, { once: true });
  return {
    token,
    cleanup: () => {
      signal.removeEventListener('abort', onAbort);
    },
  };
}

function toNativeCloneOptions(options?: CloneOptions): NativeCloneOptions | null {
  if (!options) return null;
  return {
    ...(options.reflinkMode !== undefined ? { reflinkMode: options.reflinkMode } : {}),
    ...(options.timeoutMs !== undefined ? { timeoutMs: options.timeoutMs } : {}),
    ...(options.noTimeout !== undefined ? { noTimeout: options.noTimeout } : {}),
  };
}

/**
 * Native Copy-on-Write filesystem primitives backed by `cadre-workspace`
 * (`clonefile(2)` on macOS, recursive `FICLONE` on Linux, safe fallback copy).
 */
export const CowFs = Object.freeze({
  /** Clone a directory tree using native OS Copy-on-Write when available. */
  async cloneDir(src: string, dest: string, options?: CloneOptions): Promise<CloneOutcome> {
    const { token, cleanup } = bridgeWorkspaceSignal(options?.signal);
    try {
      const outcome = await native.NativeCowFs.cloneDir(
        src,
        dest,
        toNativeCloneOptions(options),
        token,
      );
      return { usedCow: outcome.usedCow };
    } catch (err) {
      throw toWorkspaceError(err);
    } finally {
      cleanup();
    }
  },

  /** Clone a single regular file using native OS Copy-on-Write when available. */
  async cloneFile(src: string, dest: string, options?: CloneOptions): Promise<CloneOutcome> {
    const { token, cleanup } = bridgeWorkspaceSignal(options?.signal);
    try {
      const outcome = await native.NativeCowFs.cloneFile(
        src,
        dest,
        toNativeCloneOptions(options),
        token,
      );
      return { usedCow: outcome.usedCow };
    } catch (err) {
      throw toWorkspaceError(err);
    } finally {
      cleanup();
    }
  },

  /** Recursively restore owner write/traverse permissions so read-only trees can be removed. */
  async makeTreeRemovable(root: string): Promise<void> {
    try {
      await native.NativeCowFs.makeTreeRemovable(root);
    } catch (err) {
      throw toWorkspaceError(err);
    }
  },

  /** Hash a list of relative lockfile paths inside `worktreeDir` with SHA-256. */
  async hashLockfiles(
    worktreeDir: string,
    lockfiles: readonly string[],
  ): Promise<Record<string, string>> {
    try {
      return await native.NativeCowFs.hashLockfiles(worktreeDir, [...lockfiles]);
    } catch (err) {
      throw toWorkspaceError(err);
    }
  },

  /** Compute the deterministic SHA-256 hex seed cache key. */
  computeCacheSeedKey(input: CacheKeyInput): string {
    return native.NativeCowFs.computeCacheSeedKey({
      toolchainVersion: input.toolchainVersion,
      lockfileHashes: { ...input.lockfileHashes },
      buildProfile: input.buildProfile,
    });
  },
});

/**
 * Content-addressed immutable Copy-on-Write seed cache guarded by per-key
 * cross-process OS file locks.
 */
export class SeedCache {
  readonly #native: NativeSeedCache;

  constructor(rootDir: string, locksDir?: string) {
    this.#native = new native.NativeSeedCache(rootDir, locksDir ?? null);
  }

  /** Root directory of this seed store. */
  get rootDir(): string {
    return this.#native.rootDir;
  }

  /** Lockfile directory used to serialize concurrent promotions and applications. */
  get locksDir(): string {
    return this.#native.locksDir;
  }

  /** Compute and validate `<rootDir>/<namespace>/<key>`. */
  getSeedPath(namespace: string, key: string): string {
    try {
      return this.#native.getSeedPath(namespace, key);
    } catch (err) {
      throw toWorkspaceError(err);
    }
  }

  /** Returns `true` iff a non-empty canonical seed directory exists for `(namespace, key)`. */
  async hasSeed(namespace: string, key: string): Promise<boolean> {
    try {
      return await this.#native.hasSeed(namespace, key);
    } catch (err) {
      throw toWorkspaceError(err);
    }
  }

  /** Atomically promote `sourceDir` into the immutable seed cache under `(namespace, key)`. */
  async promoteSeed(
    namespace: string,
    key: string,
    sourceDir: string,
    options?: SeedPromoteOptions,
  ): Promise<boolean> {
    const signal = options?.signal ?? options?.cloneOptions?.signal;
    const { token, cleanup } = bridgeWorkspaceSignal(signal);
    const nativeOpts: NativeSeedPromoteOptions | null = options
      ? {
          ...(options.stripPaths !== undefined ? { stripPaths: [...options.stripPaths] } : {}),
          ...(options.skipSanitize !== undefined ? { skipSanitize: options.skipSanitize } : {}),
          ...(options.cloneOptions
            ? { cloneOptions: toNativeCloneOptions(options.cloneOptions) ?? undefined }
            : {}),
          ...(options.lockTimeoutMs !== undefined
            ? { lockTimeoutMs: options.lockTimeoutMs }
            : {}),
        }
      : null;

    try {
      return await this.#native.promoteSeed(namespace, key, sourceDir, nativeOpts, token);
    } catch (err) {
      throw toWorkspaceError(err);
    } finally {
      cleanup();
    }
  }

  /** Hydrate `destDir` from the cached seed `(namespace, key)`. */
  async applySeed(
    namespace: string,
    key: string,
    destDir: string,
    options?: SeedApplyOptions,
  ): Promise<boolean> {
    const signal = options?.signal ?? options?.cloneOptions?.signal;
    const { token, cleanup } = bridgeWorkspaceSignal(signal);
    const nativeOpts: NativeSeedApplyOptions | null = options
      ? {
          ...(options.stripPaths !== undefined ? { stripPaths: [...options.stripPaths] } : {}),
          ...(options.skipValidation !== undefined
            ? { skipValidation: options.skipValidation }
            : {}),
          ...(options.cloneOptions
            ? { cloneOptions: toNativeCloneOptions(options.cloneOptions) ?? undefined }
            : {}),
          ...(options.lockTimeoutMs !== undefined
            ? { lockTimeoutMs: options.lockTimeoutMs }
            : {}),
        }
      : null;

    try {
      return await this.#native.applySeed(namespace, key, destDir, nativeOpts, token);
    } catch (err) {
      throw toWorkspaceError(err);
    } finally {
      cleanup();
    }
  }

  /**
   * Read-only inspection checking whether `root` contains any disallowed build-cache
   * seed entries (`.git`, symlinks, hardlinks, special files, setuid/setgid/sticky bits).
   */
  static async hasDisallowedSeedEntries(root: string): Promise<boolean> {
    try {
      return await native.NativeSeedCache.hasDisallowedSeedEntries(root);
    } catch (err) {
      throw toWorkspaceError(err);
    }
  }

  /** Validate and normalize permissions on a freshly cloned build-cache seed tree. */
  static async sanitizeClonedSeedTree(root: string): Promise<void> {
    try {
      await native.NativeSeedCache.sanitizeClonedSeedTree(root);
    } catch (err) {
      throw toWorkspaceError(err);
    }
  }
}
