/**
 * Windows AppContainer + Job Object confinement launcher integration.
 *
 * Uses the prebuilt Rust helper (`cadre-appcontainer.exe`) shipped in
 * `packages/framework/bin/win32-x64/`. Built on `windows-latest` during CI
 * and framework publish (`x86_64-pc-windows-msvc`).
 *
 * @module runtime/sandbox/windows-appcontainer
 */

import { constants } from 'node:fs';
import { access, stat } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { SandboxUnavailableError, type SandboxLoopbackListener } from './types.js';

export const WINDOWS_LOOPBACK_HANDLES_ENV = 'CADRE_LOOPBACK_HANDLES';
export const WINDOWS_LOOPBACK_PORTS_ENV = 'CADRE_LOOPBACK_PORTS';

export interface WindowsAppContainerConfig {
  readonly profileName: string;
  readonly executable: string;
  readonly args: readonly string[];
  readonly cwd: string;
  readonly env: Readonly<Record<string, string>>;
  readonly readRoots: readonly string[];
  readonly listRoots?: readonly string[];
  readonly writableRoots: readonly string[];
  readonly denyWriteRoots: readonly string[];
  readonly online: boolean;
  readonly loopbackListeners: readonly SandboxLoopbackListener[];
}

function b64(value: string): string {
  return Buffer.from(value, 'utf8').toString('base64');
}

/**
 * Serialize launcher configuration into a line-based base64 directive format
 * so the native helper needs zero external JSON libraries or shell escaping.
 */
export function serializeWindowsLauncherConfig(config: WindowsAppContainerConfig): string {
  const lines: string[] = [
    `PROFILE ${b64(config.profileName)}`,
    `EXE ${b64(config.executable)}`,
    `CWD ${b64(config.cwd)}`,
    `ONLINE ${config.online ? '1' : '0'}`,
  ];
  for (const arg of config.args) {
    lines.push(`ARG ${b64(arg)}`);
  }
  for (const [key, value] of Object.entries(config.env)) {
    lines.push(`ENV ${b64(key)} ${b64(value)}`);
  }
  for (const root of config.readRoots) {
    lines.push(`READ ${b64(root)}`);
  }
  for (const root of config.listRoots ?? []) {
    lines.push(`LIST ${b64(root)}`);
  }
  for (const root of config.writableRoots) {
    lines.push(`WRITE ${b64(root)}`);
  }
  for (const root of config.denyWriteRoots) {
    lines.push(`DENY ${b64(root)}`);
  }
  for (const listener of config.loopbackListeners) {
    lines.push(`LISTENER ${b64(listener.name)}`);
  }
  return `${lines.join('\n')}\n`;
}

/**
 * Return standard Windows system roots that already grant read/execute to
 * ALL APPLICATION PACKAGES (S-1-15-2-1) and must never have their ACLs mutated.
 */
export function windowsProtectedSystemRoots(
  env: Readonly<Record<string, string | undefined>> = process.env,
): string[] {
  const candidates = [
    env['SystemRoot'] ?? env['WINDIR'] ?? 'C:\\Windows',
    env['ProgramFiles'] ?? 'C:\\Program Files',
    env['ProgramFiles(x86)'] ?? 'C:\\Program Files (x86)',
    env['CommonProgramFiles'] ?? 'C:\\Program Files\\Common Files',
    env['CommonProgramFiles(x86)'] ?? 'C:\\Program Files (x86)\\Common Files',
    env['ProgramData'] ?? 'C:\\ProgramData',
  ];
  return [...new Set(candidates.filter((p): p is string => Boolean(p)).map((p) => p.replace(/[/\\]+$/, '')))];
}

/**
 * Returns true if `targetPath` is equal to or inside a Windows OS system root
 * whose ACLs should not be modified by the sandbox launcher.
 */
export function isWindowsSystemRoot(
  targetPath: string,
  env: Readonly<Record<string, string | undefined>> = process.env,
): boolean {
  const lower = targetPath.toLowerCase().replace(/\//g, '\\').replace(/\\+$/, '');
  for (const root of windowsProtectedSystemRoots(env)) {
    const normalizedRoot = root.toLowerCase().replace(/\//g, '\\').replace(/\\+$/, '');
    if (lower === normalizedRoot || lower.startsWith(`${normalizedRoot}\\`)) {
      return true;
    }
  }
  return false;
}

/**
 * Return the expected path to the prebuilt Windows AppContainer helper binary
 * relative to `@cadre-dev/framework`'s package root.
 */
export function windowsAppContainerLauncherPath(
  moduleUrl: string = import.meta.url,
  arch: NodeJS.Architecture = process.arch,
): string {
  const frameworkRoot = resolve(dirname(fileURLToPath(moduleUrl)), '..', '..', '..');
  return join(frameworkRoot, 'bin', `win32-${arch}`, 'cadre-appcontainer.exe');
}

/**
 * Locate and validate the prebuilt `cadre-appcontainer.exe` binary for Windows x64.
 */
export async function resolveWindowsAppContainerLauncher(
  arch: NodeJS.Architecture = process.arch,
): Promise<string> {
  if (arch !== 'x64') {
    throw new SandboxUnavailableError(
      `Windows confinement currently supports x64 only (got ${arch})`,
    );
  }
  const exePath = windowsAppContainerLauncherPath(import.meta.url, arch);
  try {
    await access(exePath, constants.R_OK);
    if ((await stat(exePath)).isFile()) {
      return exePath;
    }
  } catch {
    // Throw descriptive error below.
  }
  throw new SandboxUnavailableError(
    `Windows confinement helper missing at ${exePath}; build packages/framework/native/windows-sandbox for x86_64-pc-windows-msvc`,
  );
}
