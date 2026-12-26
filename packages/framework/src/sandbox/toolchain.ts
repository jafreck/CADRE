/**
 * Opt-in toolchain environment and read-root wiring for confined builds
 * (macOS Xcode/CommandLineTools SDK + Rust/Cargo offline registry cache).
 *
 * @module sandbox/toolchain
 */

import type { Dirent } from 'node:fs';
import { mkdir, readdir, realpath, stat, symlink } from 'node:fs/promises';
import { homedir } from 'node:os';
import { delimiter, join } from 'node:path';

export async function configureConfinedToolchain(
  env: NodeJS.ProcessEnv,
  cargoHomeDir: string,
  extraReads: string[],
  online: boolean,
): Promise<void> {
  if (process.platform === 'darwin') {
    let active = '/Library/Developer/CommandLineTools';
    try {
      active = await realpath('/private/var/db/xcode_select_link');
    } catch {
      // Fall back to CommandLineTools when xcode_select_link is absent
    }
    const isClt = active === '/Library/Developer/CommandLineTools';
    if (isClt || active === '/Applications/Xcode.app/Contents/Developer') {
      const bin = isClt
        ? join(active, 'usr', 'bin')
        : join(active, 'Toolchains', 'XcodeDefault.xctoolchain', 'usr', 'bin');
      const sdk = join(
        active,
        ...(isClt ? [] : ['Platforms', 'MacOSX.platform', 'Developer']),
        'SDKs',
        'MacOSX.sdk',
      );
      const sdkIsDir = await stat(sdk).then((s) => s.isDirectory(), () => false);
      if (sdkIsDir) {
        env['DEVELOPER_DIR'] = active;
        env['SDKROOT'] = sdk;
        env['PATH'] = [bin, env['PATH'] ?? ''].filter(Boolean).join(delimiter);
      }
    }
  }

  const hostHome = homedir();
  for (const rustRead of [
    join(hostHome, '.cargo', 'bin'),
    join(hostHome, '.rustup', 'toolchains'),
    join(hostHome, '.rustup', 'settings.toml'),
  ]) {
    try {
      if ((await realpath(rustRead)) === rustRead) {
        extraReads.push(rustRead);
      }
    } catch {
      // Optional toolchain path absent
    }
  }

  const cargoOffline =
    !online
    || env['CARGO_NET_OFFLINE'] === 'true'
    || env['CARGO_NET_OFFLINE'] === '1';

  if (cargoOffline) {
    for (const kind of ['cache', 'index'] as const) {
      const source = join(hostHome, '.cargo', 'registry', kind);
      let items: Dirent[] = [];
      try {
        items = await readdir(source, { withFileTypes: true });
      } catch {
        continue;
      }
      for (const item of items) {
        if (!item.isDirectory() || !/^index\.crates\.io-[0-9a-f]{16}$/.test(item.name)) continue;
        const cache = join(source, item.name);
        try {
          if ((await realpath(cache)) !== cache) continue;
          const dest = join(cargoHomeDir, 'registry', kind);
          await mkdir(dest, { recursive: true, mode: 0o700 });
          await symlink(cache, join(dest, item.name));
          extraReads.push(cache);
        } catch {
          // Ignore inaccessible or pre-existing symlink
        }
      }
    }
  }
}
