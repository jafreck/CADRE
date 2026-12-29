import { afterEach, describe, expect, it } from 'vitest';
import { existsSync } from 'node:fs';
import { chmod, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  AppContainerDriver,
  BwrapDriver,
  buildLinuxBwrapArgs,
  buildMacSeatbeltProfile,
  createPlatformSandboxDriver,
  DirectDriver,
  getTrackedProcessCount,
  isWindowsSystemRoot,
  killAllTrackedProcesses,
  LOOPBACK_LISTENER_PORTS_ENV,
  ProcessExecutionError,
  resolveShellCommand,
  resolveWindowsAppContainerLauncher,
  runProcess,
  Sandbox,
  SandboxPolicyError,
  SandboxUnavailableError,
  serializeWindowsLauncherConfig,
  ThreeAxisTimeoutController,
  windowsAppContainerLauncherPath,
  windowsProtectedSystemRoots,
} from '@cadre-dev/framework/sandbox';
import {
  assertWritableRootsSafe,
  createProtectedRootSets,
  isInside,
  isPathInside,
  pathsOverlap,
  resolveCanonicalMaybeMissing,
  resolveExecutableRealpath,
  resolveWithCanonical,
  validateScratchFiles,
  validateUnixSocketDir,
} from '../../src/sandbox/policy.js';
import { resolveSpawnInvocation, unwrapWindowsCmdWrapper } from '../../src/sandbox/process-runner.js';
import {
  openLoopbackListeners,
  validateForwardHostPorts,
  validateLoopbackListeners,
} from '../../src/sandbox/loopback.js';
import {
  buildBwrapForwardBootstrapArgs,
  openHostPortForwarders,
  resolveBwrapForwardBootstrapPath,
} from '../../src/sandbox/drivers/bwrap-forward.js';
import {
  parseHostPortForwardBootstrapArgs,
  startLocalTcpBridges,
} from '../../src/sandbox/drivers/bwrap-forward-bootstrap.js';
import { connect, createServer } from 'node:net';
import {
  buildConfinedEnv,
  cleanupInvocationScratch,
  createInvocationScratch,
  makeTreeRemovable,
  seedScratchFiles,
} from '../../src/sandbox/scratch.js';
import { configureConfinedToolchain } from '../../src/sandbox/toolchain.js';

const tempDirs: string[] = [];
async function makeTempDir(prefix = 'cadre-sbx-unit-'): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await makeTreeRemovable(dir);
    await rm(dir, { recursive: true, force: true }).catch(() => undefined);
  }
});

