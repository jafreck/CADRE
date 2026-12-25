/**
 * Shared workspace, Git worktree, and CoW checkout types.
 *
 * @module workspace/types
 */

export type WorktreeCheckoutStrategy = 'auto' | 'cow-seed' | 'git-worktree';

export interface WorkspaceCacheSeedSpec {
  readonly envVar: string;
  readonly seedSubdir: string;
  readonly lockfiles: readonly string[];
  readonly stripPaths?: readonly string[];
}

export interface WorktreePoolOptions {
  readonly gitDir: string;
  readonly stateDir: string;
  readonly runId: string;
  readonly checkoutStrategy?: WorktreeCheckoutStrategy;
}

export interface AcquireWorktreeOptions {
  readonly leaseId?: string;
  /** Full tree object ID to populate into the index and checkout, leaving HEAD at the base commit. */
  readonly initialTreeOid?: string;
  readonly cacheSeed?: WorkspaceCacheSeedSpec;
  readonly cacheKey?: string;
}

export interface WorktreeLease extends AsyncDisposable {
  readonly leaseId: string;
  /** Path to the detached Git checkout directory. */
  readonly path: string;
  /** Parent directory holding the checkout directory and optional `cache/`. */
  readonly leaseRoot: string;
  readonly baseCommit: string;
  readonly cacheDir?: string;
  readonly env: Record<string, string>;
  readonly usedCowCheckout: boolean;
  release(): Promise<void>;
  [Symbol.asyncDispose](): Promise<void>;
}

export interface GitWorktreeSession {
  readonly runId: string;
  readonly repoRoot: string;
  readonly worktreePath: string;
  readonly branchName: string;
  readonly baseCommitSha: string;
  readonly usedCowCheckout: boolean;
}

export interface GitWorktreeProvisionerOptions {
  /** Default git author name for checkpoint commits when not specified per session or call. Defaults to `'Agent'`. */
  readonly defaultCommitAuthorName?: string;
  /** Default git author email for checkpoint commits when not specified per session or call. Defaults to `'agent@local'`. */
  readonly defaultCommitAuthorEmail?: string;
}

export interface PrepareGitWorktreeOptions {
  readonly repoRoot: string;
  readonly runId: string;
  readonly baseDir: string;
  readonly branchPrefix: string;
  readonly resume?: boolean;
  readonly strategy?: WorktreeCheckoutStrategy;
  readonly seedBaseDir?: string;
  readonly commitAuthorName?: string;
  readonly commitAuthorEmail?: string;
}

export interface GitWorktreeDiffEntry {
  readonly path: string;
  readonly addedLines: number;
  readonly deletedLines: number;
  readonly addedContent: string;
}

export class GitWorktreeError extends Error {
  readonly command: string;
  readonly exitCode: number | null;
  readonly stderr: string;

  constructor(message: string, command: string, exitCode: number | null, stderr: string) {
    super(message);
    this.name = 'GitWorktreeError';
    this.command = command;
    this.exitCode = exitCode;
    this.stderr = stderr;
  }
}
