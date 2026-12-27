import { describe, expect, it, afterEach } from 'vitest';
import { mkdir, mkdtemp, readFile, rm, stat, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  buildLinuxBwrapArgs,
  buildLinuxLoopbackBootstrap,
  buildMacSeatbeltProfile,
  isWindowsSystemRoot,
  ProcessExecutionError,
  resolveShellCommand,
  Sandbox,
  SandboxPolicyError,
  SandboxUnavailableError,
  serializeWindowsLauncherConfig,
  stripVSCodeEnv,
  ThreeAxisTimeoutController,
} from '@cadre-dev/framework/sandbox';
import { chmod } from 'node:fs/promises';
import { resolveExecutableRealpath } from '../../src/sandbox/policy.js';

const tempDirs: string[] = [];

async function makeTempDir(prefix = 'cadre-sandbox-test-'): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await rm(dir, { recursive: true, force: true }).catch(() => undefined);
  }
});

describe('Sandbox policy, builders, and process execution', () => {
  it('runs direct commands with stdin, env overrides, and shell execution', async () => {
    const dir = await makeTempDir();
    const sandbox = new Sandbox({ mode: 'disabled', scratchBaseDir: join(dir, 'scratch') });
    expect(sandbox.confined).toBe(false);
    expect(sandbox.mechanism).toBe('direct');

    const res = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'const fs=require("node:fs"); console.log(process.env.GREETING + ":" + fs.readFileSync(0,"utf8"))'],
      cwd: dir,
      network: { mode: 'none' },
      env: { GREETING: 'hello' },
      stdin: 'world',
    });
    expect(res.exitCode).toBe(0);
    expect(res.stdout.trim()).toBe('hello:world');
    expect(res.timedOut).toBe(false);
    expect(res.cancelled).toBe(false);
  });

  it('enforces 3-axis monotonic timeouts (total and inactivity)', async () => {
    const dir = await makeTempDir();
    const sandbox = new Sandbox({ mode: 'disabled', scratchBaseDir: join(dir, 'scratch') });

    const res = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'setTimeout(() => {}, 10000)'],
      cwd: dir,
      network: { mode: 'none' },
      timeout: { inactivityMs: 120, totalMs: 5_000 },
    });
    expect(res.timedOut).toBe(true);
    expect(res.timeoutAxis).toBe('inactivity');
  });

  it('supports AbortSignal cancellation before and during execution', async () => {
    const dir = await makeTempDir();
    const sandbox = new Sandbox({ mode: 'disabled', scratchBaseDir: join(dir, 'scratch') });

    const preAborted = new AbortController();
    preAborted.abort();
    const r1 = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'console.log("never")'],
      cwd: dir,
      network: { mode: 'none' },
      signal: preAborted.signal,
    });
    expect(r1.cancelled).toBe(true);

    const live = new AbortController();
    setTimeout(() => live.abort(), 80);
    const r2 = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'setTimeout(() => {}, 10000)'],
      cwd: dir,
      network: { mode: 'none' },
      signal: live.signal,
    });
    expect(r2.cancelled).toBe(true);
  });

  it('rejects writableRoots overlapping protected roots and unsafe scratchFiles paths', async () => {
    const dir = await makeTempDir();
    const secretDir = join(dir, 'secrets');
    const stateDir = join(dir, 'state');
    const childWorktree = join(stateDir, 'wt-1');
    await mkdir(secretDir, { recursive: true });
    await mkdir(childWorktree, { recursive: true });

    const sandbox = new Sandbox({
      mode: 'disabled',
      scratchBaseDir: join(dir, 'scratch'),
      protectedRoots: {
        namedRoots: { secrets: secretDir },
        defaultDenyParentRoots: [stateDir],
      },
    });

    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-e', ''],
        cwd: dir,
        network: { mode: 'none' },
        writableRoots: [secretDir],
      }),
    ).rejects.toThrow(SandboxPolicyError);

    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-e', ''],
        cwd: dir,
        network: { mode: 'none' },
        writableRoots: [stateDir],
      }),
    ).rejects.toThrow(SandboxPolicyError);

    // Child under defaultDenyParentRoots IS permitted
    const ok = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'console.log("ok")'],
      cwd: childWorktree,
      network: { mode: 'none' },
      writableRoots: [childWorktree],
    });
    expect(ok.exitCode).toBe(0);

    // Path traversal in scratchFiles is rejected
    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-e', ''],
        cwd: childWorktree,
        network: { mode: 'none' },
        writableRoots: [childWorktree],
        scratchFiles: { '../escape.txt': 'nope' },
      }),
    ).rejects.toThrow(SandboxPolicyError);
  });

  it('builds Seatbelt, bwrap, and Windows AppContainer specs cleanly', () => {
    const sbpl = buildMacSeatbeltProfile({
      network: { mode: 'online', allowLocalLoopback: true },
      readRoots: ['/usr', '/bin'],
      writableDirs: ['/tmp/wt'],
      strictDenyWriteRoots: ['/tmp/protected'],
      defaultDenyParentRoots: ['/tmp/state'],
      readOnlyPaths: ['/tmp/wt/.git'],
      allowedLoopbackPorts: [8080],
      allowLocalLoopback: true,
    });
    expect(sbpl).toContain('(deny default)');
    expect(sbpl).toContain('com.apple.sandbox.pty');
    expect(sbpl).toContain('(allow file-link (subpath "/tmp/wt"))');
    expect(sbpl).toContain('(allow network-bind (local tcp "localhost:*"))');

    const bwrapOffline = buildLinuxBwrapArgs({
      online: false,
      cwd: '/tmp/wt',
      readRoots: ['/usr'],
      writableDirs: ['/tmp/wt'],
      readOnlyPaths: ['/tmp/wt/.git'],
    });
    expect(bwrapOffline).toContain('--unshare-all');
    expect(bwrapOffline).not.toContain('--share-net');
    expect(bwrapOffline).toContain('--ro-bind');

    const winCfg = serializeWindowsLauncherConfig({
      profileName: 'cadre.test',
      executable: 'C:\\node.exe',
      args: ['-v'],
      cwd: 'C:\\wt',
      env: { FOO: 'bar' },
      readRoots: ['C:\\read'],
      writableRoots: ['C:\\wt'],
      denyWriteRoots: ['C:\\wt\\.git'],
      online: false,
      loopbackListeners: [],
    });
    expect(winCfg).toContain('ONLINE 0');
    expect(isWindowsSystemRoot('C:\\Windows\\System32')).toBe(true);
    expect(resolveShellCommand('echo hi', 'linux')).toEqual({ command: '/bin/sh', args: ['-c', 'echo hi'] });
    expect(stripVSCodeEnv({ VSCODE_IPC_HOOK: 'x', PATH: '/usr/bin' })).toEqual({ PATH: '/usr/bin' });
  });

  it('tracks ThreeAxisTimeoutController progress resets', async () => {
    const fired: string[] = [];
    const ctrl = new ThreeAxisTimeoutController({
      inactivityMs: 500,
      progressMs: 80,
      totalMs: 500,
      onTimeout: (axis) => fired.push(axis),
    });
    await new Promise((r) => setTimeout(r, 40));
    ctrl.noteProgress();
    expect(fired).toEqual([]);
    await new Promise((r) => setTimeout(r, 110));
    expect(fired).toEqual(['progress']);
    ctrl.dispose();
  });

  it('streams multi-byte UTF-8 safely, supports noteProgress controls, and resolves executables with spaces', async () => {
    const dir = await makeTempDir();
    const sandbox = new Sandbox({ mode: 'disabled', scratchBaseDir: join(dir, 'scratch') });

    // Stream split UTF-8 bytes across separate writes -> StringDecoder avoids U+FFFD
    const streamed: string[] = [];
    const utf8Script = [
      `const buf = Buffer.from('🚀✨', 'utf8');`,
      `process.stdout.write(buf.subarray(0, 2));`,
      `setTimeout(() => { process.stdout.write(buf.subarray(2)); }, 20);`,
    ].join(' ');
    const utf8Res = await sandbox.exec({
      command: process.execPath,
      args: ['-e', utf8Script],
      cwd: dir,
      network: { mode: 'none' },
      onOutput: (chunk, stream) => {
        if (stream === 'stdout') streamed.push(chunk);
      },
    });
    expect(utf8Res.exitCode).toBe(0);
    expect(streamed.join('')).toBe('🚀✨');

    // onOutput controls.noteProgress() keeps progress timeout alive
    const progressRes = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'let i=0; const t=setInterval(()=>{ console.log("tick"); if(++i===3){ clearInterval(t); } }, 50);'],
      cwd: dir,
      network: { mode: 'none' },
      timeout: { progressMs: 110, totalMs: 2_000 },
      onOutput: (chunk, _stream, controls) => {
        if (chunk.includes('tick')) controls?.noteProgress();
      },
    });
    expect(progressRes.exitCode).toBe(0);
    expect(progressRes.timedOut).toBe(false);

    // DirectDriver rejects loopback listener handoff
    await expect(
      sandbox.exec({
        command: process.execPath,
        args: ['-v'],
        cwd: dir,
        network: { mode: 'none', listeners: [{ name: 'rpc' }] },
      }),
    ).rejects.toThrow(SandboxUnavailableError);

    // resolveExecutableRealpath handles paths with spaces
    const spacedDir = join(dir, 'Program Files');
    await mkdir(spacedDir, { recursive: true });
    const fakeBin = join(spacedDir, process.platform === 'win32' ? 'my-tool.cmd' : 'my-tool');
    await writeFile(
      fakeBin,
      process.platform === 'win32' ? '@echo off\r\necho ok\r\n' : '#!/bin/sh\necho ok\n',
    );
    await chmod(fakeBin, 0o755).catch(() => undefined);
    expect(await resolveExecutableRealpath(fakeBin, [])).toBeDefined();

    // Linux loopback bootstrap + ProcessExecutionError formatting
    const bootstrap = buildLinuxLoopbackBootstrap([{ name: 'api' }], 'node', ['-v']);
    expect(bootstrap).toContain('CADRE_LOOPBACK_PORTS');
    const procErr = new ProcessExecutionError('node', ['-e', 'x'], {
      exitCode: 124,
      stdout: '',
      stderr: 'stuck',
      durationMs: 500,
      timedOut: true,
      timeoutAxis: 'progress',
      cancelled: false,
    });
    expect(procErr.message).toContain('timed out after 500ms (progress)');
  });

  it('enforces real OS filesystem & network confinement when available on host', async () => {
    const dir = await makeTempDir();
    const scratchDir = join(dir, 'scratch');
    const allowedDir = join(dir, 'allowed');
    const forbiddenDir = join(dir, 'forbidden');
    await mkdir(allowedDir, { recursive: true });
    await mkdir(forbiddenDir, { recursive: true });
    await writeFile(join(allowedDir, '.git'), 'gitdir: /somewhere\n');

    const sandbox = new Sandbox({ scratchBaseDir: scratchDir });
    const health = await sandbox.checkHealth();
    if (!health.ok) {
      // Host lacks sandbox binary or kernel permission (e.g., restricted container)
      return;
    }

    expect(health.confined).toBe(true);

    // Scratch files seeded into private HOME and isolated from host HOME
    const scratchCheck = await sandbox.exec({
      command: process.execPath,
      args: ['-e', 'const fs=require("node:fs"); const p=require("node:path"); console.log(fs.readFileSync(p.join(process.env.HOME, ".cfg/token"), "utf8"))'],
      cwd: allowedDir,
      network: { mode: 'none' },
      writableRoots: [allowedDir],
      scratchFiles: { '.cfg/token': 'secret-seed' },
    });
    expect(scratchCheck.exitCode).toBe(0);
    expect(scratchCheck.stdout.trim()).toBe('secret-seed');

    // .git marker inside writable root remains unwritable
    const gitMutate = await sandbox.exec({
      command: process.execPath,
      args: ['-e', `require("node:fs").writeFileSync(${JSON.stringify(join(allowedDir, '.git'))}, "hacked")`],
      cwd: allowedDir,
      network: { mode: 'none' },
      writableRoots: [allowedDir],
    });
    expect(gitMutate.exitCode).not.toBe(0);
    expect(await readFile(join(allowedDir, '.git'), 'utf8')).toBe('gitdir: /somewhere\n');

    // Negative write outside writable root fails
    const escapedPath = join(forbiddenDir, 'escape.txt');
    const negWrite = await sandbox.exec({
      command: process.execPath,
      args: ['-e', `require("node:fs").writeFileSync(${JSON.stringify(escapedPath)}, "bad")`],
      cwd: allowedDir,
      network: { mode: 'none' },
      writableRoots: [allowedDir],
      readableRoots: [forbiddenDir],
    });
    expect(negWrite.exitCode).not.toBe(0);
    expect(await stat(escapedPath).then(() => true, () => false)).toBe(false);

    // Offline network fails to connect to local server
    const server = createServer((s) => s.destroy());
    await new Promise<void>((res) => server.listen(0, '127.0.0.1', () => res()));
    const port = (server.address() as { port: number }).port;
    try {
      const negNet = await sandbox.exec({
        command: process.execPath,
        args: ['-e', `const net=require("node:net"); const s=net.connect({host:"127.0.0.1",port:${port}}); s.on("connect",()=>process.exit(0)); s.on("error",()=>process.exit(42)); setTimeout(()=>process.exit(43),2000);`],
        cwd: allowedDir,
        network: { mode: 'none' },
        writableRoots: [allowedDir],
      });
      expect(negNet.exitCode).not.toBe(0);
    } finally {
      await new Promise<void>((res) => server.close(() => res()));
    }
  });
});
