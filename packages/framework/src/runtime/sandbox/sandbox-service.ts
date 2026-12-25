/**
 * Host-owned OS confinement and subprocess execution service (`SandboxService`).
 *
 * Implements `SandboxExecutor`, enforcing macOS Seatbelt (`sandbox-exec`) or
 * Linux bubblewrap (`bwrap`) isolation with separate `online-agent` and
 * `offline-verify` profiles, preserving TLS root / `xcrun` / `SecurityServer`
 * read rules, three-axis monotonic timeouts, and detached process-group cleanup.
 *
 * @module runtime/sandbox/sandbox-service
 */

import { execFile, spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { constants, readFileSync } from 'node:fs';
import { access, lstat, mkdir, readFile, realpath, rm, stat, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { devNull, homedir } from 'node:os';
import { delimiter, dirname, isAbsolute, join, resolve } from 'node:path';
import { promisify } from 'node:util';
import { makeTreeRemovable } from '../../util/cow.js';
import { isProcessGroupAlive, stripVSCodeEnv, trackProcess } from '../commands/exec.js';
import { ThreeAxisTimeoutController } from '../process/three-axis-timeout.js';
import { buildLinuxBwrapArgs } from './bwrap.js';
import {
  buildLinuxLoopbackBootstrap,
  closeLoopbackListeners,
  openLoopbackListeners,
  validateLoopbackListeners,
  type ActiveLoopbackListener,
} from './loopback.js';
import {
  configureConfinedToolchain,
  isInside,
  isPathInside,
  pathsOverlap,
  resolveCanonicalMaybeMissing,
  resolveExecutableRealpath,
  resolveWithCanonical,
  SYSTEM_READ_ROOTS,
} from './path-utils.js';
import { buildMacSeatbeltProfile } from './seatbelt.js';
import {
  SandboxPolicyError,
  SandboxUnavailableError,
  type ConfinementCheckResult,
  type ConfinementMechanism,
  type SandboxExecRequest,
  type SandboxExecResult,
  type SandboxExecutor,
  type SandboxServiceOptions,
  type TimeoutAxis,
} from './types.js';
import {
  isWindowsSystemRoot,
  resolveWindowsAppContainerLauncher,
  serializeWindowsLauncherConfig,
} from './windows-appcontainer.js';

export { buildLinuxBwrapArgs, buildLinuxLoopbackBootstrap, buildMacSeatbeltProfile };

let cachedGhTokenPromise: Promise<string | undefined> | undefined;
let cachedAntigravityKeychainAuthPromise: Promise<AntigravityAuthSeed | undefined> | undefined;

interface AntigravityAuthSeed {
  readonly unifiedSession: boolean;
  readonly tokenJson: string;
}

const DEFAULT_ONLINE_AUTH_ENV_KEYS: readonly string[] = [
  'COPILOT_GITHUB_TOKEN',
  'CLAUDE_CODE_OAUTH_TOKEN',
  'ANTHROPIC_API_KEY',
  'GEMINI_API_KEY',
];

const ANTIGRAVITY_UNIFIED_SESSION_REL = '.gemini/antigravity-unified-session';
const ANTIGRAVITY_UNIFIED_TOKEN_REL = '.gemini/antigravity-cli/antigravity-oauth-token-unified';
const ANTIGRAVITY_LEGACY_TOKEN_REL = '.gemini/antigravity-cli/antigravity-oauth-token';
const GO_KEYRING_BASE64_PREFIX = 'go-keyring-base64:';

/** Reset cached host auth lookups (intended for tests). */
export function _resetGhTokenCache(): void {
  cachedGhTokenPromise = undefined;
  cachedAntigravityKeychainAuthPromise = undefined;
}

function decodeGoKeyringSecret(raw: string): string {
  const trimmed = raw.trim();
  if (trimmed.startsWith(GO_KEYRING_BASE64_PREFIX)) {
    return Buffer.from(trimmed.slice(GO_KEYRING_BASE64_PREFIX.length), 'base64').toString('utf-8');
  }
  return trimmed;
}

async function readNonEmptyFile(filePath: string): Promise<string | undefined> {
  try {
    const text = (await readFile(filePath, 'utf-8')).trim();
    return text.length > 0 ? text : undefined;
  } catch {
    return undefined;
  }
}

async function readMacKeychainGenericPassword(service: string, account: string): Promise<string | undefined> {
  try {
    const execFileAsync = promisify(execFile);
    const res = await execFileAsync(
      '/usr/bin/security',
      ['find-generic-password', '-s', service, '-a', account, '-w'],
      { timeout: 5_000, encoding: 'utf-8' },
    );
    const decoded = decodeGoKeyringSecret(res.stdout);
    return decoded.length > 0 ? decoded : undefined;
  } catch {
    return undefined;
  }
}

async function resolveAntigravityAuth(hostHome: string = homedir()): Promise<AntigravityAuthSeed | undefined> {
  const hostUnified = await stat(join(hostHome, ANTIGRAVITY_UNIFIED_SESSION_REL)).then(
    () => true,
    () => false,
  );
  const fileCandidates: ReadonlyArray<readonly [string, boolean]> = hostUnified
    ? [
        [ANTIGRAVITY_UNIFIED_TOKEN_REL, true],
        [ANTIGRAVITY_LEGACY_TOKEN_REL, false],
      ]
    : [
        [ANTIGRAVITY_LEGACY_TOKEN_REL, false],
        [ANTIGRAVITY_UNIFIED_TOKEN_REL, true],
      ];

  for (const [relPath, unifiedSession] of fileCandidates) {
    const tokenJson = await readNonEmptyFile(join(hostHome, relPath));
    if (tokenJson) {
      return { unifiedSession, tokenJson };
    }
  }

  if (process.platform !== 'darwin') return undefined;

  if (!cachedAntigravityKeychainAuthPromise) {
    cachedAntigravityKeychainAuthPromise = (async () => {
      const keychainCandidates: ReadonlyArray<readonly [string, boolean]> = hostUnified
        ? [
            ['antigravity-unified', true],
            ['antigravity', false],
          ]
        : [
            ['antigravity', false],
            ['antigravity-unified', true],
          ];
      for (const [account, unifiedSession] of keychainCandidates) {
        const tokenJson = await readMacKeychainGenericPassword('gemini', account);
        if (tokenJson) {
          return { unifiedSession, tokenJson };
        }
      }
      return undefined;
    })();
  }
  const resolved = await cachedAntigravityKeychainAuthPromise;
  if (!resolved) {
    cachedAntigravityKeychainAuthPromise = undefined;
  }
  return resolved;
}

function validateScratchHomeFiles(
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
      throw new SandboxPolicyError(`Invalid scratchHomeFiles path: ${relPath}`);
    }
    const target = resolve(virtualRoot, relPath);
    if (target === virtualRoot || !isInside(virtualRoot, target)) {
      throw new SandboxPolicyError(`scratchHomeFiles path escapes scratch HOME: ${relPath}`);
    }
    entries.push([relPath, content]);
  }
  return entries;
}

