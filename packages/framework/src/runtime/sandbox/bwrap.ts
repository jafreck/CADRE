import { isInside } from './path-utils.js';
import type { LinuxBwrapArgsInput } from './types.js';

/**
 * Build Linux bubblewrap (`bwrap`) command arguments for `online-agent` or
 * `offline-verify` confinement.
 */
export function buildLinuxBwrapArgs(input: LinuxBwrapArgsInput): string[] {
  const args: string[] = [
    '--unshare-all',
    '--unshare-user',
    '--disable-userns',
    '--die-with-parent',
    '--new-session',
    '--cap-drop',
    'ALL',
  ];
  if (input.profile === 'online-agent') {
    args.push('--share-net');
  }
  for (const r of input.readRoots) {
    if (!isInside('/dev', r)) {
      args.push('--ro-bind', r, r);
    }
  }
  args.push('--proc', '/proc', '--dev', '/dev');
  for (const w of input.writableDirs) {
    args.push('--bind', w, w);
  }
  for (const ro of input.readOnlyPaths) {
    args.push('--ro-bind', ro, ro);
  }
  args.push('--chdir', input.cwd, '--');
  return args;
}
