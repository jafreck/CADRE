import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { lstat, mkdir, mkdtemp, readdir, readFile, realpath, rm, rmdir, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import pLimit from 'p-limit';
import { CowSeedCache, makeTreeRemovable } from '../util/cow.js';
import { checkoutWorktreeWithCowSeed } from './git-worktree-provisioner.js';
import type { WorktreeCheckoutStrategy } from './types.js';

export interface PrivateWorktreePoolOptions {
  /** Source repository, never used as the common directory of a writable checkout. */
  readonly gitDir: string;
  /** Scratch directory owned exclusively by this run. */
  readonly stateDir: string;
  readonly checkoutStrategy?: WorktreeCheckoutStrategy;
}

export interface PrivateWorktree {
  readonly path: string;
  readonly usedCowCheckout: boolean;
  /** Check the original Git pointer before accepting edits. */
  validate(): Promise<void>;
}

interface Seed {
  cache: CowSeedCache;
  users: number;
}

async function scratchDirectory(directory: string): Promise<string> {
  await mkdir(directory, { recursive: true, mode: 0o700 });
  if (!(await lstat(directory)).isDirectory()) throw new Error(`Invalid workspace directory: ${directory}`);
  return realpath(directory);
}

async function remove(directory: string): Promise<void> {
  try {
    await rm(directory, { recursive: true, force: true });
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code !== 'EACCES' && code !== 'EPERM') throw error;
    await makeTreeRemovable(directory);
    await rm(directory, { recursive: true, force: true });
  }
}

function git(cwd: string, args: string[], input?: Buffer): Promise<Buffer> {
  const nullDevice = process.platform === 'win32' ? 'NUL' : '/dev/null';
  const options = ['-c', `core.hooksPath=${nullDevice}`, '-c', `core.attributesFile=${nullDevice}`,
    '-c', 'core.fsync=all', '-c', 'core.fsyncMethod=fsync', '-c', 'core.commitGraph=false',
    '-c', 'core.fsmonitor=false', '-c', 'maintenance.auto=false', '-c', 'gc.auto=0'];
  return new Promise((resolve, reject) => {
    const child = execFile('git', [...options, ...args], {
      cwd, encoding: 'buffer', maxBuffer: 512 * 1024 * 1024,
      env: {
        PATH: process.env.PATH, LC_ALL: 'C', GIT_CONFIG_NOSYSTEM: '1', GIT_CONFIG_GLOBAL: nullDevice,
        GIT_NO_REPLACE_OBJECTS: '1', GIT_NO_LAZY_FETCH: '1', GIT_TERMINAL_PROMPT: '0',
      },
    }, (error, output) => error ? reject(error) : resolve(output));
    child.stdin!.on('error', error => {
      if ((error as NodeJS.ErrnoException).code !== 'EPIPE') reject(error);
    }).end(input);
  });
}

async function privateRepository(root: string, source: string, commit: string): Promise<string> {
  const gitDir = join(root, 'repo.git');
  const format = commit.length === 64 ? 'sha256' : 'sha1';
  await git(root, ['init', '--bare', '--quiet', '--template=', `--object-format=${format}`, gitDir]);
  await mkdir(join(gitDir, 'info'), { recursive: true });
  await writeFile(join(gitDir, 'info/attributes'), '* -text -eol -filter -ident -working-tree-encoding\n');
  // Transfer the subject and its tree only. No refs, parents, alternates or borrowed deltas.
  const ids = await git(root, [`--git-dir=${source}`, 'rev-list', '--objects', '--no-walk',
    '--no-object-names', '--missing=error', commit]);
  await git(root, [`--git-dir=${source}`, 'pack-objects', '--quiet', '--no-reuse-delta',
    join(gitDir, 'objects/pack/pack')], ids);
  await writeFile(join(gitDir, 'shallow'), `${commit}\n`);
  return gitDir;
}

// The shared worktree provisioner inherits Git overrides. They must not redirect
// a private checkout, inject filters/hooks or expose another object store.
function checkEnvironment(): void {
  for (const [name, value] of Object.entries(process.env)) {
    const harmless = /^(safe\.|credential\.interactive$)/i.test(value ?? '') ||
      (value?.toLowerCase() === 'core.fsmonitor' && /^(0|false|no|off)$/i.test(process.env[name.replace('_KEY_', '_VALUE_')] ?? ''));
    if (/^GIT_(DIR|COMMON_DIR|WORK_TREE|INDEX_FILE|OBJECT_DIRECTORY|ALTERNATE_OBJECT_DIRECTORIES|CONFIG_PARAMETERS|SHALLOW_FILE|NAMESPACE|REPLACE_REF_BASE)$/.test(name)
      || (/^GIT_CONFIG_KEY_\d+$/.test(name) && !harmless)) {
      throw new Error(`Git lease cannot inherit ${name}`);
    }
  }
}

