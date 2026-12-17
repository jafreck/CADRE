/**
 * Copy-on-Write (CoW) filesystem primitives and atomic seed cache.
 */
export interface CloneDirCowOptions {
    /** Timeout in ms for the OS copy command (default: 30_000). */
    readonly timeoutMs?: number;
    /**
     * Linux reflink policy:
     * - `'auto'` (default): `--reflink=auto`
     * - `'always'`: `--reflink=always` (fails cleanly with `false` if FS lacks reflinks)
     */
    readonly linuxReflink?: 'auto' | 'always';
    /**
     * Optional allow-fallback-copy mode (default: false).
     * When false (default), returns `false` if OS CoW clone is unavailable or fails.
     */
    readonly fallbackToCopy?: boolean;
}
export interface CacheKeyInput {
    readonly toolchainVersion: string;
    readonly lockfileHashes: Readonly<Record<string, string>>;
    readonly buildProfile: string;
}
export interface CowSeedPromoteOptions {
    /** Relative paths stripped from the cloned seed before atomic publish (e.g. `.cargo-lock`). */
    readonly stripPaths?: readonly string[];
    /** Skip strict symlink/hardlink/mode sanitization (default: false — sanitize by default!).
     * Set to `true` only for trusted Git commit checkouts that may legitimately contain tracked symlinks. */
    readonly skipSanitize?: boolean;
    /** Optional clone options passed to `cloneDirCow`. */
    readonly cloneOptions?: CloneDirCowOptions;
}
export interface CowSeedApplyOptions {
    /** Relative paths stripped from destination after cloning. */
    readonly stripPaths?: readonly string[];
    /** Skip disallowed-entry check on seed dir (default: false; set true for trusted git commit seeds). */
    readonly skipValidation?: boolean;
    /** Optional clone options passed to `cloneDirCow`. */
    readonly cloneOptions?: CloneDirCowOptions;
}
/**
 * Clone a directory tree using OS Copy-on-Write primitives (`cp -cRP` on macOS APFS,
 * `cp --reflink=<auto|always> -RP --preserve=timestamps` on Linux).
 * Returns `true` on success; on failure (or unsupported platform), falls back to
 * `fs/promises` `cp` only when `options.fallbackToCopy` is `true`, otherwise returns `false`.
 */
export declare function cloneDirCow(src: string, dest: string, options?: CloneDirCowOptions): Promise<boolean>;
/**
 * Top-down security and permission normalization for a cloned seed tree.
 * Rejects non-directories, symlinks, special files (FIFOs/sockets/devices),
 * hard-linked regular files (`nlink > 1`), and special permission bits (`0o7000`).
 * Normalizes directories to `0o700` and regular files to `0o700` (if owner-executable)
 * or `0o600`.
 */
export declare function sanitizeClonedSeedTree(root: string): Promise<boolean>;
/**
 * Read-only recursive check returning `true` if any entry is a symlink, special file,
 * hard link (`nlink > 1`), has special permission bits (`0o7000`), or is a directory
 * missing `0o700` owner permissions (or if `root` is unreadable / not a directory).
 */
export declare function hasDisallowedSeedEntries(root: string): Promise<boolean>;
/**
 * Recursively `chmod(dir, 0o700)` on non-symlink directories so read-only subtrees
 * can always be deleted cleanly with `rm -rf`.
 */
export declare function makeTreeRemovable(root: string): Promise<void>;
/**
 * Returns `true` iff `dir` exists, is a real directory (not a symlink),
 * and `realpath(dir) === dir`.
 */
export declare function assertCanonicalRealDir(dir: string): Promise<boolean>;
/**
 * Compute a deterministic SHA-256 hex digest from `{ toolchainVersion, lockfileHashes (sorted keys), buildProfile }`.
 */
export declare function computeCacheSeedKey(input: CacheKeyInput): string;
/**
 * SHA-256 hash each existing lockfile relative to `worktreeDir` (missing files are omitted).
 */
export declare function hashLockfiles(worktreeDir: string, lockfiles: readonly string[]): Promise<Record<string, string>>;
/**
 * Atomic, per-key-serialized Copy-on-Write seed cache for build artifacts and workspace trees.
 */
export declare class CowSeedCache {
    readonly rootDir: string;
    private readonly locks;
    constructor(rootDir: string);
    private getLock;
    /**
     * Resolve the seed directory path for `(namespace, key)`, rejecting path traversal
     * or path separators in either segment.
     */
    getSeedPath(namespace: string, key: string): string;
    /**
     * Returns `true` iff a non-empty canonical real seed directory exists for `(namespace, key)`.
     */
    hasSeed(namespace: string, key: string): Promise<boolean>;
    /**
     * Atomically promote `sourceDir` into the seed cache under `(namespace, key)`.
     */
    promoteFrom(namespace: string, key: string, sourceDir: string, options?: CowSeedPromoteOptions): Promise<boolean>;
    /**
     * Clone a cached seed for `(namespace, key)` into `destDir`.
     */
    seedTo(namespace: string, key: string, destDir: string, options?: CowSeedApplyOptions): Promise<boolean>;
    /**
     * Remove a cached seed for `(namespace, key)`, normalizing directory modes first
     * so read-only trees are always deleted cleanly.
     */
    removeSeed(namespace: string, key: string): Promise<void>;
}
//# sourceMappingURL=cow.d.ts.map