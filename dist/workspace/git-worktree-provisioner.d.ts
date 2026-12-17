/**
 * Branch-backed Git worktree provisioner with CoW commit-seed checkout
 * acceleration and CoW build-cache seeding.
 *
 * Also hosts the shared internal CoW commit-seed checkout engine used by both
 * {@link GitWorktreeProvisioner} and {@link WorktreePool}.
 *
 * @module workspace/git-worktree-provisioner
 */
import pLimit from 'p-limit';
import { CowSeedCache } from '../util/cow.js';
import { type GitWorktreeDiffEntry, type GitWorktreeSession, type PrepareGitWorktreeOptions, type WorktreeCheckoutStrategy } from './types.js';
export type WorktreeCheckoutMode = {
    readonly kind: 'detach';
} | {
    readonly kind: 'new-branch';
    readonly branchName: string;
} | {
    readonly kind: 'existing-branch';
    readonly branchName: string;
};
export interface CowWorktreeCheckoutOptions {
    readonly gitDir: string;
    readonly seedCache: CowSeedCache;
    readonly commitRef: string;
    readonly checkoutPath: string;
    readonly mode: WorktreeCheckoutMode;
    readonly strategy?: WorktreeCheckoutStrategy;
    readonly worktreeLock?: ReturnType<typeof pLimit>;
}
export interface CowWorktreeCheckoutResult {
    readonly commitSha: string;
    readonly usedCowCheckout: boolean;
}
/**
 * Shared CoW commit-seed checkout engine used by both {@link WorktreePool} and
 * {@link GitWorktreeProvisioner}.
 */
export declare function checkoutWorktreeWithCowSeed(options: CowWorktreeCheckoutOptions): Promise<CowWorktreeCheckoutResult>;
export declare class GitWorktreeProvisioner {
    private readonly seedCaches;
    private readonly sessionAuthors;
    prepareWorktree(options: PrepareGitWorktreeOptions): Promise<GitWorktreeSession>;
    snapshotCheckpointCommit(session: GitWorktreeSession, message: string, author?: {
        readonly name?: string;
        readonly email?: string;
    }): Promise<string | null>;
    rollbackToCommit(session: GitWorktreeSession, commitSha: string): Promise<void>;
    collectDiffSummary(session: GitWorktreeSession, fromRef?: string): Promise<GitWorktreeDiffEntry[]>;
    removeWorktree(session: GitWorktreeSession, deleteBranch?: boolean): Promise<void>;
    seedBuildCache(seedRootDir: string, namespace: string, cacheKey: string, destDir: string, stripPaths?: readonly string[]): Promise<boolean>;
    promoteBuildCache(seedRootDir: string, namespace: string, cacheKey: string, sourceDir: string, stripPaths?: readonly string[]): Promise<boolean>;
    private getSeedCache;
    private resolveMergeBase;
    private isRegisteredLinkedWorktree;
    private assertIsolatedWorktree;
}
//# sourceMappingURL=git-worktree-provisioner.d.ts.map