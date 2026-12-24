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
import { constants, readFileSync, type Dirent } from 'node:fs';
import { access, chmod, lstat, mkdir, readdir, realpath, rm, stat, symlink, writeFile } from 'node:fs/promises';
import { createServer, type Server } from 'node:net';
import { devNull, homedir } from 'node:os';
import { delimiter, dirname, extname, isAbsolute, join, relative, resolve, sep } from 'node:path';
import { promisify } from 'node:util';
import { isProcessGroupAlive, stripVSCodeEnv, trackProcess } from '../commands/exec.js';
import { ThreeAxisTimeoutController } from '../process/three-axis-timeout.js';
import {
  SandboxPolicyError,
  SandboxUnavailableError,
  type ConfinementCheckResult,
  type ConfinementMechanism,
  type LinuxBwrapArgsInput,
  type MacSeatbeltProfileInput,
  type SandboxExecRequest,
  type SandboxExecResult,
  type SandboxExecutor,
  type SandboxLoopbackListener,
  type SandboxServiceOptions,
  type TimeoutAxis,
} from './types.js';
import {
  isWindowsSystemRoot,
  resolveWindowsAppContainerLauncher,
  serializeWindowsLauncherConfig,
} from './windows-appcontainer.js';

let cachedGhTokenPromise: Promise<string | undefined> | undefined;

const LOOPBACK_LISTENER_PORTS_ENV = 'CADRE_LOOPBACK_PORTS';

interface ActiveLoopbackListener {
  readonly name: string;
  readonly port: number;
  readonly fd: number;
  readonly server: Server;
}

interface PreparedLoopbackListeners {
  readonly listeners: readonly ActiveLoopbackListener[];
  readonly environment: Readonly<Record<string, string>>;
}

function listenerFileDescriptor(server: Server): number {
  const handle: unknown = Reflect.get(server, '_handle');
  if (typeof handle !== 'object' || handle === null || !('fd' in handle)) {
    throw new Error('Loopback listener has no file descriptor');
  }
  const fd = Reflect.get(handle, 'fd');
  if (typeof fd !== 'number' || !Number.isInteger(fd) || fd < 0) {
    throw new Error('Loopback listener has an invalid file descriptor');
  }
  return fd;
}

function validateLoopbackListeners(requests: readonly { readonly name: string; readonly host?: '127.0.0.1' }[]): void {
  if (requests.length === 0) return;
  if (process.platform !== 'darwin' && process.platform !== 'linux' && process.platform !== 'win32') {
    throw new SandboxUnavailableError(
      `Loopback listener handoff is not supported on platform ${process.platform}`,
    );
  }
  const names = new Set<string>();
  for (const request of requests) {
    if (!/^[A-Za-z][A-Za-z0-9_.-]{0,63}$/.test(request.name)) {
      throw new SandboxPolicyError(`Invalid loopback listener name: ${request.name}`);
    }
    if (names.has(request.name)) {
      throw new SandboxPolicyError(`Duplicate loopback listener name: ${request.name}`);
    }
    if (request.host !== undefined && request.host !== '127.0.0.1') {
      throw new SandboxPolicyError(`Unsupported loopback listener host: ${request.host}`);
    }
    names.add(request.name);
  }
}

/**
 * Build an inline Node.js bootstrap executed inside Linux bubblewrap's isolated
 * network namespace so loopback listeners are bound inside that namespace and
 * inherited as `LISTEN_FDS` (`fd = 3..N`) with `LISTEN_FDNAMES` and
 * `CADRE_LOOPBACK_PORTS` matching macOS semantics.
 */