describe('sandbox/policy unit & branch coverage', () => {
  it('validates path containment, overlap, and canonicalization including missing descendants', async () => {
    const dir = await makeTempDir();
    expect(isInside(dir, dir)).toBe(true);
    expect(isInside(dir, join(dir, 'sub'))).toBe(true);
    expect(isInside(dir, `${dir}-sibling`)).toBe(false);
    expect(isPathInside(dir, join(dir, 'child'))).toBe(true);
    expect(pathsOverlap(dir, join(dir, 'a'))).toBe(true);
    expect(pathsOverlap(join(dir, 'a'), join(dir, 'b'))).toBe(false);

    // Root '/' is never returned, relative or missing entries are skipped
    const canon = await resolveWithCanonical(['', 'relative/path', '/', join(dir, 'nonexistent'), dir]);
    expect(canon.some((p) => p === '/')).toBe(false);
    expect(canon.length).toBeGreaterThan(0);

    // resolveCanonicalMaybeMissing resolves through missing tail segments
    const missingNested = join(dir, 'does', 'not', 'exist.txt');
    const variants = await resolveCanonicalMaybeMissing(missingNested);
    expect(variants.some((v) => v.endsWith(join('does', 'not', 'exist.txt')))).toBe(true);
  });

  it('rejects all unsafe scratchFiles paths and validates unixSocketDir constraints', async () => {
    expect(validateScratchFiles(undefined)).toEqual([]);
    expect(validateScratchFiles({ '.cfg/a.json': '{}' })).toEqual([['.cfg/a.json', '{}']]);

    for (const bad of ['', '/etc/passwd', '\\win\\abs', 'C:\\escape', 'a/../b', 'bad\0name', '.']) {
      expect(() => validateScratchFiles({ [bad]: 'x' })).toThrow(SandboxPolicyError);
    }

    const dir = await makeTempDir();
    const work = join(dir, 'work');
    const sockDir = join(work, 'sock');
    const outsideDir = join(dir, 'outside');
    const filePath = join(work, 'file.txt');
    await mkdir(sockDir, { recursive: true });
    await mkdir(outsideDir, { recursive: true });
    await writeFile(filePath, 'x');

    expect(await validateUnixSocketDir(undefined, [work])).toBeUndefined();
    await expect(validateUnixSocketDir(join(work, 'missing'), [work])).rejects.toThrow(SandboxPolicyError);
    await expect(validateUnixSocketDir(filePath, [work])).rejects.toThrow(SandboxPolicyError);
    await expect(validateUnixSocketDir(outsideDir, [work])).rejects.toThrow(SandboxPolicyError);
    await expect(validateUnixSocketDir(work, [work])).rejects.toThrow(SandboxPolicyError);
    expect(await validateUnixSocketDir(sockDir, [work])).toBeDefined();
  });

  it('validates protected roots and Sandbox mutator methods', async () => {
    const dir = await makeTempDir();
    const roDir = join(dir, 'ro');
    const denyDir = join(dir, 'deny');
    const parentDir = join(dir, 'parent');
    const childDir = join(parentDir, 'child');
    await mkdir(roDir, { recursive: true });
    await mkdir(denyDir, { recursive: true });
    await mkdir(childDir, { recursive: true });

    const sets = createProtectedRootSets({
      readOnlyRoots: [roDir],
      deniedWriteRoots: [denyDir],
      defaultDenyParentRoots: [parentDir],
      namedRoots: { auth: denyDir },
    });
    await expect(assertWritableRootsSafe([roDir], sets)).rejects.toThrow(SandboxPolicyError);
    await expect(assertWritableRootsSafe([denyDir], sets)).rejects.toThrow(/auth/);
    await expect(assertWritableRootsSafe([dir], sets)).rejects.toThrow(SandboxPolicyError);
    await expect(assertWritableRootsSafe([childDir], sets)).resolves.toBeUndefined();

    // Sandbox mutators + resolveExecutableRealpath edge cases
    const sandbox = new Sandbox({
      mode: 'disabled',
      scratchBaseDir: join(dir, 'scratch'),
      allowedLoopbackPorts: [8080, -1, 0, 70000, 1.5],
      extraPath: ['~/bin'],
    });
    sandbox.addAllowedLoopbackPort(9000);
    sandbox.addReadOnlyRoot(roDir);
    sandbox.addDeniedWriteRoot(denyDir);
    sandbox.addDefaultDenyParentRoot(parentDir);

    await expect(
      sandbox.exec({ command: process.execPath, args: ['-v'], cwd: dir, network: { mode: 'none' }, writableRoots: [roDir] }),
    ).rejects.toThrow(SandboxPolicyError);

    expect(await resolveExecutableRealpath('', [])).toBeUndefined();
    expect(await resolveExecutableRealpath('definitely-missing-binary-xyz', [dir])).toBeUndefined();
  });
});

