# `@cadre-dev/workspace`

Zero-runtime-dependency Git worktree management and Copy-on-Write (CoW) seed caching for CADRE.

- **`WorktreeManager`**: detached disposable leases (`acquireDetached`), persistent branch sessions (`prepareBranch`), isolated single-commit private checkouts (`withPrivate`), and `commitChanges` / `remove` / `dispose`.
- **`CowSeedCache`**: lockfile-keyed CoW seed promotion and cloning (`cloneDirCow`, `hashLockfiles`, `computeCacheSeedKey`).

## Install

Requires **Node.js >= 26**.

```bash
npm install @cadre-dev/workspace
```

## Usage

```ts
import { WorktreeManager } from '@cadre-dev/workspace';

await using worktrees = new WorktreeManager({
  gitDir: process.cwd(),
  stateDir: '.cadre/state',
});

const lease = await worktrees.acquireDetached('HEAD');
try {
  // Run confined agents or builds inside lease.path
} finally {
  await lease.release();
}
```

See the [CADRE README](https://github.com/jafreck/CADRE/blob/main/README.md) and [docs/architecture.md](https://github.com/jafreck/CADRE/blob/main/docs/architecture.md) for full documentation.
