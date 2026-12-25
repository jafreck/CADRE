import { constants, type Dirent } from 'node:fs';
import { access, mkdir, readdir, realpath, stat, symlink } from 'node:fs/promises';
import { homedir } from 'node:os';
import { delimiter, dirname, extname, isAbsolute, join, relative, resolve, sep } from 'node:path';
import type { SandboxProfile } from './types.js';

export const SYSTEM_READ_ROOTS: readonly string[] = [
  '/usr',
  '/bin',
  '/sbin',
  '/lib',
  '/lib64',
  '/opt/homebrew',
  '/nix/store',
  '/etc/ssl',
  '/etc/alternatives',
  '/etc/hosts',
  '/etc/localtime',
  '/etc/resolv.conf',
  '/etc/ld.so.cache',
  '/etc/nsswitch.conf',
  '/etc/passwd',
  '/etc/group',
  '/System',
  '/Library/Developer',
  '/Applications/Xcode.app',
  // Full Xcode.app xcrun/xcodebuild reads the license plist and dlopens
  // CoreDevice -> MobileDevice under Apple private frameworks.
  '/Library/Apple/System/Library/PrivateFrameworks',
  '/Library/Preferences/com.apple.dt.Xcode.plist',
  '/private/var/db/xcode_select_link',
  '/dev/null',
  '/dev/urandom',
  '/dev/random',
  '/dev/zero',
];

export function isInside(root: string, candidate: string): boolean {
  const rel = relative(root, candidate);
  return rel === '' || (rel !== '..' && !rel.startsWith(`..${sep}`) && !isAbsolute(rel));
}

export function isPathInside(root: string, candidate: string): boolean {
  if (process.platform === 'darwin' || process.platform === 'win32') {
    return isInside(root.toLowerCase(), candidate.toLowerCase());
  }
  return isInside(root, candidate);
}

export function pathsOverlap(left: string, right: string): boolean {
  if (process.platform === 'darwin' || process.platform === 'win32') {
    left = left.toLowerCase();
    right = right.toLowerCase();
  }
  return isInside(left, right) || isInside(right, left);
}

export async function resolveWithCanonical(paths: readonly string[]): Promise<string[]> {
  const out = new Set<string>();
  for (const p of paths) {
    if (!p || !isAbsolute(p)) continue;
    const abs = resolve(p);
    try {
      const real = await realpath(abs);
      if (dirname(real) === real) continue; // never grant filesystem root
      out.add(abs);
      out.add(real);
    } catch {
      // Path may not exist on this OS; skip read grant.
    }
  }
  return [...out].sort((a, b) => a.length - b.length);
}

export async function resolveCanonicalMaybeMissing(targetPath: string): Promise<string[]> {
  const abs = resolve(targetPath);
  const variants = new Set<string>([abs]);
  const tail: string[] = [];
  let current = abs;
  while (true) {
    try {
      const real = await realpath(current);
      const combined = tail.length === 0 ? real : join(real, ...tail.reverse());
      variants.add(combined);
      break;
    } catch {
      const parent = dirname(current);
      if (parent === current) break;
      tail.push(current.slice(parent.length).replace(/^[/\\]+/, ''));
      current = parent;
    }
  }
  return [...variants];
}

export async function resolveExecutableRealpath(
  command: string,
  pathDirs: readonly string[],
): Promise<string | undefined> {
  if (!command || command.includes(' ')) return undefined;
  const exts = process.platform === 'win32' && !extname(command)
    ? (process.env['PATHEXT'] ?? '.COM;.EXE;.BAT;.CMD').split(';').map((e) => e.trim()).filter(Boolean)
    : [''];
  const bases = isAbsolute(command)
    ? [command]
    : pathDirs.filter(isAbsolute).map((d) => join(d, command));
  for (const base of bases) {
    for (const ext of exts) {
      const candidate = `${base}${ext}`;
      try {
        await access(candidate, process.platform === 'win32' ? constants.R_OK : constants.X_OK);
        if ((await stat(candidate)).isFile()) {
          return await realpath(candidate);
        }
      } catch {
        // Try next candidate
      }
    }
  }
  return undefined;
}

export async function configureConfinedToolchain(
  env: NodeJS.ProcessEnv,
  cargoHomeDir: string,
  extraReads: string[],
  profile: SandboxProfile = 'offline-verify',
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
      let sdkIsDir = false;
      try {
        sdkIsDir = (await stat(sdk)).isDirectory();
      } catch {
        sdkIsDir = false;
      }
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
    profile === 'offline-verify'
    || env['CARGO_NET_OFFLINE'] === 'true'
    || env['CARGO_NET_OFFLINE'] === '1';

  // Symlink only public crates.io registry cache/index read-only into private CARGO_HOME
  // when Cargo runs offline. Under online-agent without CARGO_NET_OFFLINE, Cargo writes
  // downloaded crates and index updates into CARGO_HOME/registry and would hit EPERM
  // through a read-only symlink.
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