/** Run-scoped CoW seeds and callback-scoped, single-commit Git repositories. */
export class PrivateWorktreePool implements AsyncDisposable {
  private static readonly openDirectories = new Set<string>();
  private static readonly openingParents = new Set<string>();
  private readonly seeds = new Map<string, Seed>();
  private readonly pending = new Set<Promise<unknown>>();
  private current?: string;
  private closing?: Promise<void>;

  private constructor(
    private readonly directory: string,
    private readonly parent: string,
    private readonly gitDir: string,
    private readonly strategy: WorktreeCheckoutStrategy,
  ) {}

  static async open(options: PrivateWorktreePoolOptions): Promise<PrivateWorktreePool> {
    const gitDir = resolve(options.gitDir);
    const parent = await scratchDirectory(options.stateDir);
    if (this.openingParents.has(parent)) throw new Error(`Private worktree pool is already opening for ${parent}`);
    this.openingParents.add(parent);
    try {
      for (const entry of await readdir(parent, { withFileTypes: true })) {
        if (entry.isDirectory() && /^cadre-pool-[a-zA-Z0-9]{6}$/.test(entry.name)) {
          const directory = join(parent, entry.name);
          if (!this.openDirectories.has(directory)) await remove(directory);
        }
      }
      const directory = await mkdtemp(join(parent, 'cadre-pool-'));
      this.openDirectories.add(directory);
      return new PrivateWorktreePool(directory, parent, gitDir, options.checkoutStrategy ?? 'auto');
    } finally {
      this.openingParents.delete(parent);
    }
  }

  async checkout<T>(
    revision: { readonly commit: string; readonly tree: string },
    fn: (lease: PrivateWorktree) => Promise<T>,
  ): Promise<T> {
    if (this.closing) throw new Error('Private worktree pool is closed');
    const { commit, tree } = revision;
    if (!/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/.test(commit)) throw new Error('Expected a full Git commit ID');
    checkEnvironment();
    const task = this.run(commit, tree, fn);
    this.pending.add(task);
    try {
      return await task;
    } finally {
      this.pending.delete(task);
    }
  }

  dispose(): Promise<void> {
    return this.closing ??= Promise.allSettled(this.pending)
      .then(async () => {
        try {
          await remove(this.directory);
        } finally {
          PrivateWorktreePool.openDirectories.delete(this.directory);
        }
        if (![...PrivateWorktreePool.openDirectories].some(directory => dirname(directory) === this.parent)) {
          try {
            await rmdir(this.parent);
          } catch (error) {
            const code = (error as NodeJS.ErrnoException).code;
            if (code !== 'ENOENT' && code !== 'ENOTEMPTY' && code !== 'EEXIST') throw error;
          }
        }
      })
  }

  [Symbol.asyncDispose](): Promise<void> {
    return this.dispose();
  }

  // Keep the current base warm, plus any bases still in use. Detach a retired
  // seed before awaiting deletion so a new checkout cannot race its removal.
  private async retire(commit: string): Promise<void> {
    const seed = this.seeds.get(commit);
    if (!seed || seed.users || commit === this.current) return;
    this.seeds.delete(commit);
    await remove(seed.cache.rootDir);
  }

  private async run<T>(commit: string, tree: string, fn: (lease: PrivateWorktree) => Promise<T>): Promise<T> {
    const previous = this.current;
    this.current = commit;
    let seed = this.seeds.get(commit);
    if (!seed) {
      seed = { cache: new CowSeedCache(join(this.directory, `seed-${randomUUID()}`)), users: 0 };
      this.seeds.set(commit, seed);
    }
    seed.users++;
    try {
      if (previous) await this.retire(previous);
      const root = await mkdtemp(join(this.directory, 'lease-'));
      try {
        const gitDir = await privateRepository(root, this.gitDir, commit);
        const path = join(root, 'checkout');
        const { usedCowCheckout } = await checkoutWorktreeWithCowSeed({
          gitDir, seedCache: seed.cache, commitRef: commit, checkoutPath: path,
          mode: { kind: 'detach' }, strategy: this.strategy, worktreeLock: pLimit(1),
        });
        const pointer = join(path, '.git');
        const original = await readFile(pointer);
        const validate = async () => {
          if (!(await lstat(path)).isDirectory() || !(await lstat(pointer)).isFile()
            || !(await readFile(pointer)).equals(original)) throw new Error('Invalid Git lease metadata');
        };
        const [head, index] = await Promise.all([
          git(path, ['rev-parse', 'HEAD']), git(path, ['write-tree']),
        ]);
        if (head.toString().trim() !== commit || index.toString().trim() !== tree) {
          throw new Error('Git lease HEAD or index does not match the requested revision');
        }
        const result = await fn({ path, usedCowCheckout, validate });
        await validate();
        return result;
      } finally {
        await remove(root);
      }
    } finally {
      seed.users--;
      await this.retire(commit);
    }
  }
}
