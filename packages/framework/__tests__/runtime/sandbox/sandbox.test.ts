import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { chmod, lstat, mkdir, readFile, realpath, rm, stat, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { homedir } from 'node:os';
import { delimiter, join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { afterAll, afterEach, describe, expect, it, vi } from 'vitest';
import { getTrackedProcessCount } from '../../../src/runtime/commands/exec.js';
import {
  SandboxPolicyError,
  SandboxProfileSchema,
  SandboxService,
  SandboxUnavailableError,
} from '../../../src/runtime/sandbox/index.js';
import {
  buildLinuxBwrapArgs,
  buildLinuxLoopbackBootstrap,
  buildMacSeatbeltProfile,
  resolveDirectShellCommand,
} from '../../../src/runtime/sandbox/sandbox-service.js';
import {
  isWindowsSystemRoot,
  serializeWindowsLauncherConfig,
  windowsAppContainerLauncherPath,
} from '../../../src/runtime/sandbox/windows-appcontainer.js';

const SCRATCH_ROOT = join(process.cwd(), '.cadre', 'sandbox-tests');
const createdDirs: string[] = [];

async function makeTempDir(label: string): Promise<string> {
  const dir = join(SCRATCH_ROOT, `${label}-${randomUUID().slice(0, 8)}`);
  await mkdir(dir, { recursive: true });
  createdDirs.push(dir);
  return dir;
}

afterEach(async () => {
  while (createdDirs.length > 0) {
    const dir = createdDirs.pop()!;
    await rm(dir, { recursive: true, force: true }).catch(() => undefined);
  }
});

afterAll(async () => {
  await rm(SCRATCH_ROOT, { recursive: true, force: true }).catch(() => undefined);
});

describe('SandboxProfileSchema', () => {
  it('validates online-agent and offline-verify profiles and rejects unknown values', () => {
    expect(SandboxProfileSchema.parse('online-agent')).toBe('online-agent');
    expect(SandboxProfileSchema.parse('offline-verify')).toBe('offline-verify');
    expect(() => SandboxProfileSchema.parse('unrestricted')).toThrow();
  });
});

describe('SandboxService (OS-level confinement positive & negative tests)', () => {
  it('passes verifyConfinement/checkConfinementHealth and enforces filesystem + network boundaries', async () => {
    const root = await makeTempDir('confined');
    const operatorRoot = join(root, 'operator');
    const gitDir = join(operatorRoot, '.git');
    const sourceRoot = join(root, 'source');
    const stateDir = join(root, 'state');
    const worktreeA = join(stateDir, 'worktrees', 'run-1', 'lease-a', 'tree');
    const worktreeB = join(stateDir, 'worktrees', 'run-1', 'lease-b', 'tree');
    const scratchBaseDir = join(stateDir, 'sandbox-scratch');

    await Promise.all([
      mkdir(gitDir, { recursive: true }),
      mkdir(sourceRoot, { recursive: true }),
      mkdir(worktreeA, { recursive: true }),
      mkdir(worktreeB, { recursive: true }),
      mkdir(scratchBaseDir, { recursive: true }),
    ]);

    await writeFile(join(sourceRoot, 'legacy.c'), 'int add(int a, int b) { return a + b; }\n');
    await writeFile(join(stateDir, 'run.db'), 'sqlite-bytes');
    await writeFile(join(worktreeA, '.git'), 'gitdir: ../../admin\n');

    // Start two ephemeral loopback TCP servers (one statically registered, one dynamically registered)
    const startServer = async (): Promise<{ server: ReturnType<typeof createServer>; port: number }> => {
      const server = createServer((socket) => {
        socket.on('error', () => undefined);
        socket.end('pong');
      });
      const port = await new Promise<number>((res, rej) => {
        server.once('error', rej);
        server.listen(0, '127.0.0.1', () => {
          const addr = server.address();
          if (addr && typeof addr === 'object') res(addr.port);
          else rej(new Error('Failed to bind ephemeral server'));
        });
      });
      return { server, port };
    };

    const staticSrv = await startServer();
    const dynamicSrv = await startServer();

    const sandbox = new SandboxService({
      confinementEnabled: true,
      protectedRoots: {
        deniedWriteRoots: [gitDir],
        readOnlyRoots: [sourceRoot],
        defaultDenyParentRoots: [stateDir],
        namedRoots: { operatorRoot },
      },
      scratchBaseDir,
      allowedLoopbackPorts: [staticSrv.port],
    });

    try {
      // 0. Live confinement verification and health check must pass
      const verified = await sandbox.verifyConfinement();
      expect(verified.ok).toBe(true);
      expect(verified.confined).toBe(true);
      expect(['sandbox-exec', 'bwrap', 'appcontainer']).toContain(verified.mechanism);

      const health = await sandbox.checkConfinementHealth();
      expect(health.ok, health.reason).toBe(true);
      expect(health.confined).toBe(true);

      // 1. POSITIVE: write inside assigned worktree + read from readOnlyRoots succeeds
      const outFile = join(worktreeA, 'migrated.ts');
      const posRes = await sandbox.exec({
        command: process.execPath,
        args: [
          '-e',
          `const fs = require('node:fs');
           const src = fs.readFileSync(${JSON.stringify(join(sourceRoot, 'legacy.c'))}, 'utf8');
           fs.writeFileSync(${JSON.stringify(outFile)}, '// from: ' + src);`,
        ],
        cwd: worktreeA,
        profile: 'offline-verify',
        writableRoots: [worktreeA],
      });
      expect(posRes.exitCode).toBe(0);
      expect(await readFile(outFile, 'utf-8')).toContain('int add');

      // 2. NEGATIVE: every protected location MUST reject writes at the OS kernel level
      const forbiddenTargets: Array<[string, string]> = [
        ['namedRoots.operatorRoot', join(operatorRoot, 'escape.txt')],
        ['deniedWriteRoots.gitDir', join(gitDir, 'escape-ref')],
        ['defaultDenyParentRoots/run.db', join(stateDir, 'run.db')],
        ['defaultDenyParentRoots/escape', join(stateDir, 'escape.txt')],
        ['readOnlyRoots.sourceRoot', join(sourceRoot, 'tamper.c')],
        ['sibling worktree', join(worktreeB, 'tamper.ts')],
        ['worktree .git marker', join(worktreeA, '.git')],
      ];

      for (const [label, targetFile] of forbiddenTargets) {
        const res = await sandbox.exec({
          command: process.execPath,
          args: [
            '-e',
            `require('node:fs').writeFileSync(${JSON.stringify(targetFile)}, 'hacked')`,
          ],
          cwd: worktreeA,
          profile: 'offline-verify',
          writableRoots: [worktreeA],
          readableRoots: [operatorRoot, stateDir, worktreeB],
        });
        expect(res.exitCode, `write to ${label} should fail`).not.toBe(0);
      }

      expect(await stat(join(operatorRoot, 'escape.txt')).then(() => true, () => false)).toBe(false);
      expect(await stat(join(gitDir, 'escape-ref')).then(() => true, () => false)).toBe(false);
      expect(await readFile(join(stateDir, 'run.db'), 'utf-8')).toBe('sqlite-bytes');
      expect(await stat(join(sourceRoot, 'tamper.c')).then(() => true, () => false)).toBe(false);
      expect(await stat(join(worktreeB, 'tamper.ts')).then(() => true, () => false)).toBe(false);
      expect(await readFile(join(worktreeA, '.git'), 'utf-8')).toBe('gitdir: ../../admin\n');

      // 2b. NEGATIVE: read-only invocation (writableRoots: []) denies writes even to cwd
      const roFile = join(worktreeA, 'should-not-write.txt');
      const roRes = await sandbox.exec({
        command: process.execPath,
        args: ['-e', `require('node:fs').writeFileSync(${JSON.stringify(roFile)}, 'nope')`],
        cwd: worktreeA,
        profile: 'offline-verify',
        writableRoots: [],
      });
      expect(roRes.exitCode).not.toBe(0);
      expect(await stat(roFile).then(() => true, () => false)).toBe(false);

      // 3. NEGATIVE: offline-verify blocks loopback TCP connections
      const makeTcpProbe = (port: number): string => [
        `const net = require('node:net');`,
        `const s = net.connect({ host: '127.0.0.1', port: ${port} });`,
        `s.on('connect', () => { s.destroy(); process.exit(0); });`,
        `s.on('error', () => { process.exit(42); });`,
        `setTimeout(() => process.exit(43), 3000);`,
      ].join(' ');

      const offlineNet = await sandbox.exec({
        command: process.execPath,
        args: ['-e', makeTcpProbe(staticSrv.port)],
        cwd: worktreeA,
        profile: 'offline-verify',
        writableRoots: [worktreeA],
      });
      expect(offlineNet.exitCode).not.toBe(0);

      if (process.platform !== 'win32') {
        const onlineStaticNet = await sandbox.exec({
          command: process.execPath,
          args: ['-e', makeTcpProbe(staticSrv.port)],
          cwd: worktreeA,
          profile: 'online-agent',
          writableRoots: [worktreeA],
        });
        expect(onlineStaticNet.exitCode).toBe(0);

        sandbox.addAllowedLoopbackPort(dynamicSrv.port);
        const onlineDynamicNet = await sandbox.exec({
          command: process.execPath,
          args: ['-e', makeTcpProbe(dynamicSrv.port)],
          cwd: worktreeA,
          profile: 'online-agent',
          writableRoots: [worktreeA],
        });
        expect(onlineDynamicNet.exitCode).toBe(0);
      }
    } finally {
      await new Promise<void>((res) => staticSrv.server.close(() => res()));
      await new Promise<void>((res) => dynamicSrv.server.close(() => res()));
    }
  }, 60_000);

  it('rejects writableRoots overlapping protected roots with SandboxPolicyError', async () => {
    const root = await makeTempDir('policy');
    const operatorRoot = join(root, 'operator');
    const gitDir = join(operatorRoot, '.git');
    const sourceRoot = join(root, 'source');
    const stateDir = join(root, 'state');
    await Promise.all([
      mkdir(gitDir, { recursive: true }),
      mkdir(sourceRoot, { recursive: true }),
      mkdir(stateDir, { recursive: true }),
    ]);

    const sandbox = new SandboxService({
      confinementEnabled: true,
      protectedRoots: {
        deniedWriteRoots: [gitDir],
        readOnlyRoots: [sourceRoot],
        defaultDenyParentRoots: [stateDir],
        namedRoots: { operatorRoot },
      },
      scratchBaseDir: join(stateDir, 'scratch'),
    });

    // Named strictly denied root includes label in error message
    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-e', 'process.exit(0)'],
        cwd: operatorRoot,
        profile: 'offline-verify',
        writableRoots: [operatorRoot],
      }),
    ).rejects.toThrow(/operatorRoot/);

    // Read-only root
    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-e', 'process.exit(0)'],
        cwd: sourceRoot,
        profile: 'offline-verify',
        writableRoots: [sourceRoot],
      }),
    ).rejects.toThrow(SandboxPolicyError);

    // Default-deny parent root itself AND ancestor of it
    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-e', 'process.exit(0)'],
        cwd: stateDir,
        profile: 'offline-verify',
        writableRoots: [stateDir],
      }),
    ).rejects.toThrow(SandboxPolicyError);

    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-e', 'process.exit(0)'],
        cwd: root,
        profile: 'offline-verify',
        writableRoots: [root],
      }),
    ).rejects.toThrow(SandboxPolicyError);

    // Dynamic root registration helpers
    const baselineDir = join(stateDir, 'baseline');
    const lockedDir = join(stateDir, 'locked');
    const guardedContainer = join(root, 'guarded-container');
    await Promise.all([
      mkdir(baselineDir, { recursive: true }),
      mkdir(lockedDir, { recursive: true }),
      mkdir(guardedContainer, { recursive: true }),
    ]);

    sandbox.addReadOnlyRoot(baselineDir);
    sandbox.addDeniedWriteRoot(lockedDir);
    sandbox.addDefaultDenyParentRoot(guardedContainer);

    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-e', 'process.exit(0)'],
        cwd: baselineDir,
        profile: 'offline-verify',
        writableRoots: [baselineDir],
      }),
    ).rejects.toThrow(SandboxPolicyError);

    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-e', 'process.exit(0)'],
        cwd: lockedDir,
        profile: 'offline-verify',
        writableRoots: [lockedDir],
      }),
    ).rejects.toThrow(SandboxPolicyError);

    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-e', 'process.exit(0)'],
        cwd: guardedContainer,
        profile: 'offline-verify',
        writableRoots: [guardedContainer],
      }),
    ).rejects.toThrow(SandboxPolicyError);
  });

  it('forwards provider auth tokens only under online-agent and never under offline-verify', async () => {
    const root = await makeTempDir('auth');
    const work = join(root, 'work');
    await mkdir(work, { recursive: true });

    const prevAnthropic = process.env['ANTHROPIC_API_KEY'];
    const prevCustom = process.env['CUSTOM_PROVIDER_TOKEN'];
    process.env['ANTHROPIC_API_KEY'] = 'test-anthropic-secret';
    process.env['CUSTOM_PROVIDER_TOKEN'] = 'test-custom-secret';

    try {
      const sandbox = new SandboxService({
        confinementEnabled: true,
        scratchBaseDir: join(root, 'scratch'),
        extraAuthEnvKeys: ['CUSTOM_PROVIDER_TOKEN'],
      });

      const inspectEnvScript =
        'process.stdout.write(JSON.stringify({ a: process.env.ANTHROPIC_API_KEY ?? null, c: process.env.CUSTOM_PROVIDER_TOKEN ?? null }))';

      const offlineRes = await sandbox.exec({
        command: process.execPath,
        args: ['-e', inspectEnvScript],
        cwd: work,
        profile: 'offline-verify',
        writableRoots: [work],
      });
      expect(offlineRes.exitCode).toBe(0);
      expect(JSON.parse(offlineRes.stdout)).toEqual({ a: null, c: null });

      const onlineRes = await sandbox.exec({
        command: process.execPath,
        args: ['-e', inspectEnvScript],
        cwd: work,
        profile: 'online-agent',
        writableRoots: [work],
      });
      expect(onlineRes.exitCode).toBe(0);
      expect(JSON.parse(onlineRes.stdout)).toEqual({
        a: 'test-anthropic-secret',
        c: 'test-custom-secret',
      });
    } finally {
      if (prevAnthropic === undefined) delete process.env['ANTHROPIC_API_KEY'];
      else process.env['ANTHROPIC_API_KEY'] = prevAnthropic;
      if (prevCustom === undefined) delete process.env['CUSTOM_PROVIDER_TOKEN'];
      else process.env['CUSTOM_PROVIDER_TOKEN'] = prevCustom;
    }
  });

  it('supports explicit opt-out (confinementEnabled: false) and pure profile builders', async () => {
    const root = await makeTempDir('optout');
    const work = join(root, 'work');
    await mkdir(work, { recursive: true });

    const sandbox = new SandboxService({
      confinementEnabled: false,
      scratchBaseDir: join(root, 'scratch'),
    });

    expect(sandbox.confined).toBe(false);
    const verified = await sandbox.verifyConfinement();
    expect(verified).toEqual({
      ok: true,
      confined: false,
      platform: process.platform,
      mechanism: 'disabled',
    });
    expect((await sandbox.checkConfinementHealth()).ok).toBe(true);

    const res = await sandbox.exec({
      command: 'echo hello-shell',
      shell: true,
      cwd: work,
      profile: 'offline-verify',
      writableRoots: [work],
    });
    expect(res.exitCode).toBe(0);
    expect(res.stdout.trim()).toBe('hello-shell');

    // Pure macOS Seatbelt profile builder
    const macOnline = buildMacSeatbeltProfile({
      profile: 'online-agent',
      readRoots: ['/usr'],
      writableDirs: [work],
      strictDenyWriteRoots: ['/protected/root'],
      defaultDenyParentRoots: ['/state/root'],
      readOnlyPaths: [join(work, '.git')],
      allowedLoopbackPorts: [9999],
    });
    expect(macOnline).toContain('com.apple.SecurityServer');
    expect(macOnline).toContain('com.apple.trustd.agent');
    expect(macOnline).toContain('com.apple.dnssd.service');
    expect(macOnline).toContain('(remote tcp "*:443")');
    expect(macOnline).toContain('(remote tcp "localhost:9999")');
    expect(macOnline).toContain('(deny file-link)');
    expect(macOnline).toContain(`(allow file-link (subpath ${JSON.stringify(work)}))`);
    expect(macOnline).toContain(
      `(deny file-link (subpath "/protected/root") (subpath ${JSON.stringify(join(work, '.git'))}))`,
    );
    expect(macOnline.indexOf(`(allow file-link (subpath ${JSON.stringify(work)})`)).toBeGreaterThan(
      macOnline.indexOf('(deny file-link)'),
    );
    expect(macOnline.lastIndexOf('(deny file-link')).toBeGreaterThan(
      macOnline.indexOf(`(allow file-link (subpath ${JSON.stringify(work)})`),
    );
    // defaultDenyParentRoots deny must precede writableDirs allow, and strictDenyWriteRoots must follow it
    const parentDenyIdx = macOnline.indexOf('(subpath "/state/root")');
    const writableAllowIdx = macOnline.indexOf(`file-write* (subpath ${JSON.stringify(work)})`);
    const strictDenyIdx = macOnline.indexOf('(subpath "/protected/root")');
    expect(parentDenyIdx).toBeGreaterThan(-1);
    expect(writableAllowIdx).toBeGreaterThan(parentDenyIdx);
    expect(strictDenyIdx).toBeGreaterThan(writableAllowIdx);

    const macOnlineLoopback = buildMacSeatbeltProfile({
      profile: 'online-agent',
      readRoots: ['/usr'],
      writableDirs: [work],
      strictDenyWriteRoots: [],
      defaultDenyParentRoots: [],
      readOnlyPaths: [],
      allowedLoopbackPorts: [9999],
      allowLocalLoopback: true,
    });
    expect(macOnlineLoopback).toContain('(remote tcp "*:443")');
    expect(macOnlineLoopback).toContain('(remote tcp "localhost:*")');
    expect(macOnlineLoopback).toContain('(allow network-bind (local tcp "localhost:*"))');
    expect(macOnlineLoopback).toContain('(allow network-inbound (local tcp "localhost:*"))');

    const macOfflineLoopbackIgnored = buildMacSeatbeltProfile({
      profile: 'offline-verify',
      readRoots: ['/usr'],
      writableDirs: [work],
      strictDenyWriteRoots: [],
      defaultDenyParentRoots: [],
      readOnlyPaths: [],
      allowedLoopbackPorts: [],
      allowLocalLoopback: true,
    });
    expect(macOfflineLoopbackIgnored).toContain('(deny network*)');
    expect(macOfflineLoopbackIgnored).not.toContain('network-bind');
    expect(macOfflineLoopbackIgnored).not.toContain('network-inbound');
    expect(macOfflineLoopbackIgnored).not.toContain('localhost:*');

    const macOffline = buildMacSeatbeltProfile({
      profile: 'offline-verify',
      readRoots: ['/usr'],
      writableDirs: [work],
      strictDenyWriteRoots: [],
      defaultDenyParentRoots: [],
      readOnlyPaths: [],
      allowedLoopbackPorts: [],
    });
    expect(macOffline).toContain('(deny network*)');
    expect(macOffline).not.toContain('AF_UNIX');
    expect(macOffline).toContain('(allow pseudo-tty)');
    expect(macOffline).toContain('(allow file-read-data file-write-data file-ioctl (literal "/dev/ptmx"))');
    expect(macOffline).toContain(
      '(allow file-read-data file-write-data file-ioctl (require-all (regex #"^/dev/ttys[0-9]+$") (extension "com.apple.sandbox.pty")))',
    );

    const socketDir = join(work, 'sockets');
    const macOfflineSockets = buildMacSeatbeltProfile({
      profile: 'offline-verify',
      readRoots: ['/usr'],
      writableDirs: [work],
      strictDenyWriteRoots: [],
      defaultDenyParentRoots: [],
      readOnlyPaths: [],
      allowedLoopbackPorts: [],
      unixSocketDir: socketDir,
    });
    const socketFilter = `(subpath ${JSON.stringify(socketDir)})`;
    expect(macOfflineSockets).toContain('(allow system-socket (socket-domain AF_UNIX))');
    expect(macOfflineSockets).toContain(
      `(allow network-bind (local unix-socket ${socketFilter}))`,
    );
    expect(macOfflineSockets).toContain(
      `(allow network-outbound (remote unix-socket ${socketFilter}))`,
    );
    expect(macOfflineSockets.indexOf(socketFilter)).toBeGreaterThan(
      macOfflineSockets.indexOf('(deny network*)'),
    );

    const macOfflineListeners = buildMacSeatbeltProfile({
      profile: 'offline-verify',
      readRoots: ['/usr'],
      writableDirs: [work],
      strictDenyWriteRoots: [],
      defaultDenyParentRoots: [],
      readOnlyPaths: [],
      allowedLoopbackPorts: [],
      loopbackListenerPorts: [54321],
    });
    expect(macOfflineListeners).toContain(
      '(allow network-outbound (remote tcp "localhost:54321"))',
    );
    expect(macOfflineListeners).not.toContain('network-bind');
    expect(macOfflineListeners).not.toContain('network-inbound');
    expect(macOfflineListeners.indexOf('localhost:54321')).toBeGreaterThan(
      macOfflineListeners.indexOf('(deny network*)'),
    );

    // Pure Linux bubblewrap argument builder
    const linuxOffline = buildLinuxBwrapArgs({
      profile: 'offline-verify',
      cwd: work,
      readRoots: ['/usr', '/dev/null'],
      writableDirs: [work],
      readOnlyPaths: [join(work, '.git')],
    });
    expect(linuxOffline).toContain('--unshare-all');
    expect(linuxOffline).toContain('--unshare-user');
    expect(linuxOffline).toContain('--disable-userns');
    expect(linuxOffline).toContain('--cap-drop');
    expect(linuxOffline).not.toContain('--share-net');
    expect(linuxOffline).not.toContain('/dev/null');
    expect(linuxOffline).toContain(join(work, '.git'));

    const linuxOnline = buildLinuxBwrapArgs({
      profile: 'online-agent',
      cwd: work,
      readRoots: ['/usr'],
      writableDirs: [work],
      readOnlyPaths: [],
    });
    expect(linuxOnline).toContain('--share-net');
  });

  it.skipIf(process.platform !== 'darwin')(
    'allows Unix sockets only in the requested directory while TCP stays confined',
    async () => {
      const root = await makeTempDir('unix');
      const work = join(root, 'w');
      const sockets = join(work, 's');
      await mkdir(sockets, { recursive: true });
      const sandbox = new SandboxService({
        confinementEnabled: true,
        scratchBaseDir: join(root, 'scratch'),
      });
      const output = join(sockets, 'a');
      const roundTrip = [
        `const net = require('node:net');`,
        `const server = net.createServer(socket => socket.pipe(socket));`,
        `server.listen(process.argv[1], () => {`,
        `  const client = net.connect(process.argv[1]);`,
        `  client.write('ok');`,
        `  client.on('data', data => process.exit(String(data) === 'ok' ? 0 : 2));`,
        `});`,
        `server.on('error', () => process.exit(4));`,
        `setTimeout(() => process.exit(5), 3000);`,
      ].join('\n');
      const request = {
        cwd: work,
        profile: 'offline-verify' as const,
        writableRoots: [work],
        unixSocketDir: sockets,
      };
      const allowed = await sandbox.exec({
        ...request,
        command: process.execPath,
        args: ['-e', roundTrip, output],
      });
      expect(allowed.exitCode, allowed.stderr).toBe(0);

      const outside = join(work, 'outside');
      const deniedBind = [
        `const net = require('node:net');`,
        `const server = net.createServer();`,
        `server.on('error', error => process.exit(error.code === 'EPERM' ? 42 : 43));`,
        `server.listen(process.argv[1], () => process.exit(0));`,
        `setTimeout(() => process.exit(44), 3000);`,
      ].join('\n');
      const bind = await sandbox.exec({
        ...request,
        command: process.execPath,
        args: ['-e', deniedBind, outside],
      });
      expect(bind.exitCode, bind.stderr).toBe(42);

      const outsideServer = createServer(socket => socket.end());
      try {
        await new Promise<void>((resolve, reject) => {
          outsideServer.once('error', reject);
          outsideServer.listen(outside, resolve);
        });
        const deniedConnect = [
          `const net = require('node:net');`,
          `const socket = net.connect(process.argv[1]);`,
          `socket.on('connect', () => process.exit(0));`,
          `socket.on('error', error => process.exit(error.code === 'EPERM' ? 42 : 43));`,
          `setTimeout(() => process.exit(44), 3000);`,
        ].join('\n');
        const connect = await sandbox.exec({
          ...request,
          command: process.execPath,
          args: ['-e', deniedConnect, outside],
        });
        expect(connect.exitCode, connect.stderr).toBe(42);
      } finally {
        await new Promise<void>((resolve) => outsideServer.close(() => resolve()));
      }

      const tcpServer = createServer(socket => socket.end());
      try {
        await new Promise<void>((resolve, reject) => {
          tcpServer.once('error', reject);
          tcpServer.listen(0, '127.0.0.1', resolve);
        });
        const address = tcpServer.address();
        if (!address || typeof address === 'string') throw new Error('Missing TCP port');
        const probe = await sandbox.exec({
          ...request,
          command: process.execPath,
          args: [
            '-e',
            [
              `const net = require('node:net');`,
              `const socket = net.connect(${address.port}, '127.0.0.1');`,
              `socket.on('connect', () => process.exit(0));`,
              `socket.on('error', () => process.exit(42));`,
              `setTimeout(() => process.exit(43), 3000);`,
            ].join('\n'),
          ],
        });
        expect(probe.exitCode, probe.stderr).toBe(42);
      } finally {
        await new Promise<void>((resolve) => tcpServer.close(() => resolve()));
      }
    },
  );

  it('rejects a Unix socket directory outside a writable root', async () => {
    const root = await makeTempDir('unix-policy');
    const work = join(root, 'work');
    const sockets = join(work, 'sockets');
    const outside = join(root, 'outside');
    await Promise.all([mkdir(sockets, { recursive: true }), mkdir(outside)]);
    const sandbox = new SandboxService({
      confinementEnabled: false,
      scratchBaseDir: join(root, 'scratch'),
    });
    const request = {
      command: process.execPath,
      args: ['-e', ''],
      cwd: work,
      profile: 'offline-verify' as const,
      writableRoots: [work],
    };
    for (const unixSocketDir of [outside, work, join(work, 'missing')]) {
      await expect(sandbox.exec({ ...request, unixSocketDir })).rejects.toBeInstanceOf(
        SandboxPolicyError,
      );
    }
    expect((await sandbox.exec({ ...request, unixSocketDir: sockets })).exitCode).toBe(0);
  });

  it.skipIf(process.platform === 'win32')(
    'passes named loopback listeners and permits only their outbound ports',
    async () => {
      const root = await makeTempDir('listeners');
      const work = join(root, 'w');
      await mkdir(work);
      const unrelated = createServer(socket => socket.end());
      await new Promise<void>((resolve, reject) => {
        unrelated.once('error', reject);
        unrelated.listen(0, '127.0.0.1', resolve);
      });
      const address = unrelated.address();
      if (!address || typeof address === 'string') throw new Error('Missing TCP port');
      try {
        const script = [
          `import errno,fcntl,json,os,socket,sys,threading,time`,
          `ports=json.loads(os.environ["CADRE_LOOPBACK_PORTS"])`,
          `port=ports["worker"]`,
          `nonblock=bool(fcntl.fcntl(3,fcntl.F_GETFL)&os.O_NONBLOCK)`,
          `listener=socket.socket(fileno=3)`,
          `accept_err=None`,
          `def serve():`,
          `    global accept_err`,
          `    try:`,
          `        conn,_=listener.accept()`,
          `        data=conn.recv(4)`,
          `        conn.sendall(data)`,
          `        conn.close()`,
          `    except OSError as exc:`,
          `        accept_err=exc.errno`,
          `thread=threading.Thread(target=serve,daemon=True)`,
          `thread.start()`,
          `time.sleep(0.05)`,
          `client=socket.create_connection(("127.0.0.1",port),timeout=2)`,
          `client.sendall(b"ping")`,
          `roundtrip=client.recv(4)==b"ping"`,
          `client.close()`,
          `thread.join()`,
          `try:`,
          `    blank=socket.socket()`,
          `    blank.bind(("127.0.0.1",0))`,
          `    bind_denied=False`,
          `except OSError as error:`,
          `    bind_denied=error.errno==errno.EPERM`,
          `try:`,
          `    other=socket.create_connection(("127.0.0.1",int(sys.argv[1])),timeout=2)`,
          `    other.close()`,
          `    connect_denied=False`,
          `except OSError as error:`,
          `    connect_denied=error.errno in (errno.EPERM, errno.EACCES, errno.ECONNREFUSED, errno.ENETUNREACH)`,
          `print(json.dumps({"fds":os.environ.get("LISTEN_FDS"),"names":os.environ.get("LISTEN_FDNAMES"),"port":port,"nonblock":nonblock,"acceptErr":accept_err,"roundtrip":roundtrip,"bindDenied":bind_denied,"connectDenied":connect_denied}))`,
        ].join('\n');
        const result = await new SandboxService({
          confinementEnabled: true,
          scratchBaseDir: join(root, 'scratch'),
        }).exec({
          command: 'python3',
          args: ['-c', script, String(address.port)],
          cwd: work,
          profile: 'offline-verify',
          writableRoots: [work],
          loopbackListeners: [{ name: 'worker' }],
          timeoutMs: 10_000,
        });
        expect(result.exitCode, result.stderr).toBe(0);
        expect(JSON.parse(result.stdout.trim())).toEqual({
          fds: '1',
          names: 'worker',
          port: expect.any(Number),
          nonblock: false,
          acceptErr: null,
          roundtrip: true,
          bindDenied: process.platform === 'darwin',
          connectDenied: true,
        });
      } finally {
        await new Promise<void>(resolve => unrelated.close(() => resolve()));
      }
    },
  );

  it('supports stdin, onOutputChunk streaming, three-axis timeouts, and AbortSignal cancellation', async () => {
    const root = await makeTempDir('lifecycle');
    const work = join(root, 'work');
    await mkdir(work, { recursive: true });

    const sandbox = new SandboxService({
      confinementEnabled: true,
      scratchBaseDir: join(root, 'scratch'),
    });

    // 1. stdin echo + streaming chunks
    const chunks: Array<{ stream: 'stdout' | 'stderr'; text: string }> = [];
    const echoRes = await sandbox.exec({
      command: process.execPath,
      args: [
        '-e',
        "const d = require('node:fs').readFileSync(0, 'utf8'); process.stdout.write(d.toUpperCase()); process.stderr.write('err-chunk');",
      ],
      cwd: work,
      profile: 'offline-verify',
      writableRoots: [work],
      stdin: 'hello-stdin',
      onOutputChunk: (text, stream) => {
        chunks.push({ stream, text });
      },
    });
    expect(echoRes.exitCode).toBe(0);
    expect(echoRes.stdout).toBe('HELLO-STDIN');
    expect(echoRes.stderr).toBe('err-chunk');
    expect(chunks.filter((c) => c.stream === 'stdout').map((c) => c.text).join('')).toBe('HELLO-STDIN');
    expect(chunks.filter((c) => c.stream === 'stderr').map((c) => c.text).join('')).toBe('err-chunk');

    // 2. Total timeout
    const totalTimeoutRes = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'setTimeout(() => {}, 10000)'],
      cwd: work,
      profile: 'offline-verify',
      writableRoots: [work],
      timeoutMs: 150,
    });
    expect(totalTimeoutRes.timedOut).toBe(true);
    expect(totalTimeoutRes.timeoutAxis).toBe('total');

    // 3. Inactivity timeout
    const inactivityRes = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'process.stdout.write("hi"); setTimeout(() => {}, 10000)'],
      cwd: work,
      profile: 'offline-verify',
      writableRoots: [work],
      inactivityTimeoutMs: 150,
      totalTimeoutMs: 5000,
    });
    expect(inactivityRes.timedOut).toBe(true);
    expect(inactivityRes.timeoutAxis).toBe('inactivity');

    // 4. Progress timeout fires while non-progress output keeps inactivity alive
    const progressRes = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'setInterval(() => process.stdout.write("heartbeat\\n"), 40)'],
      cwd: work,
      profile: 'offline-verify',
      writableRoots: [work],
      inactivityTimeoutMs: 500,
      progressTimeoutMs: 180,
      totalTimeoutMs: 5000,
      isProgressChunk: (chunk) => chunk.includes('PROGRESS'),
    });
    expect(progressRes.timedOut).toBe(true);
    expect(progressRes.timeoutAxis).toBe('progress');

    // 5. Pre-aborted signal
    const preAborted = new AbortController();
    preAborted.abort();
    const preAbortRes = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'process.exit(0)'],
      cwd: work,
      profile: 'offline-verify',
      writableRoots: [work],
      signal: preAborted.signal,
    });
    expect(preAbortRes.cancelled).toBe(true);
    expect(preAbortRes.exitCode).toBe(130);

    // 6. Mid-flight AbortSignal cancellation kills child process group
    const midFlight = new AbortController();
    const cancelPromise = sandbox.exec({
      command: process.execPath,
      args: ['-e', 'process.stdout.write("started\\n"); setTimeout(() => {}, 10000)'],
      cwd: work,
      profile: 'offline-verify',
      writableRoots: [work],
      signal: midFlight.signal,
      onOutputChunk: (chunk) => {
        if (chunk.includes('started')) midFlight.abort();
      },
    });
    const cancelRes = await cancelPromise;
    expect(cancelRes.cancelled).toBe(true);
  }, 20_000);

  it.skipIf(process.platform === 'win32')(
    'terminates detached process-group grandchildren on timeout',
    async () => {
      const root = await makeTempDir('pgroup');
      const work = join(root, 'work');
      await mkdir(work, { recursive: true });

      const sandbox = new SandboxService({
        confinementEnabled: false,
        scratchBaseDir: join(root, 'scratch'),
      });

      let grandchildPid: number | undefined;
      const script = [
        "const { spawn } = require('node:child_process');",
        "const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'ignore' });",
        "process.stdout.write('PID:' + child.pid + '\\n');",
        'setInterval(() => {}, 1000);',
      ].join(' ');

      const res = await sandbox.exec({
        command: process.execPath,
        args: ['-e', script],
        cwd: work,
        profile: 'offline-verify',
        writableRoots: [work],
        timeoutMs: 300,
        onOutputChunk: (chunk) => {
          const match = /PID:(\d+)/.exec(chunk);
          if (match) grandchildPid = Number(match[1]);
        },
      });

      expect(res.timedOut).toBe(true);
      expect(grandchildPid).toBeDefined();
      await vi.waitFor(() => {
        expect(() => process.kill(grandchildPid!, 0)).toThrow();
      });
    },
  );

  it('strips NODE_V8_COVERAGE from spawned subprocess environments in both direct and confined modes', async () => {
    const root = await makeTempDir('strip-cov');
    const work = join(root, 'work');
    await mkdir(work, { recursive: true });

    for (const confinementEnabled of [false, true]) {
      const sandbox = new SandboxService({
        confinementEnabled,
        scratchBaseDir: join(root, 'scratch'),
      });
      const res = await sandbox.exec({
        command: process.execPath,
        args: ['-e', 'process.stdout.write(process.env.NODE_V8_COVERAGE ?? "STRIPPED")'],
        cwd: work,
        profile: 'offline-verify',
        writableRoots: [work],
        env: { NODE_V8_COVERAGE: '/should/be/stripped' },
      });
      expect(res.exitCode).toBe(0);
      expect(res.stdout).toBe('STRIPPED');
    }
  });

  it('cleans up per-invocation scratch directories even when subprocess leaves read-only files', async () => {
    const root = await makeTempDir('cleanup');
    const work = join(root, 'work');
    const scratchBase = join(root, 'scratch');
    await Promise.all([mkdir(work, { recursive: true }), mkdir(scratchBase, { recursive: true })]);

    const sandbox = new SandboxService({
      confinementEnabled: true,
      scratchBaseDir: scratchBase,
    });

    const res = await sandbox.exec({
      command: process.execPath,
      args: [
        '-e',
        `const fs = require('node:fs');
         const path = require('node:path');
         const dir = path.join(process.env.TMPDIR, 'readonly-dir');
         fs.mkdirSync(dir);
         fs.writeFileSync(path.join(dir, 'f.txt'), 'x');
         fs.chmodSync(dir, 0o500);`,
      ],
      cwd: work,
      profile: 'offline-verify',
      writableRoots: [work],
    });
    expect(res.exitCode).toBe(0);

    // Ensure scratch dir was completely removed without leaving leftovers
    const { readdir } = await import('node:fs/promises');
    const remaining = await readdir(scratchBase);
    expect(remaining).toEqual([]);
    await chmod(work, 0o700).catch(() => undefined);
  });

  it('checkConfinementHealth returns ok: false with reason instead of throwing when verifyConfinement fails', async () => {
    const root = await makeTempDir('health-fail');
    const sandbox = new SandboxService({
      confinementEnabled: true,
      scratchBaseDir: join(root, 'scratch'),
    });

    vi.spyOn(sandbox, 'verifyConfinement').mockRejectedValueOnce(
      new SandboxUnavailableError('confinement binary unavailable'),
    );

    const health = await sandbox.checkConfinementHealth();
    expect(health.ok).toBe(false);
    expect(health.confined).toBe(true);
    expect(health.reason).toBe('confinement binary unavailable');
  });

  it('aborts cleanly before spawning when signal fires during async pre-spawn setup', async () => {
    const root = await makeTempDir('abort-race');
    const work = join(root, 'work');
    const markerFile = join(work, 'should-not-exist.txt');
    await mkdir(work, { recursive: true });

    const sandbox = new SandboxService({
      confinementEnabled: false,
      scratchBaseDir: join(root, 'scratch'),
    });

    const controller = new AbortController();
    // Simulate AbortSignal firing after exec()'s initial check but before spawnProcess() calls spawn().
    const origAssert = (sandbox as unknown as { assertWritableRootsSafe: (roots: readonly string[]) => Promise<void> })
      .assertWritableRootsSafe.bind(sandbox);
    vi.spyOn(
      sandbox as unknown as { assertWritableRootsSafe: (roots: readonly string[]) => Promise<void> },
      'assertWritableRootsSafe',
    ).mockImplementationOnce(async (roots) => {
      await origAssert(roots);
      controller.abort();
    });

    const res = await sandbox.exec({
      command: process.execPath,
      args: ['-e', `require('node:fs').writeFileSync(${JSON.stringify(markerFile)}, 'ran')`],
      cwd: work,
      profile: 'offline-verify',
      writableRoots: [work],
      signal: controller.signal,
    });

    expect(res).toEqual({
      exitCode: 130,
      stdout: '',
      stderr: 'Aborted before start',
      durationMs: 0,
      timedOut: false,
      cancelled: true,
    });
    expect(await stat(markerFile).then(() => true, () => false)).toBe(false);
  });

  it('registers spawned sandboxed processes with trackProcess() and untracks on exit', async () => {
    const root = await makeTempDir('track-proc');
    const work = join(root, 'work');
    await mkdir(work, { recursive: true });

    const sandbox = new SandboxService({
      confinementEnabled: true,
      scratchBaseDir: join(root, 'scratch'),
    });

    const baselineCount = getTrackedProcessCount();
    let observedRunningCount = baselineCount;
    const controller = new AbortController();

    const res = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'process.stdout.write("alive\\n"); setTimeout(() => {}, 10000)'],
      cwd: work,
      profile: 'offline-verify',
      writableRoots: [work],
      signal: controller.signal,
      onOutputChunk: (chunk) => {
        if (chunk.includes('alive')) {
          observedRunningCount = getTrackedProcessCount();
          controller.abort();
        }
      },
    });

    expect(res.cancelled).toBe(true);
    expect(observedRunningCount).toBeGreaterThan(baselineCount);
    await vi.waitFor(() => {
      expect(getTrackedProcessCount()).toBe(baselineCount);
    });
  });

  it('spawnDirect strips VS Code/Electron env vars and prepends deduplicated extraPath', async () => {
    const root = await makeTempDir('direct-env');
    const work = join(root, 'work');
    const customBinA = join(root, 'bin-a');
    const customBinB = join(root, 'bin-b');
    await Promise.all([
      mkdir(work, { recursive: true }),
      mkdir(customBinA, { recursive: true }),
      mkdir(customBinB, { recursive: true }),
    ]);

    const prevVscode = process.env['VSCODE_IPC_HOOK'];
    const prevElectron = process.env['ELECTRON_RUN_AS_NODE'];
    process.env['VSCODE_IPC_HOOK'] = '/fake/vscode.sock';
    process.env['ELECTRON_RUN_AS_NODE'] = '1';

    try {
      const sandbox = new SandboxService({
        confinementEnabled: false,
        scratchBaseDir: join(root, 'scratch'),
        extraPath: [customBinA, customBinB, customBinA],
      });

      const res = await sandbox.exec({
        command: process.execPath,
        args: [
          '-e',
          'process.stdout.write(JSON.stringify({ vscode: process.env.VSCODE_IPC_HOOK ?? null, electron: process.env.ELECTRON_RUN_AS_NODE ?? null, path: process.env.PATH ?? "" }))',
        ],
        cwd: work,
        profile: 'offline-verify',
        writableRoots: [work],
      });

      expect(res.exitCode).toBe(0);
      const parsed = JSON.parse(res.stdout) as { vscode: string | null; electron: string | null; path: string };
      expect(parsed.vscode).toBeNull();
      expect(parsed.electron).toBeNull();

      const pathParts = parsed.path.split(delimiter);
      expect(pathParts[0]).toBe(customBinA);
      expect(pathParts[1]).toBe(customBinB);
      expect(pathParts.filter((p) => p === customBinA)).toHaveLength(1);
    } finally {
      if (prevVscode === undefined) delete process.env['VSCODE_IPC_HOOK'];
      else process.env['VSCODE_IPC_HOOK'] = prevVscode;
      if (prevElectron === undefined) delete process.env['ELECTRON_RUN_AS_NODE'];
      else process.env['ELECTRON_RUN_AS_NODE'] = prevElectron;
    }
  });

  it('filters invalid allowedLoopbackPorts in both constructor and buildMacSeatbeltProfile', async () => {
    const sbpl = buildMacSeatbeltProfile({
      profile: 'online-agent',
      readRoots: ['/usr'],
      writableDirs: [],
      strictDenyWriteRoots: [],
      defaultDenyParentRoots: [],
      readOnlyPaths: [],
      allowedLoopbackPorts: [8080, 0, -1, 65536, 3.14, Number.NaN, Number.POSITIVE_INFINITY, 4433],
    });
    expect(sbpl).toContain('(remote tcp "localhost:8080")');
    expect(sbpl).toContain('(remote tcp "localhost:4433")');
    expect(sbpl).not.toContain('localhost:0');
    expect(sbpl).not.toContain('localhost:-1');
    expect(sbpl).not.toContain('localhost:65536');
    expect(sbpl).not.toContain('localhost:3.14');
    expect(sbpl).not.toContain('localhost:NaN');
    expect(sbpl).not.toContain('localhost:Infinity');

    const root = await makeTempDir('ports-validation');
    const work = join(root, 'work');
    await mkdir(work, { recursive: true });

    const sandbox = new SandboxService({
      confinementEnabled: true,
      scratchBaseDir: join(root, 'scratch'),
      allowedLoopbackPorts: [8080, 0, -42, 70000, 1.5, Number.NaN],
    });

    const res = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'process.stdout.write("ok")'],
      cwd: work,
      profile: 'online-agent',
      writableRoots: [work],
    });
    expect(res.exitCode).toBe(0);
    expect(res.stdout).toBe('ok');
  });

  it.skipIf(process.platform === 'win32')(
    'respects explicit request.env unsets and empty overrides for online-agent auth credentials',
    async () => {
    const root = await makeTempDir('auth-unset');
    const work = join(root, 'work');
    const fakeBin = join(root, 'fake-bin');
    const fakeCopilot = join(fakeBin, 'copilot');
    await Promise.all([
      mkdir(work, { recursive: true }),
      mkdir(fakeBin, { recursive: true }),
    ]);
    await writeFile(
      fakeCopilot,
      `#!/bin/sh\nexec ${JSON.stringify(process.execPath)} -e 'process.stdout.write(JSON.stringify({ a: process.env.ANTHROPIC_API_KEY ?? null, c: process.env.COPILOT_GITHUB_TOKEN ?? null }))'\n`,
      'utf-8',
    );
    await chmod(fakeCopilot, 0o755);

    const prevAnthropic = process.env['ANTHROPIC_API_KEY'];
    const prevCopilot = process.env['COPILOT_GITHUB_TOKEN'];
    process.env['ANTHROPIC_API_KEY'] = 'host-anthropic-secret';
    process.env['COPILOT_GITHUB_TOKEN'] = 'host-copilot-secret';

    try {
      const sandbox = new SandboxService({
        confinementEnabled: true,
        scratchBaseDir: join(root, 'scratch'),
        extraReadRoots: [fakeBin],
      });

      // Explicit `undefined` unsets must not be re-injected from host process.env or `gh auth token`
      const unsetRes = await sandbox.exec({
        command: fakeCopilot,
        args: [],
        cwd: work,
        profile: 'online-agent',
        writableRoots: [work],
        env: {
          ANTHROPIC_API_KEY: undefined,
          COPILOT_GITHUB_TOKEN: undefined,
        },
      });
      expect(unsetRes.exitCode).toBe(0);
      expect(JSON.parse(unsetRes.stdout)).toEqual({ a: null, c: null });

      // Explicit empty string overrides must stay empty rather than falling back to host secrets
      const emptyRes = await sandbox.exec({
        command: fakeCopilot,
        args: [],
        cwd: work,
        profile: 'online-agent',
        writableRoots: [work],
        env: {
          ANTHROPIC_API_KEY: '',
          COPILOT_GITHUB_TOKEN: '',
        },
      });
      expect(emptyRes.exitCode).toBe(0);
      expect(JSON.parse(emptyRes.stdout)).toEqual({ a: '', c: '' });

      // Even when host COPILOT_GITHUB_TOKEN is unset, explicit undefined prevents `gh auth token` fallback
      delete process.env['COPILOT_GITHUB_TOKEN'];
      const noFallbackRes = await sandbox.exec({
        command: fakeCopilot,
        args: [],
        cwd: work,
        profile: 'online-agent',
        writableRoots: [work],
        env: {
          ANTHROPIC_API_KEY: undefined,
          COPILOT_GITHUB_TOKEN: undefined,
        },
      });
      expect(noFallbackRes.exitCode).toBe(0);
      expect(JSON.parse(noFallbackRes.stdout)).toEqual({ a: null, c: null });
    } finally {
      if (prevAnthropic === undefined) delete process.env['ANTHROPIC_API_KEY'];
      else process.env['ANTHROPIC_API_KEY'] = prevAnthropic;
      if (prevCopilot === undefined) delete process.env['COPILOT_GITHUB_TOKEN'];
      else process.env['COPILOT_GITHUB_TOKEN'] = prevCopilot;
    }
  });

  it('resolves platform-appropriate shell executable and args for direct shell execution', () => {
    expect(resolveDirectShellCommand('echo hi', 'darwin')).toEqual({
      command: '/bin/sh',
      args: ['-c', 'echo hi'],
    });
    expect(resolveDirectShellCommand('echo hi', 'linux')).toEqual({
      command: '/bin/sh',
      args: ['-c', 'echo hi'],
    });
    expect(resolveDirectShellCommand('echo hi', 'win32', 'C:\\Windows\\System32\\cmd.exe')).toEqual({
      command: 'C:\\Windows\\System32\\cmd.exe',
      args: ['/d', '/s', '/c', 'echo hi'],
    });
    expect(resolveDirectShellCommand('echo hi', 'win32', '')).toEqual({
      command: 'cmd.exe',
      args: ['/d', '/s', '/c', 'echo hi'],
    });
    expect(resolveDirectShellCommand('echo hi', 'win32', undefined)).toEqual({
      command: process.env['ComSpec'] ?? process.env['COMSPEC'] ?? 'cmd.exe',
      args: ['/d', '/s', '/c', 'echo hi'],
    });
    expect(resolveDirectShellCommand('echo hi', 'linux', undefined, '/bin/bash')).toEqual({
      command: '/bin/bash',
      args: ['-c', 'echo hi'],
    });
    expect(resolveDirectShellCommand('echo hi', 'win32', undefined, 'pwsh.exe')).toEqual({
      command: 'pwsh.exe',
      args: ['-NoProfile', '-Command', 'echo hi'],
    });
    expect(resolveDirectShellCommand('echo hi', 'win32', undefined, 'C:\\Custom\\cmd.exe')).toEqual({
      command: 'C:\\Custom\\cmd.exe',
      args: ['/d', '/s', '/c', 'echo hi'],
    });
  });

  it('builds a valid Linux loopback listener bootstrap script and Windows AppContainer config', () => {
    const bootstrap = buildLinuxLoopbackBootstrap(
      [{ name: 'worker' }, { name: 'http' }],
      'python3',
      ['-c', 'print(1)'],
    );
    expect(bootstrap).toContain('LISTEN_FDS');
    expect(bootstrap).toContain('LISTEN_FDNAMES');
    expect(bootstrap).toContain('CADRE_LOOPBACK_PORTS');
    expect(bootstrap).toContain('"worker","http"');
    expect(() => new Function(bootstrap)).not.toThrow();

    const cfg = serializeWindowsLauncherConfig({
      profileName: 'cadre.sandbox.test',
      executable: 'C:\\Windows\\System32\\cmd.exe',
      args: ['/d', '/s', '/c', 'echo hi'],
      cwd: 'C:\\work',
      env: { FOO: 'bar baz' },
      readRoots: ['C:\\src'],
      writableRoots: ['C:\\work'],
      denyWriteRoots: ['C:\\work\\.git'],
      online: false,
      loopbackListeners: [{ name: 'worker-rpc' }],
    });
    expect(cfg).toContain(`PROFILE ${Buffer.from('cadre.sandbox.test').toString('base64')}`);
    expect(cfg).toContain('ONLINE 0');
    expect(cfg).toContain(`ENV ${Buffer.from('FOO').toString('base64')} ${Buffer.from('bar baz').toString('base64')}`);
    expect(cfg).toContain(`LISTENER ${Buffer.from('worker-rpc').toString('base64')}`);

    const winEnv = {
      SystemRoot: 'C:\\Windows',
      ProgramFiles: 'C:\\Program Files',
      'ProgramFiles(x86)': 'C:\\Program Files (x86)',
      ProgramData: 'C:\\ProgramData',
    };
    expect(isWindowsSystemRoot('c:/windows/system32', winEnv)).toBe(true);
    expect(isWindowsSystemRoot('C:\\Program Files\\nodejs', winEnv)).toBe(true);
    expect(isWindowsSystemRoot('C:\\Users\\dev\\project', winEnv)).toBe(false);
    const mockModuleUrl = pathToFileURL(
      join(process.cwd(), 'packages', 'framework', 'dist', 'runtime', 'sandbox', 'windows-appcontainer.js'),
    ).href;
    expect(windowsAppContainerLauncherPath(mockModuleUrl, 'x64'))
      .toContain(join('framework', 'bin', 'win32-x64', 'cadre-appcontainer.exe'));
  });

  it.skipIf(process.platform !== 'darwin')(
    'allows hard links within writable roots while denying links to protected paths',
    async () => {
      const root = await makeTempDir('links');
      const work = join(root, 'work');
      const source = join(root, 'source');
      await mkdir(join(work, '.git'), { recursive: true });
      await mkdir(source, { recursive: true });
      await writeFile(join(work, 'raw.txt'), 'data');
      await writeFile(join(work, '.git', 'config'), 'git');
      await writeFile(join(source, 'input.txt'), 'source');

      const sandbox = new SandboxService({
        confinementEnabled: true,
        protectedRoots: { readOnlyRoots: [source] },
        scratchBaseDir: join(root, 'scratch'),
      });
      const link = (from: string, to: string) => sandbox.exec({
        command: '/bin/ln',
        args: [from, to],
        cwd: work,
        profile: 'offline-verify',
        writableRoots: [work],
      });

      const allowed = await link(join(work, 'raw.txt'), join(work, 'linked.txt'));
      expect(allowed.exitCode).toBe(0);
      expect(await readFile(join(work, 'linked.txt'), 'utf8')).toBe('data');

      expect((await link(join(source, 'input.txt'), join(work, 'stolen.txt'))).exitCode).not.toBe(0);
      expect((await link(join(work, '.git', 'config'), join(work, 'config-link'))).exitCode).not.toBe(0);
    },
  );

  it('allows node --check to resolve realpath through ancestor directories inside the sandbox', async () => {
    const root = await makeTempDir('node-check');
    const work = join(root, 'work');
    await mkdir(work, { recursive: true });
    await writeFile(join(work, 'package.json'), '{"type":"module"}\n');
    const script = join(work, 'index.js');
    await writeFile(script, 'export const answer = 42;\n');

    const sandbox = new SandboxService({
      confinementEnabled: true,
      protectedRoots: {},
      scratchBaseDir: join(root, 'scratch'),
    });
    const result = await sandbox.exec({
      command: process.execPath,
      args: ['--check', script],
      cwd: work,
      profile: 'offline-verify',
      writableRoots: [work],
      timeoutMs: 20_000,
    });
    expect(result.exitCode, result.stderr).toBe(0);
  });

  it('preserves inner double quotes when running shell commands inside the sandbox', async () => {
    const root = await makeTempDir('shell-quotes');
    const work = join(root, 'work');
    await mkdir(work, { recursive: true });

    const sandbox = new SandboxService({
      confinementEnabled: true,
      protectedRoots: {},
      scratchBaseDir: join(root, 'scratch'),
    });
    const result = await sandbox.exec({
      command: `node -e "const fs=require('fs');console.log(fs.existsSync('.')?'quoted-ok':'bad')"`,
      cwd: work,
      shell: true,
      profile: 'offline-verify',
      writableRoots: [work],
      timeoutMs: 20_000,
    });
    expect(result.exitCode, result.stderr).toBe(0);
    expect(result.stdout.trim()).toBe('quoted-ok');
  });

  it.skipIf(process.platform !== 'win32')('spawns .cmd wrappers directly without EINVAL on Windows', async () => {
    const root = await makeTempDir('cmd-wrap');
    const wrapper = join(root, 'echo-arg.cmd');
    await writeFile(wrapper, '@echo off\r\necho %1\r\n');
    const sandbox = new SandboxService({
      confinementEnabled: false,
      protectedRoots: {},
      scratchBaseDir: join(root, 'scratch'),
    });
    const result = await sandbox.exec({
      command: wrapper,
      args: ['hello-cmd'],
      cwd: root,
      profile: 'online-agent',
      timeoutMs: 20_000,
    });
    expect(result.exitCode, result.stderr).toBe(0);
    expect(result.stdout.trim()).toBe('hello-cmd');

    const script = join(root, 'args.mjs');
    await writeFile(script, 'console.log(JSON.stringify(process.argv.slice(2)));\n');
    const nodeShim = join(root, 'node-shim.cmd');
    await writeFile(nodeShim, `@echo off\r\n"${process.execPath}" "%~dp0args.mjs" %*\r\n`);
    const multi = await sandbox.exec({
      command: nodeShim,
      args: ['--append-system-prompt', 'line1\nline2', '--model', 'small'],
      cwd: root,
      profile: 'online-agent',
      timeoutMs: 20_000,
    });
    expect(multi.exitCode, multi.stderr).toBe(0);
    expect(JSON.parse(multi.stdout.trim())).toEqual(['--append-system-prompt', 'line1\nline2', '--model', 'small']);
  });

  it('rejects allowLocalLoopback under offline-verify and allows ephemeral localhost bind only under online-agent', async () => {
    const root = await makeTempDir('local-loopback');
    const work = join(root, 'work');
    await mkdir(work, { recursive: true });

    const sandbox = new SandboxService({
      confinementEnabled: true,
      scratchBaseDir: join(root, 'scratch'),
    });

    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-e', 'process.exit(0)'],
        cwd: work,
        profile: 'offline-verify',
        writableRoots: [work],
        allowLocalLoopback: true,
      }),
    ).rejects.toThrow(SandboxPolicyError);

    if (process.platform === 'darwin') {
      const loopbackRoundtrip = [
        `const net = require('node:net');`,
        `const srv = net.createServer((s) => s.end('pong'));`,
        `srv.on('error', (e) => { process.stderr.write(e.code || e.message); process.exit(42); });`,
        `srv.listen(0, '127.0.0.1', () => {`,
        `  const port = srv.address().port;`,
        `  const c = net.connect(port, '127.0.0.1');`,
        `  let out = '';`,
        `  c.on('data', (d) => { out += d; });`,
        `  c.on('end', () => { srv.close(() => process.exit(out === 'pong' ? 0 : 2)); });`,
        `  c.on('error', (e) => { process.stderr.write(e.code || e.message); process.exit(43); });`,
        `});`,
      ].join('\n');

      const denied = await sandbox.exec({
        command: process.execPath,
        args: ['-e', loopbackRoundtrip],
        cwd: work,
        profile: 'online-agent',
        writableRoots: [work],
      });
      expect(denied.exitCode).toBe(42);

      const allowed = await sandbox.exec({
        command: process.execPath,
        args: ['-e', loopbackRoundtrip],
        cwd: work,
        profile: 'online-agent',
        writableRoots: [work],
        allowLocalLoopback: true,
      });
      expect(allowed.exitCode, allowed.stderr).toBe(0);

      // Non-443 external TCP and UDP bind must remain denied even with allowLocalLoopback
      const non443Denied = await sandbox.exec({
        command: process.execPath,
        args: [
          '-e',
          `const net = require('node:net');
           const s = net.connect(80, '1.1.1.1');
           s.on('error', (e) => process.exit(e.code === 'EPERM' ? 42 : 43));
           s.on('connect', () => { s.destroy(); process.exit(0); });`,
        ],
        cwd: work,
        profile: 'online-agent',
        writableRoots: [work],
        allowLocalLoopback: true,
      });
      expect(non443Denied.exitCode, non443Denied.stderr).toBe(42);

      const udpDenied = await sandbox.exec({
        command: process.execPath,
        args: [
          '-e',
          `const dgram = require('node:dgram');
           const sock = dgram.createSocket('udp4');
           sock.on('error', (e) => process.exit(e.code === 'EPERM' ? 42 : 43));
           sock.bind(0, '127.0.0.1', () => sock.close(() => process.exit(0)));`,
        ],
        cwd: work,
        profile: 'online-agent',
        writableRoots: [work],
        allowLocalLoopback: true,
      });
      expect(udpDenied.exitCode, udpDenied.stderr).toBe(42);
    }
  });

  it('seeds validated scratchHomeFiles into isolated scratch HOME and rejects escaping paths', async () => {
    const root = await makeTempDir('scratch-home-files');
    const work = join(root, 'work');
    await mkdir(work, { recursive: true });

    const sandbox = new SandboxService({
      confinementEnabled: true,
      scratchBaseDir: join(root, 'scratch'),
    });

    for (const badPath of ['', '/etc/passwd', '../escape.json', 'a/../../escape.json', 'a\0b.json']) {
      await expect(
        sandbox.exec({
          command: process.execPath,
          args: ['-e', 'process.exit(0)'],
          cwd: work,
          profile: 'online-agent',
          writableRoots: [],
          scratchHomeFiles: { [badPath]: '{}' },
        }),
      ).rejects.toThrow(SandboxPolicyError);
    }

    const res = await sandbox.exec({
      command: process.execPath,
      args: [
        '-e',
        `const fs = require('node:fs');
         const path = require('node:path');
         const p = path.join(process.env.HOME, '.gemini', 'config', 'mcp_config.json');
         process.stdout.write(fs.readFileSync(p, 'utf8'));`,
      ],
      cwd: work,
      profile: 'online-agent',
      writableRoots: [],
      scratchHomeFiles: {
        '.gemini/config/mcp_config.json': '{"mcpServers":{"lore":{"command":"node"}}}',
      },
    });
    expect(res.exitCode, res.stderr).toBe(0);
    expect(JSON.parse(res.stdout)).toEqual({ mcpServers: { lore: { command: 'node' } } });
  });

  it.skipIf(process.platform === 'win32')(
    'includes ~/.local/bin in default confined PATH on non-Windows platforms',
    async () => {
      const root = await makeTempDir('local-bin-path');
      const work = join(root, 'work');
      await mkdir(work, { recursive: true });

      const sandbox = new SandboxService({
        confinementEnabled: true,
        scratchBaseDir: join(root, 'scratch'),
      });
      const res = await sandbox.exec({
        command: process.execPath,
        args: ['-e', 'process.stdout.write(process.env.PATH ?? "")'],
        cwd: work,
        profile: 'offline-verify',
        writableRoots: [work],
      });
      expect(res.exitCode, res.stderr).toBe(0);
      expect(res.stdout.split(delimiter)).toContain(join(homedir(), '.local', 'bin'));
    },
  );

  it.skipIf(process.platform === 'win32')(
    'stages minimal Antigravity OAuth token into scratch HOME only for online-agent agy invocations',
    async () => {
      const root = await makeTempDir('agy-auth-stage');
      const fakeHostHome = join(root, 'host-home');
      const work = join(root, 'work');
      const fakeBin = join(root, 'fake-bin');
      const fakeAgy = join(fakeBin, 'agy');
      await Promise.all([
        mkdir(join(fakeHostHome, '.gemini', 'antigravity-cli'), { recursive: true }),
        mkdir(work, { recursive: true }),
        mkdir(fakeBin, { recursive: true }),
      ]);
      await writeFile(join(fakeHostHome, '.gemini', 'antigravity-unified-session'), '', 'utf-8');
      await writeFile(
        join(fakeHostHome, '.gemini', 'antigravity-cli', 'antigravity-oauth-token-unified'),
        '{"access_token":"test-tok"}',
        'utf-8',
      );
      await writeFile(
        join(fakeHostHome, '.gemini', 'antigravity-cli', 'sibling-secret.txt'),
        'do-not-expose',
        'utf-8',
      );

      const inspectScript = [
        `const fs = require('node:fs');`,
        `const path = require('node:path');`,
        `const h = process.env.HOME;`,
        `const hasFlag = fs.existsSync(path.join(h, '.gemini', 'antigravity-unified-session'));`,
        `const tokPath = path.join(h, '.gemini', 'antigravity-cli', 'antigravity-oauth-token-unified');`,
        `const token = fs.existsSync(tokPath) ? fs.readFileSync(tokPath, 'utf8') : null;`,
        `const sibling = fs.existsSync(path.join(h, '.gemini', 'antigravity-cli', 'sibling-secret.txt'));`,
        `process.stdout.write(JSON.stringify({ hasFlag, token, sibling }));`,
      ].join(' ');
      await writeFile(
        fakeAgy,
        `#!/bin/sh\nexec ${JSON.stringify(process.execPath)} -e ${JSON.stringify(inspectScript)}\n`,
        'utf-8',
      );
      await chmod(fakeAgy, 0o755);

      const prevHome = process.env['HOME'];
      process.env['HOME'] = fakeHostHome;
      try {
        const sandbox = new SandboxService({
          confinementEnabled: true,
          scratchBaseDir: join(root, 'scratch'),
          extraReadRoots: [fakeBin],
        });

        const onlineAgy = await sandbox.exec({
          command: fakeAgy,
          args: [],
          cwd: work,
          profile: 'online-agent',
          writableRoots: [],
        });
        expect(onlineAgy.exitCode, onlineAgy.stderr).toBe(0);
        expect(JSON.parse(onlineAgy.stdout)).toEqual({
          hasFlag: true,
          token: '{"access_token":"test-tok"}',
          sibling: false,
        });

        const offlineAgy = await sandbox.exec({
          command: fakeAgy,
          args: [],
          cwd: work,
          profile: 'offline-verify',
          writableRoots: [],
        });
        expect(offlineAgy.exitCode, offlineAgy.stderr).toBe(0);
        expect(JSON.parse(offlineAgy.stdout)).toEqual({
          hasFlag: false,
          token: null,
          sibling: false,
        });

        const nonAgy = await sandbox.exec({
          command: process.execPath,
          args: ['-e', inspectScript],
          cwd: work,
          profile: 'online-agent',
          writableRoots: [],
        });
        expect(nonAgy.exitCode, nonAgy.stderr).toBe(0);
        expect(JSON.parse(nonAgy.stdout)).toEqual({
          hasFlag: false,
          token: null,
          sibling: false,
        });

        const apiKeyAgy = await sandbox.exec({
          command: fakeAgy,
          args: [],
          cwd: work,
          profile: 'online-agent',
          writableRoots: [],
          env: { GEMINI_API_KEY: 'explicit-api-key' },
        });
        expect(apiKeyAgy.exitCode, apiKeyAgy.stderr).toBe(0);
        expect(JSON.parse(apiKeyAgy.stdout)).toEqual({
          hasFlag: false,
          token: null,
          sibling: false,
        });
      } finally {
        if (prevHome === undefined) delete process.env['HOME'];
        else process.env['HOME'] = prevHome;
      }
    },
  );

  it.skipIf(process.platform === 'win32')(
    'symlinks host crates.io cache read-only only for offline-verify or CARGO_NET_OFFLINE=true',
    async () => {
      const root = await makeTempDir('cargo-registry');
      const rawHostHome = join(root, 'host-home');
      const work = join(root, 'work');
      await Promise.all([
        mkdir(rawHostHome, { recursive: true }),
        mkdir(work, { recursive: true }),
      ]);
      const fakeHostHome = await realpath(rawHostHome);
      const crateCacheDir = join(fakeHostHome, '.cargo', 'registry', 'cache', 'index.crates.io-0123456789abcdef');
      await mkdir(crateCacheDir, { recursive: true });
      await writeFile(join(crateCacheDir, 'demo-0.1.0.crate'), 'cached-bytes', 'utf-8');

      const probeScript = [
        `const fs = require('node:fs');`,
        `const path = require('node:path');`,
        `const dir = path.join(process.env.CARGO_HOME, 'registry', 'cache', 'index.crates.io-0123456789abcdef');`,
        `let isSymlink = false;`,
        `try { isSymlink = fs.lstatSync(dir).isSymbolicLink(); } catch {}`,
        `let canWrite = false;`,
        `try {`,
        `  fs.mkdirSync(dir, { recursive: true });`,
        `  fs.writeFileSync(path.join(dir, 'downloaded.crate'), 'new');`,
        `  canWrite = true;`,
        `} catch {}`,
        `process.stdout.write(JSON.stringify({ isSymlink, canWrite }));`,
      ].join(' ');

      const prevHome = process.env['HOME'];
      process.env['HOME'] = fakeHostHome;
      try {
        const sandbox = new SandboxService({
          confinementEnabled: true,
          scratchBaseDir: join(root, 'scratch'),
        });

        const offline = await sandbox.exec({
          command: process.execPath,
          args: ['-e', probeScript],
          cwd: work,
          profile: 'offline-verify',
          writableRoots: [work],
        });
        expect(offline.exitCode, offline.stderr).toBe(0);
        expect(JSON.parse(offline.stdout)).toEqual({ isSymlink: true, canWrite: false });

        const online = await sandbox.exec({
          command: process.execPath,
          args: ['-e', probeScript],
          cwd: work,
          profile: 'online-agent',
          writableRoots: [work],
        });
        expect(online.exitCode, online.stderr).toBe(0);
        expect(JSON.parse(online.stdout)).toEqual({ isSymlink: false, canWrite: true });

        const onlineOfflineCargo = await sandbox.exec({
          command: process.execPath,
          args: ['-e', probeScript],
          cwd: work,
          profile: 'online-agent',
          writableRoots: [work],
          env: { CARGO_NET_OFFLINE: 'true' },
        });
        expect(onlineOfflineCargo.exitCode, onlineOfflineCargo.stderr).toBe(0);
        expect(JSON.parse(onlineOfflineCargo.stdout)).toEqual({ isSymlink: true, canWrite: false });

        // Host crate cache directory was never mutated
        expect(await lstat(join(crateCacheDir, 'downloaded.crate')).then(() => true, () => false)).toBe(false);
      } finally {
        if (prevHome === undefined) delete process.env['HOME'];
        else process.env['HOME'] = prevHome;
      }
    },
  );

  it.skipIf(process.platform !== 'darwin')(
    'permits own PTY allocation and ioctls while blocking other ttys and offline-verify network',
    async () => {
      const root = await makeTempDir('mac-pty');
      const work = join(root, 'work');
      await mkdir(work, { recursive: true });
      const sandbox = new SandboxService({
        confinementEnabled: true,
        scratchBaseDir: join(root, 'scratch'),
      });
      const holder = spawn('/usr/bin/script', ['-q', '/dev/null', '/bin/sh', '-c', 'tty; sleep 10'], {
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      const outsideTty = await new Promise<string>((resolve, reject) => {
        let output = '';
        const timer = setTimeout(() => reject(new Error(`Timed out waiting for tty path: ${output}`)), 5_000);
        holder.once('error', (err) => { clearTimeout(timer); reject(err); });
        holder.stdout?.on('data', (chunk: Buffer) => {
          output += chunk.toString('utf8');
          const match = /\/dev\/ttys\d+/.exec(output);
          if (match) {
            clearTimeout(timer);
            resolve(match[0]);
          }
        });
      });
      const server = createServer((socket) => { socket.destroy(); });
      const port = await new Promise<number>((resolve, reject) => {
        server.once('error', reject);
        server.listen(0, '127.0.0.1', () => {
          const addr = server.address();
          if (addr && typeof addr === 'object') resolve(addr.port);
          else reject(new Error('No listening port'));
        });
      });
      try {
        for (const profile of ['online-agent', 'offline-verify'] as const) {
          const res = await sandbox.exec({
            command: '/usr/bin/script -q /dev/null /bin/sh -c \'stty -a >/dev/null && echo pty-ok\' </dev/null',
            shell: true,
            cwd: work,
            profile,
            writableRoots: [work],
          });
          expect(res.exitCode, res.stderr).toBe(0);
          expect(res.stdout).toContain('pty-ok');
        }
        const crossTty = await sandbox.exec({
          command: `head -c 1 ${JSON.stringify(outsideTty)}`,
          shell: true,
          cwd: work,
          profile: 'offline-verify',
          writableRoots: [work],
        });
        expect(crossTty.exitCode).not.toBe(0);
        expect(crossTty.stderr).toMatch(/Operation not permitted/i);
        const net = await sandbox.exec({
          command: process.execPath,
          args: [
            '-e',
            `const s = require('node:net').connect({ host: '127.0.0.1', port: ${port} }); s.on('connect', () => process.exit(0)); s.on('error', () => process.exit(42));`,
          ],
          cwd: work,
          profile: 'offline-verify',
          writableRoots: [work],
        });
        expect(net.exitCode).toBe(42);
      } finally {
        holder.kill('SIGKILL');
        await new Promise<void>((resolve) => server.close(() => resolve()));
      }
    },
  );
});
