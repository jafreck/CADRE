import { chmod, copyFile, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const FIXTURE_SCRIPT = resolve(dirname(fileURLToPath(import.meta.url)), 'fake-agent-cli.mjs');

/**
 * Create a self-contained, cross-platform executable shim that invokes a local
 * copy of `fake-agent-cli.mjs` in `dir` with the current Node binary. Copying
 * the script into `dir` ensures `extraReadRoots: [dir]` covers both the shim
 * and script under real OS confinement (Seatbelt, bwrap, AppContainer).
 */
export async function createFakeCliShim(dir: string, name: string): Promise<string> {
  const localScript = join(dir, 'fake-agent-cli.mjs');
  await copyFile(FIXTURE_SCRIPT, localScript);

  if (process.platform === 'win32') {
    const shimPath = join(dir, `${name}.cmd`);
    await writeFile(shimPath, `@echo off\r\n"${process.execPath}" "${localScript}" %*\r\n`, 'utf8');
    return shimPath;
  }
  const shimPath = join(dir, name);
  const script = `#!/bin/sh\nexec ${JSON.stringify(process.execPath)} ${JSON.stringify(localScript)} "$@"\n`;
  await writeFile(shimPath, script, 'utf8');
  await chmod(shimPath, 0o755);
  return shimPath;
}