describe('sandbox/process-runner, timeout, and loopback coverage', () => {
  it('handles Windows .cmd unwrapping, spawn invocation, and shell command resolution cross-platform', async () => {
    const dir = await makeTempDir();
    const validCmd = join(dir, 'tool.cmd');
    await writeFile(validCmd, '@echo off\r\n"%~dp0node.exe" "%dp0%cli.js" %*\r\n', 'utf8');
    const unwrapped = unwrapWindowsCmdWrapper(validCmd, ['--flag', 'val']);
    expect(unwrapped).toEqual({
      executable: `${dir}\\node.exe`,
      args: [`${dir}\\cli.js`, '--flag', 'val'],
    });

    const complexCmd = join(dir, 'complex.cmd');
    await writeFile(complexCmd, '@echo off\r\nset X=1\r\necho hi\r\n', 'utf8');
    expect(unwrapWindowsCmdWrapper(complexCmd, [])).toBeUndefined();
    expect(unwrapWindowsCmdWrapper(join(dir, 'missing.cmd'), [])).toBeUndefined();

    // resolveSpawnInvocation branches
    expect(resolveSpawnInvocation('node', ['-v'], 'linux')).toEqual({
      executable: 'node',
      args: ['-v'],
      windowsVerbatimArguments: false,
    });
    expect(resolveSpawnInvocation('C:\\Windows\\System32\\cmd.exe', ['/d', '/s', '/c', 'echo hi'], 'win32')).toEqual({
      executable: 'C:\\Windows\\System32\\cmd.exe',
      args: ['/d', '/s', '/c', '"echo hi"'],
      windowsVerbatimArguments: true,
    });
    const winUnwrapped = resolveSpawnInvocation(validCmd, ['--ok'], 'win32', 'C:\\cmd.exe');
    expect(winUnwrapped.windowsVerbatimArguments).toBe(false);
    expect(winUnwrapped.args.at(-1)).toBe('--ok');

    const winFallback = resolveSpawnInvocation(complexCmd, ['arg with space', 'a"b', ''], 'win32', 'C:\\cmd.exe');
    expect(winFallback.executable).toBe('C:\\cmd.exe');
    expect(winFallback.windowsVerbatimArguments).toBe(true);
    expect(winFallback.args[3]).toContain('""');

    expect(resolveSpawnInvocation('node.exe', ['-v'], 'win32').windowsVerbatimArguments).toBe(false);

    // resolveShellCommand branches
    expect(resolveShellCommand('echo 1', 'win32', 'C:\\cmd.exe')).toEqual({
      command: 'C:\\cmd.exe',
      args: ['/d', '/s', '/c', 'echo 1'],
    });
    expect(resolveShellCommand('Write-Host 1', 'win32', undefined, 'pwsh.exe')).toEqual({
      command: 'pwsh.exe',
      args: ['-NoProfile', '-Command', 'Write-Host 1'],
    });
    expect(resolveShellCommand('echo 1', 'darwin', undefined, '/bin/bash')).toEqual({
      command: '/bin/bash',
      args: ['-c', 'echo 1'],
    });
  });

  it('caps stdout/stderr with maxBuffer, supports isProgress callback, killAllTrackedProcesses, and ProcessExecutionError variants', async () => {
    const dir = await makeTempDir();
    const res = await runProcess({
      command: process.execPath,
      args: ['-e', 'process.stdout.write("0123456789ABCDEF"); process.stderr.write("abcdefghij");'],
      cwd: dir,
      env: process.env,
      maxBuffer: 6,
      timeout: {
        progressMs: 500,
        isProgress: (chunk) => chunk.length > 0,
      },
    });
    expect(res.exitCode).toBe(0);
    expect(res.stdout).toBe('012345');
    expect(res.stderr).toBe('abcdef');

    // killAllTrackedProcesses terminates running tracked processes cleanly
    const hanging = runProcess({
      command: process.execPath,
      args: ['-e', 'console.log("UP"); setTimeout(() => {}, 10000)'],
      cwd: dir,
      env: process.env,
      onOutput: (chunk) => {
        if (chunk.includes('UP')) {
          expect(getTrackedProcessCount()).toBeGreaterThan(0);
          killAllTrackedProcesses();
        }
      },
    });
    const hangRes = await hanging;
    expect(hangRes.exitCode).not.toBe(0);

    // ProcessExecutionError message branches
    const cancelledErr = new ProcessExecutionError('cmd', [], {
      exitCode: 130, stdout: '', stderr: '', durationMs: 5, timedOut: false, cancelled: true,
    });
    expect(cancelledErr.message).toContain('cancelled');

    const signalErr = new ProcessExecutionError('cmd', ['-x'], {
      exitCode: 1, stdout: '', stderr: 'fatal', durationMs: 5, timedOut: false, cancelled: false, signal: 'SIGKILL',
    });
    expect(signalErr.message).toContain('terminated by signal SIGKILL');
    expect(signalErr.message).toContain('fatal');

    const exitErr = new ProcessExecutionError('cmd', [], {
      exitCode: 2, stdout: '', stderr: '', durationMs: 5, timedOut: false, cancelled: false,
    });
    expect(exitErr.message).toContain('exited with code 2');
  });

  it('validates ThreeAxisTimeoutController total axis, triggeredAxis(), and loopback listeners', async () => {
    const fired: string[] = [];
    const ctrl = new ThreeAxisTimeoutController({
      totalMs: 40,
      onTimeout: (axis) => fired.push(axis),
    });
    expect(ctrl.triggeredAxis).toBeUndefined();
    await new Promise((r) => setTimeout(r, 70));
    expect(fired).toEqual(['total']);
    expect(ctrl.triggeredAxis).toBe('total');
    ctrl.noteActivity();
    ctrl.noteProgress();
    ctrl.dispose();

    // Loopback listener validation + real POSIX open/close (Windows uses native WinSock handles in AppContainer)
    expect(() => validateLoopbackListeners([])).not.toThrow();
    expect(() => validateLoopbackListeners([{ name: '1bad' }])).toThrow(SandboxPolicyError);
    expect(() => validateLoopbackListeners([{ name: 'dup' }, { name: 'dup' }])).toThrow(SandboxPolicyError);
    expect(() => validateLoopbackListeners([{ name: 'rpc', host: '0.0.0.0' as '127.0.0.1' }])).toThrow(SandboxPolicyError);

    if (process.platform !== 'win32') {
      using loopback = await openLoopbackListeners([{ name: 'api' }, { name: 'metrics' }]);
      expect(loopback.listeners).toHaveLength(2);
      expect(loopback.ports).toHaveLength(2);
      expect(loopback.environment['LISTEN_FDS']).toBe('2');
      expect(loopback.environment['LISTEN_FDNAMES']).toBe('api:metrics');
      const ports = JSON.parse(loopback.environment[LOOPBACK_LISTENER_PORTS_ENV]!) as Record<string, number>;
      expect(ports['api']).toBe(loopback.ports[0]);
      expect(ports['metrics']).toBe(loopback.ports[1]);
      expect(ports['api']).toBeGreaterThan(0);
      expect(ports['metrics']).toBeGreaterThan(0);
      // Explicit close() is idempotent with `using` disposal at block exit
      loopback.close();
    }
  });

  it('disposes runProcess inheritedFds immediately after spawn, on pre-abort, on ENOENT, and on disposer error', async () => {
    const dir = await makeTempDir();

    // Pre-aborted signal disposes inheritedFds before returning
    const preAborted = new AbortController();
    preAborted.abort();
    let disposedOnAbort = false;
    const abortRes = await runProcess({
      command: process.execPath,
      args: ['-v'],
      cwd: dir,
      env: process.env,
      signal: preAborted.signal,
      inheritedFds: [
        {
          fd: 1,
          [Symbol.dispose]: () => {
            disposedOnAbort = true;
          },
        },
      ],
    });
    expect(abortRes.cancelled).toBe(true);
    expect(disposedOnAbort).toBe(true);

    // Async spawn failure (ENOENT) still disposes inheritedFds synchronously
    let disposedOnEnoent = false;
    await expect(
      runProcess({
        command: join(dir, 'nonexistent-binary-cadre-test'),
        args: [],
        cwd: dir,
        env: process.env,
        inheritedFds: [
          {
            fd: 1,
            [Symbol.dispose]: () => {
              disposedOnEnoent = true;
            },
          },
        ],
      }),
    ).rejects.toThrow();
    expect(disposedOnEnoent).toBe(true);

    // If a disposer throws after spawn, remaining FDs are still disposed, child is terminated, and promise rejects
    let secondDisposed = false;
    await expect(
      runProcess({
        command: process.execPath,
        args: ['-e', 'setTimeout(() => {}, 10000)'],
        cwd: dir,
        env: process.env,
        inheritedFds: [
          {
            fd: 1,
            [Symbol.dispose]: () => {
              secondDisposed = true;
            },
          },
          {
            fd: 1,
            [Symbol.dispose]: () => {
              throw new Error('dispose boom');
            },
          },
        ],
      }),
    ).rejects.toThrow('dispose boom');
    expect(secondDisposed).toBe(true);

    // Passing Disposable loopback listeners via inheritedFds closes parent FDs before child output while child keeps FD 3
    if (process.platform !== 'win32') {
      using loopback = await openLoopbackListeners([{ name: 'srv', host: '127.0.0.1' }]);
      let disposedBeforeChildOutput = false;
      let disposeCalls = 0;
      const listener = loopback.listeners[0]!;
      const trackedFd = {
        fd: listener.fd,
        [Symbol.dispose]: () => {
          disposeCalls += 1;
          listener[Symbol.dispose]();
        },
      };

      const res = await runProcess({
        command: process.execPath,
        args: ['-e', 'console.log(require("node:fs").fstatSync(3).isSocket())'],
        cwd: dir,
        env: { ...process.env, ...loopback.environment },
        inheritedFds: [trackedFd, { fd: 1 }],
        onOutput: () => {
          disposedBeforeChildOutput = disposeCalls === 1;
        },
        timeout: { totalMs: 5_000 },
      });
      expect(disposeCalls).toBe(1);
      expect(disposedBeforeChildOutput).toBe(true);
      expect(res.exitCode, `stderr: ${res.stderr}`).toBe(0);
      expect(res.stdout.trim()).toBe('true');
    }
  });
});