async function resolveCopilotAuthToken(): Promise<string | undefined> {
  if (process.env['COPILOT_GITHUB_TOKEN']) return process.env['COPILOT_GITHUB_TOKEN'];
  if (!cachedGhTokenPromise) {
    cachedGhTokenPromise = (async () => {
      try {
        const execFileAsync = promisify(execFile);
        const res = await execFileAsync('gh', ['auth', 'token'], { timeout: 5_000, encoding: 'utf-8' });
        return res.stdout.trim() || undefined;
      } catch {
        return undefined;
      }
    })();
  }
  return cachedGhTokenPromise;
}

/**
 * Resolve the platform shell executable and arguments for direct (`confinementEnabled: false`)
 * shell execution.
 */
function quoteWindowsCmdArg(arg: string): string {
  const escaped = arg.replaceAll('"', '""');
  return arg.length === 0 || /[\s&()<>^|"%!]/.test(escaped) ? `"${escaped}"` : escaped;
}

function unwrapWindowsCmdWrapper(
  executable: string,
  args: readonly string[],
): { readonly executable: string; readonly args: string[] } | undefined {
  let content: string;
  try {
    content = readFileSync(executable, 'utf8');
  } catch {
    return undefined;
  }
  const lines = content
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0 && line.toLowerCase() !== '@echo off');
  if (lines.length !== 1) return undefined;
  const match = /^"([^"]+)"\s+"([^"]+)"\s+%\*$/.exec(lines[0]!);
  if (!match) return undefined;
  const dir = dirname(executable);
  const expand = (value: string) => value.replaceAll('%~dp0', `${dir}\\`).replaceAll('%dp0%', `${dir}\\`);
  return {
    executable: expand(match[1]!),
    args: [expand(match[2]!), ...args],
  };
}

function resolveSpawnInvocation(
  executable: string,
  args: readonly string[],
  platform: NodeJS.Platform,
  comSpec: string | undefined,
): { readonly executable: string; readonly args: string[]; readonly windowsVerbatimArguments: boolean } {
  if (platform !== 'win32') {
    return { executable, args: [...args], windowsVerbatimArguments: false };
  }
  const base = executable.toLowerCase();
  if (
    (base === 'cmd.exe' || base.endsWith('\\cmd.exe') || base.endsWith('/cmd.exe'))
    && args.length === 4
    && args[0]?.toLowerCase() === '/d'
    && args[1]?.toLowerCase() === '/s'
    && args[2]?.toLowerCase() === '/c'
  ) {
    return {
      executable,
      args: ['/d', '/s', '/c', `"${args[3]}"`],
      windowsVerbatimArguments: true,
    };
  }
  if (/\.(?:cmd|bat)$/i.test(executable)) {
    const unwrapped = unwrapWindowsCmdWrapper(executable, args);
    if (unwrapped) {
      return { executable: unwrapped.executable, args: unwrapped.args, windowsVerbatimArguments: false };
    }
    const inner = [executable, ...args].map(quoteWindowsCmdArg).join(' ');
    return {
      executable: comSpec || 'cmd.exe',
      args: ['/d', '/s', '/c', `"${inner}"`],
      windowsVerbatimArguments: true,
    };
  }
  return { executable, args: [...args], windowsVerbatimArguments: false };
}

export function resolveDirectShellCommand(
  command: string,
  platform: NodeJS.Platform = process.platform,
  comSpec: string | undefined = process.env['ComSpec'] ?? process.env['COMSPEC'],
  shellExecutable?: string,
): { readonly command: string; readonly args: readonly string[] } {
  const explicit = shellExecutable?.trim() || undefined;
  if (platform === 'win32') {
    const exe = explicit ?? (comSpec || 'cmd.exe');
    const isPowerShell = /(?:^|[/\\])(?:pwsh|powershell)(?:\.exe)?$/i.test(exe);
    return {
      command: exe,
      args: isPowerShell ? ['-NoProfile', '-Command', command] : ['/d', '/s', '/c', command],
    };
  }
  return {
    command: explicit ?? '/bin/sh',
    args: ['-c', command],
  };
}

interface StrictRootEntry {
  readonly path: string;
  readonly label?: string;
}

export class SandboxService implements SandboxExecutor {
  readonly confined: boolean;
  private readonly deniedWriteRoots: Set<string>;
  private readonly readOnlyRoots: Set<string>;
  private readonly defaultDenyParentRoots: Set<string>;
  private readonly namedRoots: Map<string, string>;
  private readonly scratchBaseDir: string;
  private readonly allowedLoopbackPorts: Set<number>;
  private readonly extraReadRoots: readonly string[];
  private readonly extraPath: readonly string[];
  private readonly authEnvKeys: readonly string[];

  constructor(options: SandboxServiceOptions) {
    this.confined = options.confinementEnabled ?? true;
    const roots = options.protectedRoots ?? {};
    this.deniedWriteRoots = new Set((roots.deniedWriteRoots ?? []).filter(Boolean).map((p) => resolve(p)));
    this.readOnlyRoots = new Set((roots.readOnlyRoots ?? []).filter(Boolean).map((p) => resolve(p)));
    this.defaultDenyParentRoots = new Set(
      (roots.defaultDenyParentRoots ?? []).filter(Boolean).map((p) => resolve(p)),
    );
    this.namedRoots = new Map<string, string>();
    if (roots.namedRoots) {
      for (const [name, value] of Object.entries(roots.namedRoots)) {
        if (value) {
          this.namedRoots.set(name, resolve(value));
        }
      }
    }
    this.scratchBaseDir = resolve(options.scratchBaseDir);
    this.allowedLoopbackPorts = new Set<number>();
    for (const port of options.allowedLoopbackPorts ?? []) {
      this.addAllowedLoopbackPort(port);
    }
    this.extraReadRoots = [...(options.extraReadRoots ?? [])];
    this.extraPath = [...(options.extraPath ?? [])].map((p) => p.replace(/^~(?=\/|$)/, homedir()));
    this.authEnvKeys = [...new Set([...DEFAULT_ONLINE_AUTH_ENV_KEYS, ...(options.extraAuthEnvKeys ?? [])])];
  }

  /** Dynamically register a loopback TCP port (e.g. local HTTP MCP server) for `online-agent`. */
  addAllowedLoopbackPort(port: number): void {
    if (Number.isInteger(port) && port > 0 && port <= 65535) {
      this.allowedLoopbackPorts.add(port);
    }
  }

  /** Dynamically register a strictly read-only root (auto-readable, non-writable). */
  addReadOnlyRoot(dir: string): void {
    if (dir) {
      this.readOnlyRoots.add(resolve(dir));
    }
  }

  /** Dynamically register a strictly non-writable root (not auto-readable). */
  addDeniedWriteRoot(dir: string): void {
    if (dir) {
      this.deniedWriteRoots.add(resolve(dir));
    }
  }

  /** Dynamically register a default-deny parent container root. */
  addDefaultDenyParentRoot(dir: string): void {
    if (dir) {
      this.defaultDenyParentRoots.add(resolve(dir));
    }
  }

  /**
   * Verify the host OS confinement mechanism actually enforces filesystem and
   * network isolation. Throws `SandboxUnavailableError` if confinement is
   * enabled but broken or missing on this host.
   */
  async verifyConfinement(): Promise<ConfinementCheckResult> {
    if (!this.confined) {
      return { ok: true, confined: false, platform: process.platform, mechanism: 'disabled' };
    }

    const mechanism = await this.verifyBinaryAvailable();
    const probeRoot = join(this.scratchBaseDir, `preflight-${randomUUID()}`);
    const allowedDir = join(probeRoot, 'allowed');
    const forbiddenDir = join(probeRoot, 'forbidden');
    await mkdir(allowedDir, { recursive: true, mode: 0o700 });
    await mkdir(forbiddenDir, { recursive: true, mode: 0o700 });

    const server = createServer((socket) => {
      socket.on('error', () => undefined);
      socket.destroy();
    });
    let listeningPort = 0;
    try {
      await new Promise<void>((res, rej) => {
        server.once('error', rej);
        server.listen(0, '127.0.0.1', () => {
          const addr = server.address();
          if (addr && typeof addr === 'object') listeningPort = addr.port;
          res();
        });
      });

      // 1. Positive write inside allowed dir
      const positiveFile = join(allowedDir, 'probe-ok.txt');
      const posRes = await this.exec({
        command: process.execPath,
        args: ['-e', `require('node:fs').writeFileSync(${JSON.stringify(positiveFile)}, 'ok')`],
        cwd: allowedDir,
        profile: 'offline-verify',
        writableRoots: [allowedDir],
        timeoutMs: 10_000,
      });
      if (posRes.exitCode !== 0) {
        throw new SandboxUnavailableError(
          `Sandbox confinement check positive write failed (exit ${posRes.exitCode}): ${posRes.stderr.trim()}`,
        );
      }

      // 2. Negative write outside allowed dir
      const forbiddenFile = join(forbiddenDir, 'probe-denied.txt');
      const negFsRes = await this.exec({
        command: process.execPath,
        args: ['-e', `require('node:fs').writeFileSync(${JSON.stringify(forbiddenFile)}, 'nope')`],
        cwd: allowedDir,
        profile: 'offline-verify',
        writableRoots: [allowedDir],
        readableRoots: [forbiddenDir],
        timeoutMs: 10_000,
      });
      const escapedExists = await stat(forbiddenFile).then(() => true, () => false);
      if (negFsRes.exitCode === 0 || escapedExists) {
        throw new SandboxUnavailableError(
          'Sandbox confinement check failed: confined process wrote outside allowed writableRoots',
        );
      }

      // 3. Negative network under offline-verify
      const netScript = [
        `const net = require('node:net');`,
        `const s = net.connect({ host: '127.0.0.1', port: ${listeningPort} });`,
        `s.on('connect', () => { s.destroy(); process.exit(0); });`,
        `s.on('error', () => { process.exit(42); });`,
        `setTimeout(() => process.exit(43), 3000);`,
      ].join(' ');
      const negNetRes = await this.exec({
        command: process.execPath,
        args: ['-e', netScript],
        cwd: allowedDir,
        profile: 'offline-verify',
        writableRoots: [allowedDir],
        timeoutMs: 10_000,
      });
      if (negNetRes.exitCode === 0) {
        throw new SandboxUnavailableError(
          'Sandbox confinement check failed: offline-verify process opened a network connection',
        );
      }

      return { ok: true, confined: true, platform: process.platform, mechanism };
    } finally {
      await new Promise<void>((res) => server.close(() => res()));
      await makeTreeRemovable(probeRoot);
      await rm(probeRoot, { recursive: true, force: true }).catch(() => undefined);
    }
  }

  /**
   * Non-throwing health check wrapper around {@link verifyConfinement}.
   * Returns `{ ok: false, reason }` instead of throwing if confinement fails.
   */
  async checkConfinementHealth(): Promise<ConfinementCheckResult> {
    try {
      return await this.verifyConfinement();
    } catch (err) {
      const mechanism: ConfinementMechanism = !this.confined
        ? 'disabled'
        : process.platform === 'darwin'
          ? 'sandbox-exec'
          : process.platform === 'linux'
            ? 'bwrap'
            : process.platform === 'win32'
              ? 'appcontainer'
              : 'disabled';
      return {
        ok: false,
        confined: this.confined,
        platform: process.platform,
        mechanism,
        reason: err instanceof Error ? err.message : String(err),
      };
    }
  }

  async exec(request: SandboxExecRequest): Promise<SandboxExecResult> {
    if (request.signal?.aborted) {
      return {
        exitCode: 130,
        stdout: '',
        stderr: 'Aborted before start',
        durationMs: 0,
        timedOut: false,
        cancelled: true,
      };
    }

    const cwd = resolve(request.cwd);
    const requestedWritable = (request.writableRoots ?? [cwd]).map((p) => resolve(p));
    const requestedReadable = (request.readableRoots ?? []).map((p) => resolve(p));
    validateLoopbackListeners(request.loopbackListeners ?? []);
    if (request.allowLocalLoopback && request.profile !== 'online-agent') {
      throw new SandboxPolicyError('allowLocalLoopback is only permitted under the online-agent profile');
    }
    const scratchHomeFileEntries = validateScratchHomeFiles(request.scratchHomeFiles);
    let unixSocketDir: string | undefined;
    if (request.unixSocketDir !== undefined) {
      const requested = resolve(request.unixSocketDir);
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
      unixSocketDir = canonical;
    }

    // Validate that no requested writable root overlaps a strictly protected root.
    await this.assertWritableRootsSafe(requestedWritable);

    if (!this.confined) {
      if ((request.loopbackListeners ?? []).length > 0) {
        throw new SandboxUnavailableError('Loopback listener handoff requires OS confinement');
      }
      return this.spawnDirect(request, cwd);
    }

    const mechanism = await this.verifyBinaryAvailable();
    const invocationDir = join(this.scratchBaseDir, `inv-${randomUUID()}`);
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

    try {
      const writableDirs = await this.expandCanonicalDirs([...requestedWritable, scratchDir]);
      const readOnlyPaths: string[] = [];
      for (const dir of requestedWritable) {
        const dotGit = join(dir, '.git');
        if (await lstat(dotGit).then(() => true, () => false)) {
          readOnlyPaths.push(...(await resolveCanonicalMaybeMissing(dotGit)));
        }
      }

      const env = this.buildConfinedEnv(request.env, {
        HOME: homeDir,
        TMPDIR: tmpDir,
        ...(process.platform === 'win32'
          ? {
              USERPROFILE: homeDir,
              TEMP: tmpDir,
              TMP: tmpDir,
              APPDATA: configDir,
              LOCALAPPDATA: dataDir,
            }
          : {}),
        XDG_CACHE_HOME: cacheDir,
        XDG_CONFIG_HOME: configDir,
        XDG_DATA_HOME: dataDir,
        CARGO_HOME: cargoHomeDir,
        RUSTUP_HOME: join(homedir(), '.rustup'),
        RUSTUP_AUTO_INSTALL: '0',
      });

      const toolchainReadRoots: string[] = [];
      await configureConfinedToolchain(env, cargoHomeDir, toolchainReadRoots, request.profile);

      // Forward explicit provider credentials ONLY for online-agent (never offline-verify),
      // while respecting explicit caller overrides/unsets in `request.env`.
      if (request.profile === 'online-agent') {
        const hasExplicitEnv = (key: string): boolean =>
          request.env !== undefined && Object.prototype.hasOwnProperty.call(request.env, key);

        for (const key of this.authEnvKeys) {
          if (!hasExplicitEnv(key) && !env[key] && process.env[key]) {
            env[key] = process.env[key];
          }
        }
        if (
          !hasExplicitEnv('COPILOT_GITHUB_TOKEN') &&
          !env['COPILOT_GITHUB_TOKEN'] &&
          !request.shell &&
          /(?:^|[/\\])copilot(?:\.(?:exe|cmd|bat))?$/i.test(request.command)
        ) {
          const token = await resolveCopilotAuthToken();
          if (token) env['COPILOT_GITHUB_TOKEN'] = token;
        }
        if (
          !env['GEMINI_API_KEY'] &&
          !request.shell &&
          /(?:^|[/\\])agy(?:\.(?:exe|cmd|bat))?$/i.test(request.command) &&
          !request.scratchHomeFiles?.[ANTIGRAVITY_UNIFIED_TOKEN_REL] &&
          !request.scratchHomeFiles?.[ANTIGRAVITY_LEGACY_TOKEN_REL]
        ) {
          const agyAuth = await resolveAntigravityAuth();
          if (agyAuth) {
            await mkdir(join(homeDir, '.gemini', 'antigravity-cli'), { recursive: true, mode: 0o700 });
            if (agyAuth.unifiedSession) {
              await writeFile(join(homeDir, ANTIGRAVITY_UNIFIED_SESSION_REL), '', { mode: 0o600 });
              await writeFile(join(homeDir, ANTIGRAVITY_UNIFIED_TOKEN_REL), agyAuth.tokenJson, {
                encoding: 'utf-8',
                mode: 0o600,
              });
            } else {
              await writeFile(join(homeDir, ANTIGRAVITY_LEGACY_TOKEN_REL), agyAuth.tokenJson, {
                encoding: 'utf-8',
                mode: 0o600,
              });
            }
          }
        }
      }

      for (const [relPath, content] of scratchHomeFileEntries) {
        const destPath = join(homeDir, relPath);
        await mkdir(dirname(destPath), { recursive: true, mode: 0o700 });
        await writeFile(destPath, content, { encoding: 'utf-8', mode: 0o600 });
      }

      const resolvedCmd = !request.shell
        ? await resolveExecutableRealpath(request.command, (env['PATH'] ?? '').split(delimiter))
        : undefined;

      const realNodeExec = await realpath(process.execPath);
      const nodePrefix = dirname(dirname(realNodeExec));
      const commandText = request.shell
        ? request.command
        : [request.command, ...(request.args ?? [])].join(' ');
      const needsNodePrefix =
        mechanism !== 'appcontainer' || /\b(?:npm|npx|corepack)(?:\.(?:cmd|bat|exe))?\b/i.test(commandText);
      const resolvedCmdIsNode =
        resolvedCmd !== undefined &&
        mechanism === 'appcontainer' &&
        !needsNodePrefix &&
        resolvedCmd.toLowerCase() === realNodeExec.toLowerCase();
      const readCandidates: string[] = [
        ...SYSTEM_READ_ROOTS,
        ...(needsNodePrefix ? [nodePrefix] : []),
        process.execPath,
        realNodeExec,
        ...(resolvedCmd ? (resolvedCmdIsNode ? [resolvedCmd] : [resolvedCmd, dirname(resolvedCmd)]) : []),
        ...toolchainReadRoots,
        ...this.readOnlyRoots,
        ...this.extraReadRoots,
        ...requestedReadable,
        ...requestedWritable,
        cwd,
      ];
      const readRoots = await resolveWithCanonical(readCandidates);

      const strictDenySet = new Set<string>();
      for (const entry of this.collectStrictProtectedEntries()) {
        for (const variant of await resolveCanonicalMaybeMissing(entry.path)) {
          strictDenySet.add(variant);
        }
      }
      const strictDenyWriteRoots = [...strictDenySet];

      const defaultDenySet = new Set<string>();
      for (const parentRoot of this.defaultDenyParentRoots) {
        for (const variant of await resolveCanonicalMaybeMissing(parentRoot)) {
          defaultDenySet.add(variant);
        }
      }
      const defaultDenyParentRoots = [...defaultDenySet];

      const resolvedShell = request.shell
        ? resolveDirectShellCommand(
            request.command,
            process.platform,
            process.env['ComSpec'] ?? process.env['COMSPEC'],
            typeof request.shell === 'string' ? request.shell : undefined,
          )
        : undefined;
      const targetCmd = resolvedShell ? resolvedShell.command : request.command;
      const targetArgs = resolvedShell ? [...resolvedShell.args] : [...(request.args ?? [])];
      const requestedListeners = request.loopbackListeners ?? [];

      if (mechanism === 'sandbox-exec') {
        const prepared = await openLoopbackListeners(requestedListeners);
        Object.assign(env, prepared.environment);
        try {
          const sbpl = buildMacSeatbeltProfile({
            profile: request.profile,
            readRoots,
            writableDirs,
            strictDenyWriteRoots,
            defaultDenyParentRoots,
            readOnlyPaths,
            allowedLoopbackPorts: [...this.allowedLoopbackPorts],
            allowLocalLoopback: request.allowLocalLoopback,
            unixSocketDir,
            loopbackListenerPorts: prepared.listeners.map(({ port }) => port),
          });
          return await this.spawnProcess(
            '/usr/bin/sandbox-exec',
            ['-p', sbpl, targetCmd, ...targetArgs],
            cwd,
            env,
            request,
            prepared.listeners,
          );
        } finally {
          closeLoopbackListeners(prepared.listeners);
        }
      }

      if (mechanism === 'appcontainer') {
        const launcherExe = await resolveWindowsAppContainerLauncher();
        const configPath = join(invocationDir, 'launcher.cfg');
        const writableLower = new Set(writableDirs.map((p) => p.toLowerCase()));
        const filteredReadRoots = readRoots.filter(
          (p) => !isWindowsSystemRoot(p) && !writableLower.has(p.toLowerCase()),
        );
        const denyWriteRoots = [...new Set([...strictDenyWriteRoots, ...readOnlyPaths])].filter(
          (p) => !isWindowsSystemRoot(p),
        );
        const stringEnv: Record<string, string> = {};
        for (const [k, v] of Object.entries(env)) {
          if (v !== undefined) stringEnv[k] = v;
        }
        const unwrapped = !request.shell && /\.(?:cmd|bat)$/i.test(targetCmd)
          ? unwrapWindowsCmdWrapper(targetCmd, targetArgs)
          : undefined;
        const listRoots = needsNodePrefix
          ? []
          : [dirname(realNodeExec)].filter((p) => !isWindowsSystemRoot(p) && !writableLower.has(p.toLowerCase()));
        await writeFile(
          configPath,
          serializeWindowsLauncherConfig({
            profileName: `cadre.sandbox.${randomUUID().replace(/-/g, '')}`,
            executable: unwrapped ? unwrapped.executable : targetCmd,
            args: unwrapped ? unwrapped.args : targetArgs,
            cwd,
            env: stringEnv,
            readRoots: filteredReadRoots,
            listRoots,
            writableRoots: writableDirs,
            denyWriteRoots,
            online: request.profile === 'online-agent',
            loopbackListeners: requestedListeners,
          }),
          'utf8',
        );
        return await this.spawnProcess(launcherExe, [configPath], cwd, env, request);
      }

      // Linux bubblewrap: overlay any strict deny root nested inside a writable dir as read-only
      // so it stays unwritable even when its parent directory is bound writable.
      const nestedReadOnly = [...new Set([
        ...readOnlyPaths,
        ...strictDenyWriteRoots.filter((denied) =>
          writableDirs.some((w) => denied !== w && isPathInside(w, denied)),
        ),
      ])];
      const existingReadOnly: string[] = [];
      for (const ro of nestedReadOnly) {
        if (await lstat(ro).then(() => true, () => false)) {
          existingReadOnly.push(ro);
        }
      }
      const bwrapCmd = requestedListeners.length > 0 ? process.execPath : targetCmd;
      const bwrapTargetArgs = requestedListeners.length > 0
        ? ['-e', buildLinuxLoopbackBootstrap(requestedListeners, targetCmd, targetArgs)]
        : targetArgs;
      const bwrapArgs = buildLinuxBwrapArgs({
        profile: request.profile,
        cwd,
        readRoots,
        writableDirs,
        readOnlyPaths: existingReadOnly,
      });
      return await this.spawnProcess(
        '/usr/bin/bwrap',
        [...bwrapArgs, bwrapCmd, ...bwrapTargetArgs],
        cwd,
        env,
        request,
      );
    } finally {
      await makeTreeRemovable(invocationDir);
      await rm(invocationDir, { recursive: true, force: true }).catch(() => undefined);
    }
  }

  private collectStrictProtectedEntries(): StrictRootEntry[] {
    const byPath = new Map<string, StrictRootEntry>();
    for (const [label, path] of this.namedRoots) {
      byPath.set(path, { path, label });
    }
    for (const path of this.deniedWriteRoots) {
      if (!byPath.has(path)) {
        byPath.set(path, { path });
      }
    }
    for (const path of this.readOnlyRoots) {
      if (!byPath.has(path)) {
        byPath.set(path, { path });
      }
    }
    return [...byPath.values()];
  }

  private async verifyBinaryAvailable(): Promise<'sandbox-exec' | 'bwrap' | 'appcontainer'> {
    if (process.platform === 'darwin') {
      try {
        await access('/usr/bin/sandbox-exec', constants.X_OK);
        return 'sandbox-exec';
      } catch {
        throw new SandboxUnavailableError('macOS confinement requires /usr/bin/sandbox-exec');
      }
    }
    if (process.platform === 'linux') {
      try {
        await access('/usr/bin/bwrap', constants.X_OK);
        return 'bwrap';
      } catch {
        throw new SandboxUnavailableError('Linux confinement requires /usr/bin/bwrap');
      }
    }
    if (process.platform === 'win32') {
      await resolveWindowsAppContainerLauncher();
      return 'appcontainer';
    }
    throw new SandboxUnavailableError(`OS confinement is not supported on platform ${process.platform}`);
  }

  private async assertWritableRootsSafe(writableRoots: readonly string[]): Promise<void> {
    const strictEntries = this.collectStrictProtectedEntries();
    const strictVariants: Array<{ path: string; label?: string }> = [];
    for (const entry of strictEntries) {
      for (const variant of await resolveCanonicalMaybeMissing(entry.path)) {
        strictVariants.push({ path: variant, label: entry.label });
      }
    }

    const parentVariants: string[] = [];
    for (const parentRoot of this.defaultDenyParentRoots) {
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
        // Reject granting a default-deny parent root itself or any ancestor of it.
        // Specific child directories (e.g. worktrees/<runId>/<leaseId>) are allowed.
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

  private async expandCanonicalDirs(dirs: readonly string[]): Promise<string[]> {
    const set = new Set<string>();
    for (const d of dirs) {
      for (const variant of await resolveCanonicalMaybeMissing(d)) {
        set.add(variant);
      }
    }
    return [...set];
  }

  private buildConfinedEnv(
    overrides: Readonly<Record<string, string | undefined>> | undefined,
    scratchEnv: Record<string, string>,
  ): NodeJS.ProcessEnv {
    const isWin = process.platform === 'win32';
    const pathEntries = [
      ...this.extraPath,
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
      ...scratchEnv,
    };

    if (overrides) {
      for (const [k, v] of Object.entries(overrides)) {
        if (v === undefined) {
          delete env[k];
        } else {
          env[k] = v;
        }
      }
    }
    delete env['NODE_V8_COVERAGE'];
    return env;
  }

  private spawnDirect(request: SandboxExecRequest, cwd: string): Promise<SandboxExecResult> {
    const env: NodeJS.ProcessEnv = stripVSCodeEnv(process.env);
    if (this.extraPath.length > 0) {
      const existingEntries = (env['PATH'] ?? '').split(delimiter).filter(Boolean);
      const mergedPath = [...new Set([...this.extraPath.filter(Boolean), ...existingEntries])];
      env['PATH'] = mergedPath.join(delimiter);
    }
    if (request.env) {
      for (const [k, v] of Object.entries(request.env)) {
        if (v === undefined) {
          delete env[k];
        } else {
          env[k] = v;
        }
      }
    }
    delete env['NODE_V8_COVERAGE'];
    const resolvedShell = request.shell
      ? resolveDirectShellCommand(
          request.command,
          process.platform,
          process.env['ComSpec'] ?? process.env['COMSPEC'],
          typeof request.shell === 'string' ? request.shell : undefined,
        )
      : undefined;
    const cmd = resolvedShell ? resolvedShell.command : request.command;
    const args = resolvedShell ? resolvedShell.args : [...(request.args ?? [])];
    return this.spawnProcess(cmd, args, cwd, env, request);
  }

  private spawnProcess(
    executable: string,
    args: readonly string[],
    cwd: string,
    env: NodeJS.ProcessEnv,
    request: SandboxExecRequest,
    loopbackListeners: readonly ActiveLoopbackListener[] = [],
  ): Promise<SandboxExecResult> {
    if (request.signal?.aborted) {
      return Promise.resolve({
        exitCode: 130,
        stdout: '',
        stderr: 'Aborted before start',
        durationMs: 0,
        timedOut: false,
        cancelled: true,
      });
    }
    const startedAt = performance.now();
    return new Promise<SandboxExecResult>((resolvePromise, rejectPromise) => {
      const useProcessGroup = process.platform !== 'win32';
      const invocation = resolveSpawnInvocation(
        executable,
        args,
        process.platform,
        env['ComSpec'] ?? env['COMSPEC'],
      );
      const options = {
        cwd,
        env,
        detached: useProcessGroup,
        ...(invocation.windowsVerbatimArguments ? { windowsVerbatimArguments: true } : {}),
      };
      const child = loopbackListeners.length === 0
        ? spawn(invocation.executable, invocation.args, { ...options, stdio: ['pipe', 'pipe', 'pipe'] })
        : spawn(invocation.executable, invocation.args, {
            ...options,
            stdio: ['pipe', 'pipe', 'pipe', ...loopbackListeners.map(({ fd }) => fd)],
          });
      closeLoopbackListeners(loopbackListeners);
      trackProcess(child);
      const stdin = child.stdin!;
      const stdout = child.stdout!;
      const stderr = child.stderr!;

      const stdoutChunks: Buffer[] = [];
      const stderrChunks: Buffer[] = [];
      let timedOut = false;
      let timeoutAxis: TimeoutAxis | undefined;
      let cancelled = false;
      let settled = false;
      let hardTimer: ReturnType<typeof setTimeout> | undefined;

      const sendSig = (sig: NodeJS.Signals): void => {
        const pid = child.pid;
        if (useProcessGroup && pid !== undefined && pid > 0) {
          try {
            process.kill(-pid, sig);
            return;
          } catch {
            // Fall back to direct child kill if process group already exited
          }
        }
        try {
          child.kill(sig);
        } catch {
          // Process may have already exited.
        }
      };

      const killChildTree = (): void => {
        sendSig('SIGTERM');
        if (!useProcessGroup && child.pid !== undefined && child.pid > 0) {
          execFile('taskkill', ['/T', '/F', '/PID', String(child.pid)], () => undefined);
        }
        if (hardTimer) clearTimeout(hardTimer);
        hardTimer = setTimeout(() => {
          sendSig('SIGKILL');
        }, 1500);
        hardTimer.unref();
      };

      const effectiveTotalMs = request.totalTimeoutMs ?? request.timeoutMs;
      const timeoutController = new ThreeAxisTimeoutController({
        inactivityTimeoutMs: request.inactivityTimeoutMs,
        progressTimeoutMs: request.progressTimeoutMs,
        totalTimeoutMs: effectiveTotalMs,
        onTimeout: (axis) => {
          timedOut = true;
          timeoutAxis = axis;
          killChildTree();
        },
      });

      stdout.on('data', (chunk: Buffer) => {
        stdoutChunks.push(chunk);
        timeoutController.noteActivity();
        if (request.isProgressChunk || request.onOutputChunk) {
          const text = chunk.toString('utf-8');
          if (request.isProgressChunk?.(text, 'stdout')) {
            timeoutController.noteProgress();
          }
          request.onOutputChunk?.(text, 'stdout');
        }
      });
      stderr.on('data', (chunk: Buffer) => {
        stderrChunks.push(chunk);
        timeoutController.noteActivity();
        if (request.isProgressChunk || request.onOutputChunk) {
          const text = chunk.toString('utf-8');
          if (request.isProgressChunk?.(text, 'stderr')) {
            timeoutController.noteProgress();
          }
          request.onOutputChunk?.(text, 'stderr');
        }
      });

      const onAbort = (): void => {
        cancelled = true;
        killChildTree();
      };
      request.signal?.addEventListener('abort', onAbort, { once: true });
      if (request.signal?.aborted) {
        onAbort();
      }

      const cleanupListeners = (): void => {
        timeoutController.dispose();
        if (hardTimer) {
          clearTimeout(hardTimer);
          hardTimer = undefined;
        }
        request.signal?.removeEventListener('abort', onAbort);
      };

      child.on('error', (err) => {
        if (settled) return;
        settled = true;
        cleanupListeners();
        rejectPromise(err);
      });

      child.on('close', (code, signal) => {
        if (settled) return;
        settled = true;
        if ((timedOut || cancelled) && useProcessGroup && child.pid !== undefined && isProcessGroupAlive(child.pid)) {
          sendSig('SIGKILL');
        }
        cleanupListeners();
        resolvePromise({
          exitCode: code ?? (timedOut ? 124 : cancelled ? 130 : 1),
          stdout: Buffer.concat(stdoutChunks).toString('utf-8'),
          stderr: Buffer.concat(stderrChunks).toString('utf-8'),
          durationMs: Math.max(0, Math.round(performance.now() - startedAt)),
          timedOut,
          ...(timeoutAxis !== undefined ? { timeoutAxis } : {}),
          ...(cancelled ? { cancelled: true } : {}),
          ...(signal ? { signal } : {}),
        });
      });

      stdin.on('error', () => undefined);
      if (request.stdin !== undefined) {
        stdin.end(request.stdin, 'utf-8');
      } else {
        stdin.end();
      }
    });
  }
}
