import { constants, type BigIntStats } from 'node:fs';
import { chmod, lstat, mkdir, mkdtemp, open, readdir, realpath, rename, rmdir, unlink } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

export interface CopilotUsageReceipt {
  readonly path: string;
  readonly writableRoot: string;
  /**
   * Collect once after the sandbox exits. An empty, absent or unsafe entry
   * contributes no usage evidence; the adapter can still use stdout. Host I/O
   * and permission errors are surfaced, not misreported as a missing receipt.
   */
  read(): Promise<string | undefined>;
}

const MAX_RECEIPT_BYTES = 1024 * 1024;
const FILE_NAME = 'usage.json';

function sameInode(a: BigIntStats, b: BigIntStats): boolean {
  return a.dev === b.dev && a.ino === b.ino;
}

async function claimEntry(source: string, claimed: string, reparenting: boolean): Promise<void> {
  try {
    await rename(source, claimed);
  } catch (error) {
    // POSIX may require write permission on a directory to reparent its `..`.
    // The source's parent is already sealed under the host-only root.
    if (!reparenting || (error as NodeJS.ErrnoException).code !== 'EACCES' || !(await lstat(source)).isDirectory()) throw error;
    if (process.platform === 'linux') {
      // O_PATH pins even a mode-000 directory without opening its contents.
      // A stale Linux bind mount cannot swap in a link during the chmod.
      const linuxOPath = 0o10000000;
      const dir = await open(source, linuxOPath | constants.O_DIRECTORY | constants.O_NOFOLLOW);
      try {
        await chmod(`/proc/self/fd/${dir.fd}`, 0o700);
      } finally {
        await dir.close();
      }
    } else if (process.platform === 'darwin') {
      // macOS Seatbelt grants the original path, not this sealed parent.
      await chmod(source, 0o700);
    } else {
      throw error;
    }
    await rename(source, claimed);
  }
}

async function removeReceiptDir(hostDir: string): Promise<void> {
  let next = 0;
  async function empty(dir: string): Promise<void> {
    for (const name of await readdir(dir)) {
      // Move each untrusted entry to a non-granted name before inspecting it.
      // Only chmod claimed directories, never a symlink or hardlinked file.
      const claimed = join(hostDir, `cleanup-${next++}`);
      await claimEntry(join(dir, name), claimed, dir !== hostDir);
      if ((await lstat(claimed)).isDirectory()) {
        await chmod(claimed, 0o700);
        await empty(claimed);
        await rmdir(claimed);
      } else {
        await unlink(claimed);
      }
    }
  }
  await empty(hostDir);
  await rmdir(hostDir);
}

async function collectReceipt(
  hostDir: string,
  writableRoot: string,
  pinnedRoot: BigIntStats,
): Promise<string | undefined> {
  const sealed = join(hostDir, 'sealed');
  const receipt = join(hostDir, FILE_NAME);
  try {
    // Both destinations are host-only. Claim the directory entry itself (not
    // its referent), then claim the leaf before inspecting it. This accepts
    // atomic file replacement without trusting a sandbox-controlled pathname.
    await rename(writableRoot, sealed);
    if (!sameInode(await lstat(sealed, { bigint: true }), pinnedRoot)) return undefined;
    await rename(join(sealed, FILE_NAME), receipt);
    const entry = await lstat(receipt, { bigint: true });
    if (!entry.isFile() || entry.dev !== pinnedRoot.dev || entry.uid !== pinnedRoot.uid
      || entry.nlink !== 1n || entry.size <= 0n || entry.size > MAX_RECEIPT_BYTES) return undefined;

    const file = await open(receipt, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    try {
      const before = await file.stat({ bigint: true });
      if (!sameInode(before, entry) || before.nlink !== 1n || before.size !== entry.size) return undefined;
      // Do not use readFile(): a surviving writer could grow the inode after stat.
      const data = Buffer.alloc(Number(before.size));
      let offset = 0;
      while (offset < data.length) {
        const { bytesRead } = await file.read(data, offset, data.length - offset, offset);
        if (bytesRead === 0) return undefined;
        offset += bytesRead;
      }
      const after = await file.stat({ bigint: true });
      return after.nlink === 1n && before.ctimeNs === after.ctimeNs && before.size === after.size
        ? data.toString('utf8')
        : undefined;
    } finally {
      await file.close();
    }
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code === 'ENOENT' || code === 'ELOOP' || code === 'ENOTDIR') return undefined;
    throw error;
  }
}

/** Grant only writableRoot to this one child; never grant its parent or baseDir. */
export async function withCopilotUsageReceipt<T>(
  run: (file: CopilotUsageReceipt) => Promise<T>,
  baseDir: string = tmpdir(),
): Promise<T> {
  const hostDir = await mkdtemp(join(await realpath(baseDir), 'cadre-copilot-'));
  try {
    const writableRoot = join(hostDir, 'output');
    await mkdir(writableRoot, { mode: 0o700 });
    const directory = await open(writableRoot, constants.O_RDONLY | constants.O_DIRECTORY | constants.O_NOFOLLOW);
    let active = true;
    let captured: Promise<string | undefined> | undefined;
    try {
      const pinnedRoot = await directory.stat({ bigint: true });
      const path = join(writableRoot, FILE_NAME);
      await (await open(path, 'wx', 0o600)).close();
      return await run({
        path,
        writableRoot,
        read: () => active ? (captured ??= collectReceipt(hostDir, writableRoot, pinnedRoot)) : Promise.resolve(undefined),
      });
    } finally {
      active = false;
      try {
        await captured;
      } finally {
        await directory.close();
      }
    }
  } finally {
    await removeReceiptDir(hostDir);
  }
}