describe('sandbox/drivers, scratch, and toolchain coverage', () => {
  it('covers platform driver selection, driver spec builders, DirectDriver, and AppContainer launcher checks', async () => {
    expect(createPlatformSandboxDriver('darwin').mechanism).toBe('seatbelt');
    expect(createPlatformSandboxDriver('linux').mechanism).toBe('bwrap');
    expect(createPlatformSandboxDriver('win32').mechanism).toBe('appcontainer');
    expect(() => createPlatformSandboxDriver('freebsd')).toThrow(SandboxUnavailableError);

    // Seatbelt offline with listener ports + unixSocketDir + strictDenyWriteRoots
    const sbplOffline = buildMacSeatbeltProfile({
      network: { mode: 'none' },
      readRoots: ['/usr'],
      writableDirs: ['/tmp/w'],
      strictDenyWriteRoots: ['/tmp/deny'],
      defaultDenyParentRoots: [],
      readOnlyPaths: ['/tmp/w/.git'],
      allowedLoopbackPorts: [8080, 0, -5],
      allowLocalLoopback: false,
      unixSocketDir: '/tmp/w/sock',
      loopbackListenerPorts: [4444],
    });
    expect(sbplOffline).toContain('(deny network*)');
    expect(sbplOffline).toContain('(remote tcp "localhost:4444")');
    expect(sbplOffline).toContain('(allow network-inbound (local tcp "localhost:4444"))');
    expect(sbplOffline).not.toContain('(allow network-bind (local tcp');
    expect(sbplOffline).toContain('(socket-domain AF_UNIX)');
    expect(sbplOffline).toContain('(deny file-link (subpath "/tmp/deny")');

    // Seatbelt online without allowLocalLoopback (specific ports only)
    const sbplOnlinePorts = buildMacSeatbeltProfile({
      network: { mode: 'online' },
      readRoots: [],
      writableDirs: ['/tmp/w'],
      strictDenyWriteRoots: [],
      defaultDenyParentRoots: [],
      readOnlyPaths: [],
      allowedLoopbackPorts: [3000, 99999],
      allowLocalLoopback: false,
      loopbackListenerPorts: [4000],
    });
    expect(sbplOnlinePorts).toContain('(remote tcp "localhost:3000")');
    expect(sbplOnlinePorts).toContain('(remote tcp "localhost:4000")');
    expect(sbplOnlinePorts).toContain('(allow network-inbound (local tcp "localhost:4000"))');
    expect(sbplOnlinePorts).not.toContain('99999');

    // Seatbelt isolated loopback mode: deny all network except localhost ip bind/inbound/outbound
    const sbplLoopback = buildMacSeatbeltProfile({
      network: { mode: 'loopback' },
      readRoots: ['/usr'],
      writableDirs: ['/tmp/w'],
      strictDenyWriteRoots: [],
      defaultDenyParentRoots: [],
      readOnlyPaths: [],
      allowedLoopbackPorts: [8080],
      allowLocalLoopback: false,
    });
    expect(sbplLoopback).toContain('(deny network*)');
    expect(sbplLoopback).toContain('(allow network-bind (local ip "localhost:*"))');
    expect(sbplLoopback).toContain('(allow network-inbound (local ip "localhost:*"))');
    expect(sbplLoopback).toContain('(allow network-outbound (remote ip "localhost:*"))');
    expect(sbplLoopback).not.toContain('*:443');
    expect(sbplLoopback).not.toContain('mDNSResponder');
    expect(sbplLoopback).not.toContain('com.apple.dnssd.service');

    // Linux bwrap online + /dev filtering
    const bwrapOnline = buildLinuxBwrapArgs({
      online: true,
      cwd: '/tmp/w',
      readRoots: ['/usr', '/dev/null'],
      writableDirs: ['/tmp/w'],
      readOnlyPaths: ['/tmp/w/.git'],
    });
    expect(bwrapOnline).toContain('--share-net');
    expect(bwrapOnline).not.toContain('/dev/null');

    // Linux bwrap isolated loopback (online: false keeps --unshare-all without --share-net)
    const bwrapLoopback = buildLinuxBwrapArgs({
      online: false,
      cwd: '/tmp/w',
      readRoots: ['/usr'],
      writableDirs: ['/tmp/w'],
      readOnlyPaths: [],
    });
    expect(bwrapLoopback).toContain('--unshare-all');
    expect(bwrapLoopback).not.toContain('--share-net');

    // AppContainer explicitly rejects isolated loopback mode (with or without forwardHostPorts)
    for (const network of [
      { mode: 'loopback' as const },
      { mode: 'loopback' as const, forwardHostPorts: [8020] },
    ]) {
      await expect(
        new AppContainerDriver().exec({
          request: { command: 'node', args: ['-v'], cwd: '/tmp/w', network },
          cwd: '/tmp/w',
          targetCommand: 'node',
          targetArgs: ['-v'],
          readRoots: [],
          explicitReadRoots: [],
          writableDirs: ['/tmp/w'],
          requestedWritable: ['/tmp/w'],
          readOnlyPaths: [],
          strictDenyWriteRoots: [],
          defaultDenyParentRoots: [],
          env: {},
          extraPath: [],
          invocationDir: '/tmp/inv',
          scratchDir: '/tmp/inv/s',
          homeDir: '/tmp/inv/s/home',
          allowedLoopbackPorts: [],
          allowLocalLoopback: false,
          forwardHostPorts: network.forwardHostPorts ?? [],
          listeners: [],
        }),
      ).rejects.toThrow(SandboxUnavailableError);
    }

    // BwrapDriver rejects combining forwardHostPorts with loopback listeners
    await expect(
      new BwrapDriver().exec({
        request: { command: 'node', args: ['-v'], cwd: '/tmp/w', network: { mode: 'loopback', forwardHostPorts: [8020] } },
        cwd: '/tmp/w',
        targetCommand: 'node',
        targetArgs: ['-v'],
        readRoots: [],
        explicitReadRoots: [],
        writableDirs: ['/tmp/w'],
        requestedWritable: ['/tmp/w'],
        readOnlyPaths: [],
        strictDenyWriteRoots: [],
        defaultDenyParentRoots: [],
        env: {},
        extraPath: [],
        invocationDir: '/tmp/inv',
        scratchDir: '/tmp/inv/s',
        homeDir: '/tmp/inv/s/home',
        allowedLoopbackPorts: [],
        allowLocalLoopback: false,
        forwardHostPorts: [8020],
        listeners: [{ name: 'rpc' }],
      }),
    ).rejects.toThrow(SandboxUnavailableError);

    // Windows AppContainer helpers
    expect(windowsProtectedSystemRoots({ SystemRoot: 'D:\\Win', ProgramFiles: 'D:\\PF' })).toContain('D:\\Win');
    expect(isWindowsSystemRoot('D:\\Win\\System32', { SystemRoot: 'D:\\Win' })).toBe(true);
    expect(isWindowsSystemRoot('C:\\Work\\repo')).toBe(false);
    expect(windowsAppContainerLauncherPath(import.meta.url, 'x64')).toContain('cadre-appcontainer.exe');
    await expect(resolveWindowsAppContainerLauncher('arm64')).rejects.toThrow(SandboxUnavailableError);
    const bundledX64Launcher = windowsAppContainerLauncherPath(undefined, 'x64');
    if (existsSync(bundledX64Launcher)) {
      await expect(resolveWindowsAppContainerLauncher('x64')).resolves.toBe(bundledX64Launcher);
    } else {
      await expect(resolveWindowsAppContainerLauncher('x64')).rejects.toThrow(SandboxUnavailableError);
    }
    if (process.platform !== 'win32') {
      await expect(new AppContainerDriver().checkAvailable()).rejects.toThrow(SandboxUnavailableError);
    } else {
      await expect(new AppContainerDriver().checkAvailable()).resolves.toBeUndefined();
    }

    const serialized = serializeWindowsLauncherConfig({
      profileName: 'p1',
      executable: 'C:\\node.exe',
      args: ['-e', '1'],
      cwd: 'C:\\w',
      env: { K: 'V' },
      readRoots: ['C:\\r'],
      listRoots: ['C:\\l'],
      writableRoots: ['C:\\w'],
      denyWriteRoots: ['C:\\w\\.git'],
      online: true,
      loopbackListeners: [{ name: 'rpc' }],
    });
    expect(serialized).toContain('ONLINE 1');
    expect(serialized).toContain('LIST ');
    expect(serialized).toContain('LISTENER ');

    // DirectDriver with shell + env unset + loopback mode
    const dir = await makeTempDir();
    const direct = new DirectDriver();
    await expect(direct.checkAvailable()).resolves.toBeUndefined();
    const sbx = new Sandbox({ driver: direct, scratchBaseDir: join(dir, 'scratch') });
    const shRes = await sbx.exec({
      command: 'echo shell-ok',
      shell: true,
      cwd: dir,
      network: { mode: 'none' },
      env: { UNSET_ME: undefined, KEEP_ME: 'yes' },
    });
    expect(shRes.exitCode).toBe(0);
    expect(shRes.stdout.trim()).toBe('shell-ok');

    // Sandbox passes empty listeners and offline loopback flags for mode: 'loopback'
    let capturedLoopback: {
      listeners: readonly unknown[];
      allowedLoopbackPorts: readonly number[];
      allowLocalLoopback: boolean;
      mode: string;
    } | undefined;
    const captureSandbox = new Sandbox({
      driver: {
        mechanism: 'bwrap',
        confined: true,
        checkAvailable: async () => undefined,
        exec: async (prepared) => {
          capturedLoopback = {
            listeners: prepared.listeners,
            allowedLoopbackPorts: prepared.allowedLoopbackPorts,
            allowLocalLoopback: prepared.allowLocalLoopback,
            mode: prepared.request.network.mode,
          };
          return { exitCode: 0, stdout: '', stderr: '', durationMs: 1, timedOut: false, cancelled: false };
        },
      },
      scratchBaseDir: join(dir, 'scratch-capture'),
      allowedLoopbackPorts: [8080],
    });
    await captureSandbox.exec({
      command: process.execPath,
      args: ['-v'],
      cwd: dir,
      network: { mode: 'loopback' },
      writableRoots: [dir],
    });
    expect(capturedLoopback).toEqual({
      listeners: [],
      allowedLoopbackPorts: [],
      allowLocalLoopback: false,
      mode: 'loopback',
    });
  });

  it('validates forwardHostPorts, bridges TCP over Unix sockets (including half-close and large payloads), and resolves the typed bwrap forward bootstrap', async () => {
    expect(validateForwardHostPorts(undefined)).toEqual([]);
    expect(validateForwardHostPorts([])).toEqual([]);
    expect(validateForwardHostPorts([9000, 8080, 9000])).toEqual([9000, 8080]);
    for (const bad of [0, -1, 65536, 1.5, Number.NaN]) {
      expect(() => validateForwardHostPorts([bad])).toThrow(SandboxPolicyError);
    }

    const bootstrapPath = resolveBwrapForwardBootstrapPath();
    expect(existsSync(bootstrapPath)).toBe(true);
    const bootstrapArgs = buildBwrapForwardBootstrapArgs(bootstrapPath, '/tmp/cf-abc', [8020, 3900], 'node', ['-v']);
    expect(parseHostPortForwardBootstrapArgs(bootstrapArgs.slice(1))).toEqual({
      socketDir: '/tmp/cf-abc',
      ports: [8020, 3900],
      targetCommand: 'node',
      targetArgs: ['-v'],
    });
    expect(() => parseHostPortForwardBootstrapArgs(['/tmp/cf-abc', '8020'])).toThrow();
    expect(() => parseHostPortForwardBootstrapArgs(['/tmp/cf-abc', '0', '--', 'node'])).toThrow();

    if (process.platform === 'win32') {
      await expect(openHostPortForwarders([8020])).rejects.toThrow(SandboxUnavailableError);
      return;
    }

    const dir = await makeTempDir();
    const payloadSize = 256 * 1024;
    const largePayload = 'A'.repeat(payloadSize);
    const halfCloseServer = createServer({ allowHalfOpen: true }, (sock) => {
      let req = '';
      sock.on('data', (chunk) => {
        req += chunk.toString('utf8');
      });
      // Wait for client FIN (half-close) before replying with a large buffered payload
      sock.on('end', () => {
        sock.end(`${req}:${largePayload}`);
      });
    });
    await new Promise<void>((res) => halfCloseServer.listen(0, '127.0.0.1', () => res()));
    const hostPort = (halfCloseServer.address() as { port: number }).port;
    let allocatedSocketDir = '';
    try {
      {
        await using forwarders = await openHostPortForwarders([hostPort]);
        allocatedSocketDir = forwarders.socketDir;
        expect(forwarders.ports).toEqual([hostPort]);
        expect(Buffer.byteLength(forwarders.socketPaths[hostPort]!, 'utf8')).toBeLessThanOrEqual(103);

        // Exercise the full two-hop TCP -> Unix socket -> TCP bridge (guest bootstrap + host forwarder)
        const localBridges = await startLocalTcpBridges(forwarders.socketDir, [hostPort], {
          ephemeralListen: true,
        });
        try {
          const bridgedPort = localBridges.boundPorts[hostPort]!;
          const reply = await new Promise<string>((resolve, reject) => {
            const client = connect({ host: '127.0.0.1', port: bridgedPort, allowHalfOpen: true });
            const chunks: Buffer[] = [];
            client.on('connect', () => client.end('PING'));
            client.on('data', (d) => chunks.push(d));
            client.on('end', () => resolve(Buffer.concat(chunks).toString('utf8')));
            client.on('error', reject);
          });
          expect(reply.length).toBe(`PING:`.length + payloadSize);
          expect(reply.startsWith('PING:AAAA')).toBe(true);
          expect(reply.endsWith('AAAA')).toBe(true);
        } finally {
          localBridges.close();
        }
      }
      // Owned short socket directory is removed on dispose
      expect(existsSync(allocatedSocketDir)).toBe(false);

      // Explicit short socketDir cleans up socket files while preserving caller dir,
      // and upstream ECONNREFUSED tears down the bridged client cleanly
      const closedSrv = createServer();
      await new Promise<void>((res) => closedSrv.listen(0, '127.0.0.1', () => res()));
      const unusedPort = (closedSrv.address() as { port: number }).port;
      await new Promise<void>((res) => closedSrv.close(() => res()));

      const explicitDir = join('/tmp', `cf-exp-${process.pid}-${Date.now()}`);
      try {
        {
          await using explicitFwd = await openHostPortForwarders([unusedPort], explicitDir);
          await new Promise<void>((resolve) => {
            const cli = connect(explicitFwd.socketPaths[unusedPort]!);
            cli.on('close', () => resolve());
            cli.on('error', () => undefined);
          });
        }
        expect(existsSync(explicitDir)).toBe(true);
        expect(existsSync(join(explicitDir, `p${unusedPort}.sock`))).toBe(false);
      } finally {
        await rm(explicitDir, { recursive: true, force: true });
      }

      // Direct CLI invocation of bwrap-forward-bootstrap.ts fails cleanly (exit 125) on bad args
      const badCli = await runProcess({
        command: process.execPath,
        args: [bootstrapPath, '/tmp/cf-bad', '0', '--', process.execPath, '-v'],
        cwd: dir,
        env: process.env,
      });
      expect(badCli.exitCode).toBe(125);
      expect(badCli.stderr).toContain('Invalid forwarded port');

      // Explicit socketDir exceeding sun_path limit fails fast with SandboxPolicyError
      await expect(
        openHostPortForwarders([hostPort], join(dir, 'a'.repeat(120))),
      ).rejects.toThrow(SandboxPolicyError);
    } finally {
      await new Promise<void>((res) => halfCloseServer.close(() => res()));
    }
  });

  it('manages invocation scratch, read-only cleanup, confined env, and toolchain setup', async () => {
    const dir = await makeTempDir();
    const scratch = await createInvocationScratch(dir);
    await seedScratchFiles(scratch.homeDir, [['nested/secret.txt', 'data']]);
    expect(await readFile(join(scratch.homeDir, 'nested/secret.txt'), 'utf8')).toBe('data');

    const env = buildConfinedEnv(scratch, ['/custom/bin'], {
      CUSTOM: '1',
      NODE_V8_COVERAGE: '/strip',
      LANG: undefined,
    });
    expect(env['HOME']).toBe(scratch.homeDir);
    expect(env['CUSTOM']).toBe('1');
    expect(env['NODE_V8_COVERAGE']).toBeUndefined();
    expect(env['LANG']).toBeUndefined();
    expect(env['PATH']).toContain('/custom/bin');

    // configureConfinedToolchain runs cleanly both online & offline
    const extraReads: string[] = [];
    await configureConfinedToolchain(env, scratch.cargoHomeDir, extraReads, false);

    // makeTreeRemovable handles single read-only file, symlink, and missing paths
    const roFile = join(scratch.tmpDir, 'ro.txt');
    await writeFile(roFile, 'x');
    await chmod(roFile, 0o444);
    if (process.platform !== 'win32') {
      await symlink(roFile, join(scratch.tmpDir, 'sym.txt'));
    }
    await makeTreeRemovable(join(dir, 'nonexistent-path'));
    await cleanupInvocationScratch(scratch.invocationDir);
  });

  it('preserves signal.reason in runProcess cancelReason and formats it in ProcessExecutionError', async () => {
    const dir = await makeTempDir();
    const preAc = new AbortController();
    preAc.abort('upstream shutdown');
    const preRes = await runProcess({
      command: process.execPath,
      args: ['-v'],
      cwd: dir,
      env: process.env,
      signal: preAc.signal,
    });
    expect(preRes.cancelled).toBe(true);
    expect(preRes.cancelReason).toBe('upstream shutdown');

    const strCancelErr = new ProcessExecutionError('node', ['-v'], preRes);
    expect(strCancelErr.message).toContain('cancelled (upstream shutdown)');
    expect(strCancelErr.cancelReason).toBe('upstream shutdown');
  });
});