export function buildLinuxLoopbackBootstrap(
  listeners: readonly SandboxLoopbackListener[],
  targetCmd: string,
  targetArgs: readonly string[],
): string {
  const names = JSON.stringify(listeners.map(({ name }) => name));
  const cmd = JSON.stringify(targetCmd);
  const args = JSON.stringify(targetArgs);
  return [
    `const net = require('node:net');`,
    `const cp = require('node:child_process');`,
    `const names = ${names};`,
    `(async () => {`,
    `  const servers = [];`,
    `  const ports = {};`,
    `  try {`,
    `    for (const name of names) {`,
    `      const srv = net.createServer();`,
    `      await new Promise((res, rej) => { srv.once('error', rej); srv.listen(0, '127.0.0.1', res); });`,
    `      servers.push(srv);`,
    `      ports[name] = srv.address().port;`,
    `    }`,
    `    const fds = servers.map(s => s._handle.fd);`,
    `    cp.spawnSync('python3', ['-c', 'import fcntl,os,sys\\nfor i in range(int(sys.argv[1])):\\n fd=3+i; fcntl.fcntl(fd,fcntl.F_SETFL,fcntl.fcntl(fd,fcntl.F_GETFL)&~os.O_NONBLOCK)', String(names.length)], { stdio: ['ignore', 'ignore', 'ignore', ...fds] });`,
    `    const env = Object.assign({}, process.env, {`,
    `      LISTEN_FDS: String(names.length),`,
    `      LISTEN_FDNAMES: names.join(':'),`,
    `      ${LOOPBACK_LISTENER_PORTS_ENV}: JSON.stringify(ports),`,
    `    });`,
    `    const child = cp.spawn(${cmd}, ${args}, {`,
    `      cwd: process.cwd(),`,
    `      env,`,
    `      stdio: ['inherit', 'inherit', 'inherit', ...fds],`,
    `    });`,
    `    for (const srv of servers) srv.close();`,
    `    for (const sig of ['SIGTERM', 'SIGINT']) {`,
    `      process.on(sig, () => { try { child.kill(sig); } catch {} });`,
    `    }`,
    `    child.on('error', err => { process.stderr.write(String(err.message) + '\\n'); process.exit(127); });`,
    `    child.on('exit', (code, signal) => {`,
    `      if (signal) process.kill(process.pid, signal);`,
    `      else process.exit(code == null ? 1 : code);`,
    `    });`,
    `  } catch (err) {`,
    `    for (const srv of servers) { if (srv.listening) srv.close(); }`,
    `    process.stderr.write(String(err && err.message || err) + '\\n');`,
    `    process.exit(125);`,
    `  }`,
    `})();`,
  ].join('\n');
}

async function openLoopbackListeners(
  requests: readonly { readonly name: string }[],
): Promise<PreparedLoopbackListeners> {
  const listeners: ActiveLoopbackListener[] = [];
  try {
    for (const request of requests) {
      const server = createServer();
      await new Promise<void>((resolve, reject) => {
        const failed = (error: Error): void => reject(error);
        server.once('error', failed);
        server.listen(0, '127.0.0.1', () => {
          server.off('error', failed);
          resolve();
        });
      });
      const address = server.address();
      if (address === null || typeof address === 'string') {
        throw new Error(`Loopback listener ${request.name} has no TCP address`);
      }
      listeners.push({
        name: request.name,
        port: address.port,
        fd: listenerFileDescriptor(server),
        server,
      });
    }
  } catch (error) {
    closeLoopbackListeners(listeners);
    throw error;
  }
  return {
    listeners,
    environment: listeners.length === 0
      ? {}
      : {
          LISTEN_FDS: String(listeners.length),
          LISTEN_FDNAMES: listeners.map(({ name }) => name).join(':'),
          [LOOPBACK_LISTENER_PORTS_ENV]: JSON.stringify(
            Object.fromEntries(listeners.map(({ name, port }) => [name, port])),
          ),
        },
  };
}

function closeLoopbackListeners(listeners: readonly ActiveLoopbackListener[]): void {
  for (const { server } of listeners) {
    if (server.listening) server.close();
  }
}

const DEFAULT_ONLINE_AUTH_ENV_KEYS: readonly string[] = [
  'COPILOT_GITHUB_TOKEN',
  'CLAUDE_CODE_OAUTH_TOKEN',
  'ANTHROPIC_API_KEY',
];

