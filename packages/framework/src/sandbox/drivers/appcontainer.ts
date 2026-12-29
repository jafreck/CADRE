/**
 * Windows AppContainer + Job Object confinement driver (`cadre-appcontainer.exe`).
 *
 * @module sandbox/drivers/appcontainer
 */

import { randomUUID } from 'node:crypto';
import { constants } from 'node:fs';
import { access, realpath, stat, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { runProcess, unwrapWindowsCmdWrapper } from '../process-runner.js';
import {
  SandboxUnavailableError,
  type LoopbackListener,
  type PreparedSandboxExec,
  type SandboxCapabilities,
  type SandboxDriver,
  type SandboxExecResult,
} from '../types.js';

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
  readonly loopbackListeners: readonly LoopbackListener[];
}

function b64(value: string): string {
  return Buffer.from(value, 'utf8').toString('base64');
}

export function serializeWindowsLauncherConfig(config: WindowsAppContainerConfig): string {
  const lines: string[] = [
    `PROFILE ${b64(config.profileName)}`,
    `EXE ${b64(config.executable)}`,
    `CWD ${b64(config.cwd)}`,
    `ONLINE ${config.online ? '1' : '0'}`,
  ];
  for (const arg of config.args) lines.push(`ARG ${b64(arg)}`);
  for (const [key, value] of Object.entries(config.env)) lines.push(`ENV ${b64(key)} ${b64(value)}`);
  for (const root of config.readRoots) lines.push(`READ ${b64(root)}`);
  for (const root of config.listRoots ?? []) lines.push(`LIST ${b64(root)}`);
  for (const root of config.writableRoots) lines.push(`WRITE ${b64(root)}`);
  for (const root of config.denyWriteRoots) lines.push(`DENY ${b64(root)}`);
  for (const listener of config.loopbackListeners) lines.push(`LISTENER ${b64(listener.name)}`);
  return `${lines.join('\n')}\n`;
}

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

export function windowsAppContainerLauncherPath(
  moduleUrl: string = import.meta.url,
  arch: NodeJS.Architecture = process.arch,
): string {
  const frameworkRoot = resolve(dirname(fileURLToPath(moduleUrl)), '..', '..', '..');
  return join(frameworkRoot, 'bin', `win32-${arch}`, 'cadre-appcontainer.exe');
}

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

export class AppContainerDriver implements SandboxDriver {
  readonly mechanism = 'appcontainer' as const;
  readonly confined = true;
  readonly capabilities: SandboxCapabilities = Object.freeze({
    loopback: false,
    forwardHostPorts: false,
    loopbackListeners: true,
  });

  async checkAvailable(): Promise<void> {
    if (process.platform !== 'win32') {
      throw new SandboxUnavailableError(
        `AppContainer confinement is only available on Windows (current platform: ${process.platform})`,
      );
    }
    await resolveWindowsAppContainerLauncher();
  }

  async exec(prepared: PreparedSandboxExec): Promise<SandboxExecResult> {
    if (prepared.request.network.mode === 'loopback') {
      throw new SandboxUnavailableError(
        'AppContainer confinement does not support isolated loopback network mode',
      );
    }
    const launcherExe = await resolveWindowsAppContainerLauncher();
    const configPath = join(prepared.invocationDir, 'launcher.cfg');
    const writableLower = new Set(prepared.writableDirs.map((p) => p.toLowerCase()));
    const filteredReadRoots = prepared.readRoots.filter(
      (p) => !isWindowsSystemRoot(p) && !writableLower.has(p.toLowerCase()),
    );
    const denyWriteRoots = [...new Set([...prepared.strictDenyWriteRoots, ...prepared.readOnlyPaths])].filter(
      (p) => !isWindowsSystemRoot(p),
    );
    const stringEnv: Record<string, string> = {};
    for (const [k, v] of Object.entries(prepared.env)) {
      if (v !== undefined) stringEnv[k] = v;
    }
    const unwrapped = !prepared.request.shell && /\.(?:cmd|bat)$/i.test(prepared.targetCommand)
      ? unwrapWindowsCmdWrapper(prepared.targetCommand, prepared.targetArgs)
      : undefined;

    const commandText = prepared.request.shell
      ? prepared.request.command
      : [prepared.request.command, ...(prepared.request.args ?? [])].join(' ');
    const needsNodePrefix = /\b(?:npm|npx|corepack)(?:\.(?:cmd|bat|exe))?\b/i.test(commandText);
    const realNodeExec = await realpath(process.execPath);
    const listRoots = needsNodePrefix
      ? []
      : [dirname(realNodeExec)].filter((p) => !isWindowsSystemRoot(p) && !writableLower.has(p.toLowerCase()));

    await writeFile(
      configPath,
      serializeWindowsLauncherConfig({
        profileName: `cadre.sandbox.${randomUUID().replace(/-/g, '')}`,
        executable: unwrapped ? unwrapped.executable : prepared.targetCommand,
        args: unwrapped ? unwrapped.args : prepared.targetArgs,
        cwd: prepared.cwd,
        env: stringEnv,
        readRoots: filteredReadRoots,
        listRoots,
        writableRoots: prepared.writableDirs,
        denyWriteRoots,
        online: prepared.request.network.mode === 'online',
        loopbackListeners: prepared.listeners,
      }),
      'utf8',
    );

    return runProcess({
      command: launcherExe,
      args: [configPath],
      cwd: prepared.cwd,
      env: prepared.env,
      stdin: prepared.request.stdin,
      timeout: prepared.request.timeout,
      onOutput: prepared.request.onOutput,
      maxBuffer: prepared.request.maxBuffer,
      signal: prepared.request.signal,
    });
  }
}
