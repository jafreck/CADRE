/**
 * Sandbox filesystem policy validation and canonical path resolution.
 *
 * @module sandbox/policy
 */

import { constants } from 'node:fs';
import { access, lstat, realpath, stat } from 'node:fs/promises';
import { dirname, extname, isAbsolute, join, relative, resolve, sep } from 'node:path';
import { SandboxPolicyError, type SandboxProtectedRoots } from './types.js';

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

export async function expandCanonicalDirs(dirs: readonly string[]): Promise<string[]> {
  const set = new Set<string>();
  for (const d of dirs) {
    for (const variant of await resolveCanonicalMaybeMissing(d)) {
      set.add(variant);
    }
  }
  return [...set];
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

export function validateScratchFiles(
  files: Readonly<Record<string, string>> | undefined,
): Array<readonly [string, string]> {
  if (!files) return [];
  const entries: Array<readonly [string, string]> = [];
  const virtualRoot = resolve('/cadre-scratch-home');
  for (const [relPath, content] of Object.entries(files)) {
    if (
      !relPath
      || relPath.includes('\0')
      || isAbsolute(relPath)
      || relPath.startsWith('\\')
      || /^[A-Za-z]:/.test(relPath)
      || relPath.split(/[/\\]/).includes('..')
    ) {
      throw new SandboxPolicyError(`Invalid scratchFiles path: ${relPath}`);
    }
    const target = resolve(virtualRoot, relPath);
    if (target === virtualRoot || !isInside(virtualRoot, target)) {
      throw new SandboxPolicyError(`scratchFiles path escapes scratch HOME: ${relPath}`);
    }
    entries.push([relPath, content]);
  }
  return entries;
}

export async function validateUnixSocketDir(
  unixSocketDir: string | undefined,
  requestedWritable: readonly string[],
): Promise<string | undefined> {
  if (unixSocketDir === undefined) return undefined;
  const requested = resolve(unixSocketDir);
  const canonical = await realpath(requested).catch(() => {
    throw new SandboxPolicyError(`Unix socket directory does not exist: ${requested}`);
  });
  if (!(await stat(canonical)).isDirectory()) {
    throw new SandboxPolicyError(`Unix socket path is not a directory: ${requested}`);
  }
  const writable = (await Promise.all(requestedWritable.map(resolveCanonicalMaybeMissing))).flat();
  if (!writable.some((root) => root !== canonical && isPathInside(root, canonical))) {
    throw new SandboxPolicyError(
      `Unix socket directory ${requested} must be inside a writable root`,
    );
  }
  return canonical;
}

export async function collectGitMarkerReadOnlyPaths(
  requestedWritable: readonly string[],
): Promise<string[]> {
  const readOnlyPaths: string[] = [];
  for (const dir of requestedWritable) {
    const dotGit = join(dir, '.git');
    if (await lstat(dotGit).then(() => true, () => false)) {
      readOnlyPaths.push(...(await resolveCanonicalMaybeMissing(dotGit)));
    }
  }
  return readOnlyPaths;
}

export interface ProtectedRootSets {
  readonly deniedWriteRoots: Set<string>;
  readonly readOnlyRoots: Set<string>;
  readonly defaultDenyParentRoots: Set<string>;
  readonly namedRoots: Map<string, string>;
}

export function createProtectedRootSets(roots?: SandboxProtectedRoots): ProtectedRootSets {
  const deniedWriteRoots = new Set((roots?.deniedWriteRoots ?? []).filter(Boolean).map((p) => resolve(p)));
  const readOnlyRoots = new Set((roots?.readOnlyRoots ?? []).filter(Boolean).map((p) => resolve(p)));
  const defaultDenyParentRoots = new Set(
    (roots?.defaultDenyParentRoots ?? []).filter(Boolean).map((p) => resolve(p)),
  );
  const namedRoots = new Map<string, string>();
  if (roots?.namedRoots) {
    for (const [name, value] of Object.entries(roots.namedRoots)) {
      if (value) namedRoots.set(name, resolve(value));
    }
  }
  return { deniedWriteRoots, readOnlyRoots, defaultDenyParentRoots, namedRoots };
}

export function collectStrictProtectedEntries(
  sets: ProtectedRootSets,
): Array<{ readonly path: string; readonly label?: string }> {
  const byPath = new Map<string, { readonly path: string; readonly label?: string }>();
  for (const [label, path] of sets.namedRoots) {
    byPath.set(path, { path, label });
  }
  for (const path of sets.deniedWriteRoots) {
    if (!byPath.has(path)) byPath.set(path, { path });
  }
  for (const path of sets.readOnlyRoots) {
    if (!byPath.has(path)) byPath.set(path, { path });
  }
  return [...byPath.values()];
}

export async function assertWritableRootsSafe(
  writableRoots: readonly string[],
  sets: ProtectedRootSets,
): Promise<void> {
  const strictEntries = collectStrictProtectedEntries(sets);
  const strictVariants: Array<{ path: string; label?: string }> = [];
  for (const entry of strictEntries) {
    for (const variant of await resolveCanonicalMaybeMissing(entry.path)) {
      strictVariants.push({ path: variant, label: entry.label });
    }
  }

  const parentVariants: string[] = [];
  for (const parentRoot of sets.defaultDenyParentRoots) {
    parentVariants.push(...(await resolveCanonicalMaybeMissing(parentRoot)));
  }

  for (const root of writableRoots) {
    const variants = await resolveCanonicalMaybeMissing(root);
    for (const candidate of variants) {
      for (const forbidden of strictVariants) {
        if (pathsOverlap(candidate, forbidden.path)) {
          const detail = forbidden.label
            ? `${forbidden.label} (${forbidden.path})`
            : forbidden.path;
          throw new SandboxPolicyError(
            `Writable root ${root} overlaps protected root ${detail}`,
          );
        }
      }
      for (const parent of parentVariants) {
        if (isPathInside(candidate, parent)) {
          throw new SandboxPolicyError(
            `Writable root ${root} must not equal or contain protected parent root ${parent}`,
          );
        }
      }
    }
  }
}