/** Reset the cached `gh auth token` lookup (intended for tests). */
export function _resetGhTokenCache(): void {
  cachedGhTokenPromise = undefined;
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

async function resolveExecutableRealpath(command: string, pathDirs: readonly string[]): Promise<string | undefined> {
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

async function configureConfinedToolchain(
  env: NodeJS.ProcessEnv,
  cargoHomeDir: string,
  extraReads: string[],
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

  // Symlink only public crates.io registry cache/index read-only into private CARGO_HOME.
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

const SYSTEM_READ_ROOTS: readonly string[] = [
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

function isInside(root: string, candidate: string): boolean {
  const rel = relative(root, candidate);
  return rel === '' || (rel !== '..' && !rel.startsWith(`..${sep}`) && !isAbsolute(rel));
}

function isPathInside(root: string, candidate: string): boolean {
  if (process.platform === 'darwin' || process.platform === 'win32') {
    return isInside(root.toLowerCase(), candidate.toLowerCase());
  }
  return isInside(root, candidate);
}

function pathsOverlap(left: string, right: string): boolean {
  if (process.platform === 'darwin' || process.platform === 'win32') {
    left = left.toLowerCase();
    right = right.toLowerCase();
  }
  return isInside(left, right) || isInside(right, left);
}

async function resolveWithCanonical(paths: readonly string[]): Promise<string[]> {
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

async function resolveCanonicalMaybeMissing(targetPath: string): Promise<string[]> {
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

async function makeTreeRemovable(root: string): Promise<void> {
  const info = await lstat(root).catch(() => undefined);
  if (!info || info.isSymbolicLink()) return;
  if (!info.isDirectory()) {
    if (info.isFile() && (info.mode & 0o200) === 0) {
      await chmod(root, info.mode | 0o200).catch(() => undefined);
    }
    return;
  }
  await chmod(root, 0o700).catch(() => undefined);
  for (const name of await readdir(root).catch(() => [])) {
    await makeTreeRemovable(join(root, name));
  }
}

/**
 * Build a macOS Seatbelt (SBPL) profile enforcing strict filesystem write
 * boundaries and profile-scoped networking (`online-agent` vs `offline-verify`).
 */
export function buildMacSeatbeltProfile(input: MacSeatbeltProfileInput): string {
  const subpathList = (entries: readonly string[]): string =>
    entries.map((p) => `(subpath ${JSON.stringify(p)})`).join(' ');
  const literalList = (entries: readonly string[]): string =>
    entries.map((p) => `(literal ${JSON.stringify(p)})`).join(' ');

  const rules: string[] = [
    '(version 1)',
    '(deny default)',
    '(allow process-exec process-fork sysctl-read file-read-metadata)',
    '(allow file-read* (literal "/"))',
    '(allow signal (target same-sandbox))',
  ];

  if (input.readRoots.length > 0) {
    rules.push(`(allow file-read* file-map-executable ${subpathList(input.readRoots)})`);
  }

  // Deny writes across default-deny parent directories before allowing specific
  // child worktree/cache/scratch grants so sibling state files remain unwritable.
  if (input.defaultDenyParentRoots.length > 0) {
    rules.push(`(deny file-write* ${subpathList(input.defaultDenyParentRoots)})`);
  }

  if (input.writableDirs.length > 0) {
    rules.push(`(allow file-read* file-map-executable file-write* ${subpathList(input.writableDirs)})`);
  }

  rules.push('(allow file-write-data (literal "/dev/null"))');
  rules.push('(deny file-link)');
  // Some tools publish files with link(2). Seatbelt checks both link operands
  // against a path filter, so restricting links to writable roots still
  // excludes every read-only path.
  if (input.writableDirs.length > 0) {
    rules.push(`(allow file-link ${subpathList(input.writableDirs)})`);
  }

  // Explicit post-allow denials: prevent mutating protected roots, renaming
  // granted root directories themselves, or altering worktree `.git` markers.
  const denySubpaths = [...input.strictDenyWriteRoots, ...input.readOnlyPaths];
  const denyLiterals = [...input.writableDirs];
  if (denySubpaths.length > 0 || denyLiterals.length > 0) {
    const parts: string[] = [];
    if (denyLiterals.length > 0) parts.push(literalList(denyLiterals));
    if (denySubpaths.length > 0) parts.push(subpathList(denySubpaths));
    rules.push(`(deny file-write* ${parts.join(' ')})`);
  }
  if (denySubpaths.length > 0) {
    rules.push(`(deny file-link ${subpathList(denySubpaths)})`);
  }

  if (input.profile === 'online-agent') {
    // Security.framework requires com.apple.SecurityServer to load system root CAs
    // from /System/Library/Keychains/SystemRootCertificates.keychain.
    // User and system keychains remain excluded from file-read*.
    const validPorts = input.allowedLoopbackPorts.filter(
      (port) => Number.isInteger(port) && port > 0 && port <= 65535,
    );
    const listenerPorts = (input.loopbackListenerPorts ?? []).filter(
      (port) => Number.isInteger(port) && port > 0 && port <= 65535,
    );
    const outboundTargets = [
      '(remote tcp "*:443")',
      ...[...validPorts, ...listenerPorts].map((port) => `(remote tcp "localhost:${port}")`),
      '(literal "/private/var/run/mDNSResponder")',
    ];
    rules.push(
      `(allow network-outbound ${outboundTargets.join(' ')})`,
      '(allow mach-lookup (global-name "com.apple.dnssd.service") (global-name "com.apple.trustd.agent") (global-name "com.apple.SecurityServer"))',
    );
  } else {
    rules.push('(deny network*)');
    const listenerPorts = (input.loopbackListenerPorts ?? []).filter(
      (port) => Number.isInteger(port) && port > 0 && port <= 65535,
    );
    if (listenerPorts.length > 0) {
      rules.push(
        `(allow network-outbound ${listenerPorts.map((port) => `(remote tcp "localhost:${port}")`).join(' ')})`,
      );
    }
  }

  if (input.unixSocketDir !== undefined) {
    const socketPaths = `(subpath ${JSON.stringify(input.unixSocketDir)})`;
    rules.push(
      '(allow system-socket (socket-domain AF_UNIX))',
      `(allow network-bind (local unix-socket ${socketPaths}))`,
      `(allow network-outbound (remote unix-socket ${socketPaths}))`,
    );
  }

  return rules.join('\n');
}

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
): { readonly command: string; readonly args: readonly string[] } {
  if (platform === 'win32') {
    return {
      command: comSpec || 'cmd.exe',
      args: ['/d', '/s', '/c', command],
    };
  }
  return {
    command: '/bin/sh',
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
      await configureConfinedToolchain(env, cargoHomeDir, toolchainReadRoots);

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
      }

      const resolvedCmd = !request.shell
        ? await resolveExecutableRealpath(request.command, (env['PATH'] ?? '').split(delimiter))
        : undefined;

      const nodePrefix = dirname(dirname(await realpath(process.execPath)));
      const readCandidates: string[] = [
        ...SYSTEM_READ_ROOTS,
        nodePrefix,
        process.execPath,
        ...(resolvedCmd ? [resolvedCmd, dirname(resolvedCmd)] : []),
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

      const resolvedShell = request.shell ? resolveDirectShellCommand(request.command) : undefined;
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
        await writeFile(
          configPath,
          serializeWindowsLauncherConfig({
            profileName: `cadre.sandbox.${randomUUID().replace(/-/g, '')}`,
            executable: unwrapped ? unwrapped.executable : targetCmd,
            args: unwrapped ? unwrapped.args : targetArgs,
            cwd,
            env: stringEnv,
            readRoots: filteredReadRoots,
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
      ...(isWin ? [] : ['/opt/homebrew/bin']),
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
    const resolvedShell = request.shell ? resolveDirectShellCommand(request.command) : undefined;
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
