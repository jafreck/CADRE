/**
 * Minimal filesystem utilities for the pipeline engine.
 */
import { copyFile } from 'node:fs/promises';
/**
 * Atomically write a file by writing to a temp location first, then renaming.
 * Cleans up the temporary file if either writing or renaming fails.
 */
export declare function atomicWriteFile(filePath: string, data: string): Promise<void>;
/**
 * Atomically write a JSON file with pretty printing.
 */
export declare function atomicWriteJSON(filePath: string, data: unknown): Promise<void>;
/**
 * Read a JSON file and parse it.
 */
export declare function readJSON<T = unknown>(filePath: string): Promise<T>;
/**
 * Check if a file or directory exists.
 */
export declare function exists(path: string): Promise<boolean>;
/**
 * Ensure a directory exists, creating it recursively if needed.
 */
export declare function ensureDir(dirPath: string): Promise<void>;
export { copyFile };
export { cloneDirCow, sanitizeClonedSeedTree, hasDisallowedSeedEntries, makeTreeRemovable, assertCanonicalRealDir, computeCacheSeedKey, hashLockfiles, CowSeedCache, type CloneDirCowOptions, type CacheKeyInput, type CowSeedPromoteOptions, type CowSeedApplyOptions, } from './cow.js';
//# sourceMappingURL=fs.d.ts.map