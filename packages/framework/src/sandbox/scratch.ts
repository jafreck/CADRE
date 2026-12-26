/**
 * Per-invocation private scratch directory management and confined environment builder.
 *
 * @module sandbox/scratch
 */

import { randomUUID } from 'node:crypto';
import { chmod, lstat, mkdir, readdir, rm, writeFile } from 'node:fs/promises';
import { devNull, homedir } from 'node:os';
import { delimiter, dirname, isAbsolute, join } from 'node:path';

export interface InvocationScratch {
  readonly invocationDir: string;
  readonly scratchDir: string;
  readonly homeDir: string;
  readonly tmpDir: string;
  readonly cacheDir: string;
  readonly configDir: string;
  readonly dataDir: string;
  readonly cargoHomeDir: string;
}

/**
 * Recursively restore owner read/write/execute permissions on directories and
 * files (ignoring symlinks) so `rm -rf` succeeds even if a confined tool wrote
 * read-only files (e.g. Go module cache or Cargo registries).
 */
export async function makeTreeRemovable(rootDir: string): Promise<void> {
  const walk = async (dir: string): Promise<void> => {
    try {
      await chmod(dir, 0o700);
    } catch {
      return;
    }
    let entries: string[];
    try {
      entries = await readdir(dir);
    } catch {
      return;
    }
    for (const name of entries) {
      const full = join(dir, name);
      try {
        const st = await lstat(full);
        if (st.isSymbolicLink()) continue;
        if (st.isDirectory()) {
          await walk(full);
        } else {
          await chmod(full, 0o600).catch(() => undefined);
        }
      } catch {
        // Ignore vanished entries
      }
    }
  };
  await walk(rootDir);
}

export async function createInvocationScratch(scratchBaseDir: string): Promise<InvocationScratch> {
  const invocationDir = join(scratchBaseDir, `inv-${randomUUID()}`);
  const scratchDir = join(invocationDir, 'scratch');
  const homeDir = join(scratchDir, 'home');
  const tmpDir = join(scratchDir, 'tmp');
  const cacheDir = join(scratchDir, 'cache');
  const configDir = join(scratchDir, 'config');
  const dataDir = join(scratchDir, 'data');
  const cargoHomeDir = join(scratchDir, 'cargo');

  await Promise.all(
    [homeDir, tmpDir, cacheDir, configDir, dataDir, cargoHomeDir].map((d) =>
      mkdir(d, { recursive: true, mode: 0o700 }),
    ),
  );

  return { invocationDir, scratchDir, homeDir, tmpDir, cacheDir, configDir, dataDir, cargoHomeDir };
}

export async function seedScratchFiles(
  homeDir: string,
  entries: ReadonlyArray<readonly [string, string]>,
): Promise<void> {
  for (const [relPath, content] of entries) {
    const destPath = join(homeDir, relPath);
    await mkdir(dirname(destPath), { recursive: true, mode: 0o700 });
    await writeFile(destPath, content, { encoding: 'utf-8', mode: 0o600 });
  }
}

export async function cleanupInvocationScratch(invocationDir: string): Promise<void> {
  await makeTreeRemovable(invocationDir);
  await rm(invocationDir, { recursive: true, force: true }).catch(() => undefined);
}

export function buildConfinedEnv(
  scratch: InvocationScratch,
  extraPath: readonly string[],
  overrides: Readonly<Record<string, string | undefined>> | undefined,
): NodeJS.ProcessEnv {
  const isWin = process.platform === 'win32';
  const pathEntries = [
    ...extraPath,
    join(homedir(), '.cargo', 'bin'),
    ...(isWin ? [] : [join(homedir(), '.local', 'bin'), '/opt/homebrew/bin']),
    ...(process.env['PATH'] ?? '').split(delimiter),
    ...(isWin ? [] : ['/usr/bin', '/bin']),
  ].filter((p) => isAbsolute(p));

  const env: NodeJS.ProcessEnv = {
    PATH: [...new Set(pathEntries)].join(delimiter),
    LANG: process.env['LANG'] ?? 'en_US.UTF-8',
    GIT_CONFIG_GLOBAL: isWin ? 'NUL' : devNull,
    GIT_CONFIG_NOSYSTEM: '1',
    GIT_OPTIONAL_LOCKS: '0',
    GIT_TERMINAL_PROMPT: '0',
    ...(isWin
      ? Object.fromEntries(
          [
            'SystemRoot',
            'WINDIR',
            'ComSpec',
            'COMSPEC',
            'PATHEXT',
            'SystemDrive',
            'ProgramFiles',
            'ProgramFiles(x86)',
            'CommonProgramFiles',
            'CommonProgramFiles(x86)',
            'ProgramData',
          ]
            .filter((k) => process.env[k] !== undefined)
            .map((k) => [k, process.env[k]]),
        )
      : {}),
    HOME: scratch.homeDir,
    TMPDIR: scratch.tmpDir,
    ...(isWin
      ? {
          USERPROFILE: scratch.homeDir,
          TEMP: scratch.tmpDir,
          TMP: scratch.tmpDir,
          APPDATA: scratch.configDir,
          LOCALAPPDATA: scratch.dataDir,
        }
      : {}),
    XDG_CACHE_HOME: scratch.cacheDir,
    XDG_CONFIG_HOME: scratch.configDir,
    XDG_DATA_HOME: scratch.dataDir,
    CARGO_HOME: scratch.cargoHomeDir,
    RUSTUP_HOME: join(homedir(), '.rustup'),
    RUSTUP_AUTO_INSTALL: '0',
  };

  if (overrides) {
    for (const [k, v] of Object.entries(overrides)) {
      if (v === undefined) delete env[k];
      else env[k] = v;
    }
  }
  delete env['NODE_V8_COVERAGE'];
  return env;
}
