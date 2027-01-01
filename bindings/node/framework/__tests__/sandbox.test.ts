import {
  mkdir,
  mkdtemp,
  readFile,
  realpath,
  rm,
  writeFile,
} from 'node:fs/promises';
import { createServer, type AddressInfo } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';
import {
  DockerSandboxDriver,
  FsPolicy,
  ProcessGroup,
  Sandbox,
  SandboxError,
  ToolchainPresets,
  resolveHelperPath,
} from '@cadre-dev/framework/sandbox';
import { native } from '@cadre-dev/native';

const REQUIRE_CONFINEMENT = process.env.CADRE_REQUIRE_CONFINEMENT === '1';
const E2E_DOCKER = process.env.CADRE_E2E_DOCKER === '1';

const tempDirs: string[] = [];

async function makeTempDir(prefix: string): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), prefix));
  const canon = await realpath(dir);
  tempDirs.push(canon);
  return canon;
}

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await rm(dir, { recursive: true, force: true }).catch(() => {});
  }
});

function nodeEval(code: string): { command: string; args: string[] } {
  return { command: process.execPath, args: ['-e', code] };
}

describe('@cadre-dev/framework/sandbox (Rust-backed)', () => {
  it('loads native addon metadata and resolves bundled cadre-helper', () => {
    const info = native.nativeInfo();
    expect(info.dockerEnabled).toBe(true);
    expect(info.sandboxVersion).toMatch(/^\d+\.\d+\.\d+/);
    expect(info.workspaceVersion).toMatch(/^\d+\.\d+\.\d+/);

    const helper = resolveHelperPath();
    expect(helper.length).toBeGreaterThan(0);
    expect(helper.toLowerCase()).toContain('cadre-helper');
  });

  it('verifies real OS confinement and enforces write-allowed, write-denied, .git protection, and offline network', async () => {
    const root = await makeTempDir('cadre-node-sb-confine-');
    const scratch = join(root, 'scratch');
    const allowed = join(root, 'allowed');
    const forbidden = join(root, 'forbidden');
    await Promise.all([
      mkdir(scratch, { recursive: true }),
      mkdir(allowed, { recursive: true }),
      mkdir(forbidden, { recursive: true }),
    ]);
    await writeFile(join(allowed, '.git'), 'gitdir: /nonexistent/gitdir\n');

    const sandbox = new Sandbox({
      mode: 'auto',
      scratchBaseDir: scratch,
      presets: [ToolchainPresets.node()],
    });

    const health = await sandbox.checkHealth();
    if (REQUIRE_CONFINEMENT) {
      expect(health.ok).toBe(true);
      expect(health.confined).toBe(true);
    }
    if (!health.ok || !health.confined) {
      return;
    }

    const verified = await sandbox.verify();
    expect(verified.ok).toBe(true);
    expect(verified.confined).toBe(true);
    expect(sandbox.confined).toBe(true);
    expect(['seatbelt', 'bwrap', 'appcontainer']).toContain(sandbox.mechanism);

    // 1. Write inside allowed root succeeds.
    const okWrite = await sandbox.exec({
      ...nodeEval(`require('node:fs').writeFileSync(${JSON.stringify(join(allowed, 'ok.txt'))}, 'written')`),
      cwd: allowed,
      writableRoots: [allowed],
      network: { mode: 'none' },
    });
    expect(okWrite.exitCode).toBe(0);
    expect(await readFile(join(allowed, 'ok.txt'), 'utf8')).toBe('written');

    // 2. Write outside allowed root is blocked by OS confinement.
    const deniedFile = join(forbidden, 'escaped.txt');
    const deniedWrite = await sandbox.exec({
      ...nodeEval(`require('node:fs').writeFileSync(${JSON.stringify(deniedFile)}, 'nope')`),
      cwd: allowed,
      writableRoots: [allowed],
      network: { mode: 'none' },
    });
    expect(deniedWrite.exitCode).not.toBe(0);
    await expect(readFile(deniedFile, 'utf8')).rejects.toThrow();

    // 3. .git worktree marker inside writable root is protected read-only.
    const gitTamper = await sandbox.exec({
      ...nodeEval(`require('node:fs').writeFileSync(${JSON.stringify(join(allowed, '.git'))}, 'tampered')`),
      cwd: allowed,
      writableRoots: [allowed],
      network: { mode: 'none' },
    });
    expect(gitTamper.exitCode).not.toBe(0);
    expect(await readFile(join(allowed, '.git'), 'utf8')).toBe('gitdir: /nonexistent/gitdir\n');

    // 4. Offline network blocks TCP connect to a live local server.
    const server = createServer((sock) => {
      sock.end('hello');
    });
    await new Promise<void>((res) => server.listen(0, '127.0.0.1', res));
    const port = (server.address() as AddressInfo).port;
    try {
      const netCheck = await sandbox.exec({
        ...nodeEval(`
          const net = require('node:net');
          const s = net.connect(${port}, '127.0.0.1');
          s.setTimeout(1500);
          s.on('connect', () => { s.destroy(); process.exit(0); });
          s.on('error', () => process.exit(42));
          s.on('timeout', () => { s.destroy(); process.exit(43); });
        `),
        cwd: allowed,
        writableRoots: [allowed],
        network: { mode: 'none' },
      });
      expect(netCheck.exitCode).not.toBe(0);

      // 5. Loopback mode works when supported by the host driver.
      if (sandbox.capabilities.loopback) {
        const loopbackResult = await sandbox.exec({
          ...nodeEval(`
            const net = require('node:net');
            const srv = net.createServer((c) => c.end('pong'));
            srv.listen(0, '127.0.0.1', () => {
              const p = srv.address().port;
              const cli = net.connect(p, '127.0.0.1');
              let data = '';
              cli.on('data', (d) => data += d.toString());
              cli.on('end', () => {
                process.stdout.write(data);
                srv.close(() => process.exit(0));
              });
              cli.on('error', (e) => { console.error(e.message); process.exit(1); });
            });
          `),
          cwd: allowed,
          writableRoots: [allowed],
          network: { mode: 'loopback' },
        });
        expect(loopbackResult.exitCode).toBe(0);
        expect(loopbackResult.stdout).toBe('pong');
      }

      // 6. Loopback forwardHostPorts when supported by the host driver (Linux bwrap).
      if (sandbox.capabilities.forwardHostPorts) {
        const forwardedResult = await sandbox.exec({
          ...nodeEval(`
            const net = require('node:net');
            const cli = net.connect(${port}, '127.0.0.1');
            let data = '';
            cli.on('data', (d) => data += d.toString());
            cli.on('end', () => { process.stdout.write(data); process.exit(0); });
            cli.on('error', (e) => { console.error(e.message); process.exit(1); });
          `),
          cwd: allowed,
          writableRoots: [allowed],
          network: { mode: 'loopback', forwardHostPorts: [port] },
        });
        expect(forwardedResult.exitCode).toBe(0);
        expect(forwardedResult.stdout).toBe('hello');
      }
    } finally {
      await new Promise<void>((res) => server.close(() => res()));
    }
  });

  it('preserves immutability on sandbox.derive() and surfaces typed SandboxError codes', async () => {
    const root = await makeTempDir('cadre-node-sb-derive-');
    const scratch = join(root, 'scratch');
    const workspace = join(root, 'workspace');
    const protectedDir = join(root, 'protected');
    await Promise.all([
      mkdir(scratch, { recursive: true }),
      mkdir(workspace, { recursive: true }),
      mkdir(protectedDir, { recursive: true }),
    ]);

    const base = new Sandbox({
      mode: 'disabled',
      scratchBaseDir: scratch,
      fsPolicy: FsPolicy.defaultDenyParent(root),
    });

    const derived = base.derive({
      fsPolicy: FsPolicy.denyWrite(protectedDir, 'secrets'),
      presets: [ToolchainPresets.node()],
    });

    // Base sandbox still allows writing to protectedDir (it was NOT mutated by derive()).
    const baseRes = await base.exec({
      ...nodeEval(`process.stdout.write('ok')`),
      cwd: protectedDir,
      writableRoots: [protectedDir],
    });
    expect(baseRes.exitCode).toBe(0);
    expect(baseRes.stdout).toBe('ok');

    // Derived sandbox rejects protectedDir as writable with SANDBOX_POLICY_DENIED.
    await expect(
      derived.exec({
        ...nodeEval(`process.stdout.write('nope')`),
        cwd: protectedDir,
        writableRoots: [protectedDir],
      }),
    ).rejects.toMatchObject({
      name: 'SandboxError',
      code: 'SANDBOX_POLICY_DENIED',
    });

    // Writing to the DefaultDenyParent root itself is also rejected with SANDBOX_POLICY_DENIED.
    try {
      await base.exec({
        ...nodeEval(`process.stdout.write('nope')`),
        cwd: root,
        writableRoots: [root],
      });
      expect.unreachable('expected SANDBOX_POLICY_DENIED');
    } catch (err) {
      expect(err).toBeInstanceOf(SandboxError);
      expect((err as SandboxError).code).toBe('SANDBOX_POLICY_DENIED');
    }

    // Invalid scratchFiles traversal is rejected with SANDBOX_POLICY_DENIED.
    await expect(
      base.exec({
        ...nodeEval(`process.exit(0)`),
        cwd: workspace,
        writableRoots: [workspace],
        scratchFiles: [{ relativePath: '../escape.txt', content: 'bad' }],
      }),
    ).rejects.toMatchObject({
      name: 'SandboxError',
      code: 'SANDBOX_POLICY_DENIED',
    });

    // Missing explicit helperPath surfaces SANDBOX_HELPER_MISSING.
    const badHelperSandbox = new Sandbox({
      mode: 'auto',
      scratchBaseDir: scratch,
      helperPath: join(root, 'does-not-exist-helper'),
    });
    expect(() => badHelperSandbox.resolveHelperPath()).toThrow(SandboxError);
    try {
      badHelperSandbox.resolveHelperPath();
    } catch (err) {
      expect((err as SandboxError).code).toBe('SANDBOX_HELPER_MISSING');
    }
  });

  it('supports opt-in ToolchainPresets without implicit application', () => {
    const macos = ToolchainPresets.macosSdk();
    const rust = ToolchainPresets.rustCargoOffline();
    const nodePreset = ToolchainPresets.node();
    const combined = ToolchainPresets.combine(macos, rust, nodePreset);

    expect(rust.cargoOfflineRegistry).toBe(true);
    expect(nodePreset.extraReadRoots.length).toBeGreaterThan(0);
    expect(combined.cargoOfflineRegistry).toBe(true);
    expect(combined.extraReadRoots.length).toBeGreaterThanOrEqual(nodePreset.extraReadRoots.length);
  });

  it('streams stdout/stderr via async iterables, writes stdin, and supports noteProgress()', async () => {
    const root = await makeTempDir('cadre-node-sb-spawn-');
    const scratch = join(root, 'scratch');
    await mkdir(scratch, { recursive: true });

    const sandbox = new Sandbox({
      mode: 'auto',
      scratchBaseDir: scratch,
      presets: [ToolchainPresets.node()],
    });

    // Interactive stdin -> stdout & stderr streaming via spawn()
    const child = await sandbox.spawn({
      ...nodeEval(`
        let buf = '';
        process.stdin.setEncoding('utf8');
        process.stdin.on('data', (d) => { buf += d; });
        process.stdin.on('end', () => {
          process.stdout.write('OUT:' + buf.toUpperCase());
          process.stderr.write('ERR:' + buf.length);
        });
      `),
      cwd: root,
      writableRoots: [root],
      network: { mode: 'none' },
    });

    expect(child.pid).toBeTypeOf('number');
    await child.writeStdin('hello ');
    await child.writeStdin(Buffer.from('cadre'));
    await child.closeStdin();

    const outChunks: Buffer[] = [];
    const errChunks: Buffer[] = [];
    const [res] = await Promise.all([
      child.wait(),
      (async () => {
        for await (const chunk of child.stdout) outChunks.push(chunk);
      })(),
      (async () => {
        for await (const chunk of child.stderr) errChunks.push(chunk);
      })(),
    ]);

    expect(res.exitCode).toBe(0);
    expect(res.timedOut).toBe(false);
    expect(res.cancelled).toBe(false);
    expect(Buffer.concat(outChunks).toString('utf8')).toBe('OUT:HELLO CADRE');
    expect(Buffer.concat(errChunks).toString('utf8')).toBe('ERR:11');

    // noteProgress() resets progressMs timeout so a 450ms task succeeds with a 250ms progress budget
    const progressChild = await sandbox.spawn({
      ...nodeEval(`
        let ticks = 0;
        const t = setInterval(() => {
          ticks += 1;
          process.stdout.write('tick-' + ticks + '\\n');
          if (ticks >= 4) { clearInterval(t); process.exit(0); }
        }, 100);
      `),
      cwd: root,
      writableRoots: [root],
      network: { mode: 'none' },
      timeout: { progressMs: 300, totalMs: 5_000 },
    });

    let sawTicks = 0;
    const drainOut = (async () => {
      for await (const chunk of progressChild.stdout) {
        if (chunk.toString('utf8').includes('tick-')) {
          sawTicks += 1;
          progressChild.noteProgress();
        }
      }
    })();
    const [progressRes] = await Promise.all([progressChild.wait(), drainOut]);
    expect(progressRes.exitCode).toBe(0);
    expect(progressRes.timedOut).toBe(false);
    expect(sawTicks).toBeGreaterThanOrEqual(1);
  });

  it('enforces timeout axes (total, inactivity, progress) and streaming exec callbacks', async () => {
    const root = await makeTempDir('cadre-node-sb-timeout-');
    const scratch = join(root, 'scratch');
    await mkdir(scratch, { recursive: true });

    const sandbox = new Sandbox({
      mode: 'disabled',
      scratchBaseDir: scratch,
    });

    // 1. Total timeout
    const totalRes = await sandbox.exec({
      ...nodeEval(`setTimeout(() => {}, 10_000)`),
      cwd: root,
      timeout: { totalMs: 150 },
    });
    expect(totalRes.timedOut).toBe(true);
    expect(totalRes.timeoutAxis).toBe('total');
    expect(totalRes.cancelled).toBe(false);

    // 2. Inactivity timeout
    const inactivityRes = await sandbox.exec({
      ...nodeEval(`setTimeout(() => {}, 10_000)`),
      cwd: root,
      timeout: { inactivityMs: 150, totalMs: 5_000 },
    });
    expect(inactivityRes.timedOut).toBe(true);
    expect(inactivityRes.timeoutAxis).toBe('inactivity');

    // 3. Progress timeout (noisy output without progress keeps inactivity alive, trips progress)
    const progressTimeoutRes = await sandbox.exec({
      ...nodeEval(`setInterval(() => process.stdout.write('.'), 40)`),
      cwd: root,
      timeout: { inactivityMs: 1_000, progressMs: 180, totalMs: 5_000 },
    });
    expect(progressTimeoutRes.timedOut).toBe(true);
    expect(progressTimeoutRes.timeoutAxis).toBe('progress');

    // 4. Streaming exec() with onOutput, isProgress, and maxBuffer
    const seen: Array<{ stream: string; chunk: string }> = [];
    const streamRes = await sandbox.exec({
      ...nodeEval(`
        process.stdout.write('0123456789ABCDEF');
        process.stderr.write('warn-tail');
      `),
      cwd: root,
      maxBuffer: 8,
      onOutput(chunk, stream) {
        seen.push({ stream, chunk });
      },
      isProgress: (chunk) => chunk.includes('0123'),
    });
    expect(streamRes.exitCode).toBe(0);
    expect(streamRes.stdout).toBe('89ABCDEF');
    expect(streamRes.stderr).toBe('arn-tail');
    expect(seen.some((e) => e.stream === 'stdout')).toBe(true);
    expect(seen.some((e) => e.stream === 'stderr')).toBe(true);
  });

  it('preserves arbitrary JS AbortSignal.reason on exec() and spawn() cancellation', async () => {
    const root = await makeTempDir('cadre-node-sb-cancel-');
    const scratch = join(root, 'scratch');
    await mkdir(scratch, { recursive: true });

    const sandbox = new Sandbox({
      mode: 'disabled',
      scratchBaseDir: scratch,
    });

    // 1. Pre-aborted AbortSignal with Error instance on exec()
    const preAc = new AbortController();
    const preReason = new Error('pre-aborted-reason');
    preAc.abort(preReason);
    const preRes = await sandbox.exec({
      ...nodeEval(`setTimeout(() => {}, 10_000)`),
      cwd: root,
      signal: preAc.signal,
    });
    expect(preRes.cancelled).toBe(true);
    expect(preRes.timedOut).toBe(false);
    expect(preRes.cancelReason).toBe(preReason);

    // 2. Pre-aborted AbortSignal on spawn() rejects with SANDBOX_CANCELLED preserving cancelReason
    await expect(
      sandbox.spawn({
        ...nodeEval(`setTimeout(() => {}, 10_000)`),
        cwd: root,
        signal: preAc.signal,
      }),
    ).rejects.toMatchObject({
      name: 'SandboxError',
      code: 'SANDBOX_CANCELLED',
      cancelReason: preReason,
    });

    // 3. Mid-run AbortSignal with custom object reason on exec()
    const liveAc = new AbortController();
    const customObjReason = { kind: 'user-stop', ticket: 42 };
    setTimeout(() => liveAc.abort(customObjReason), 100);
    const liveRes = await sandbox.exec({
      ...nodeEval(`setTimeout(() => {}, 10_000)`),
      cwd: root,
      signal: liveAc.signal,
    });
    expect(liveRes.cancelled).toBe(true);
    expect(liveRes.timedOut).toBe(false);
    expect(liveRes.cancelReason).toBe(customObjReason);

    // 4. Mid-run AbortSignal on spawn() preserves signal.reason
    const spawnAc = new AbortController();
    const spawnReason = new Error('spawn-cancelled');
    const child = await sandbox.spawn({
      ...nodeEval(`setTimeout(() => {}, 10_000)`),
      cwd: root,
      signal: spawnAc.signal,
    });
    setTimeout(() => spawnAc.abort(spawnReason), 80);
    const spawnRes = await child.wait();
    expect(spawnRes.cancelled).toBe(true);
    expect(spawnRes.cancelReason).toBe(spawnReason);
  });

  it('tears down live children cleanly via scoped ProcessGroup and AsyncDisposable', async () => {
    const root = await makeTempDir('cadre-node-sb-pg-');
    const scratch = join(root, 'scratch');
    await mkdir(scratch, { recursive: true });

    const group = new ProcessGroup();
    expect(group.trackedCount).toBe(0);

    // External PID tracking validation (rejects 0, 1 [POSIX kill(-1)], and self PID)
    for (const invalidPid of [0, 1, process.pid]) {
      try {
        group.trackPid(invalidPid);
        expect.unreachable(`expected SANDBOX_POLICY_DENIED for PID ${invalidPid}`);
      } catch (err) {
        expect(err).toBeInstanceOf(SandboxError);
        expect((err as SandboxError).code).toBe('SANDBOX_POLICY_DENIED');
      }
    }
    group.trackPid(999_999);
    expect(group.trackedCount).toBe(1);
    expect(group.untrackPid(999_999)).toBe(true);
    expect(group.trackedCount).toBe(0);

    const sandbox = new Sandbox({
      mode: 'disabled',
      scratchBaseDir: scratch,
      processGroup: group,
    });

    const child = await sandbox.spawn({
      ...nodeEval(`setTimeout(() => {}, 30_000)`),
      cwd: root,
    });
    expect(group.trackedCount).toBe(1);

    group.killAll('group teardown');
    const res = await child.wait();
    expect(res.cancelled).toBe(true);
    expect(group.trackedCount).toBe(0);

    // `await using` on ConfinedChild tears down a running child automatically
    let disposedChildWait: Promise<unknown>;
    {
      await using scopedChild = await sandbox.spawn({
        ...nodeEval(`setTimeout(() => {}, 30_000)`),
        cwd: root,
      });
      expect(group.trackedCount).toBe(1);
      disposedChildWait = scopedChild.wait();
    }
    await disposedChildWait;
    expect(group.trackedCount).toBe(0);

    // `using` on ProcessGroup disposes cleanly
    {
      using scopedGroup = new ProcessGroup();
      const s2 = new Sandbox({ mode: 'disabled', scratchBaseDir: scratch, processGroup: scopedGroup });
      const c2 = await s2.spawn({ ...nodeEval(`setTimeout(() => {}, 30_000)`), cwd: root });
      expect(scopedGroup.trackedCount).toBe(1);
      // exiting scope invokes [Symbol.dispose]() -> killAll()
      void c2;
    }
  });

  it('validates DockerSandboxDriver configuration eagerly and constructs docker-backed Sandbox', async () => {
    const root = await makeTempDir('cadre-node-sb-docker-');
    const scratch = join(root, 'scratch');
    await mkdir(scratch, { recursive: true });

    expect(() => new DockerSandboxDriver({ image: '   ' })).toThrow(SandboxError);
    try {
      new DockerSandboxDriver({ image: '' });
    } catch (err) {
      expect((err as SandboxError).code).toBe('SANDBOX_POLICY_DENIED');
    }

    const driver = new DockerSandboxDriver({
      image: 'node:26-slim',
      resources: {
        cpuShares: 512,
        memoryMb: 512,
        pidsLimit: 64,
        ulimits: [{ type: 'nofile', soft: 1024, hard: 2048 }],
      },
      extraRunArgs: ['--read-only'],
      probeRuntime: 'sh',
    });
    expect(driver.image).toBe('node:26-slim');
    expect(driver.dockerCommand).toBe('docker');

    const sandbox = new Sandbox({
      scratchBaseDir: scratch,
      driver,
    });
    expect(sandbox.mechanism).toBe('docker');
    expect(sandbox.confined).toBe(true);
  });

  it.runIf(E2E_DOCKER)('runs real Docker sandbox verify() and exec() when CADRE_E2E_DOCKER=1', async () => {
    const root = await makeTempDir('cadre-node-sb-docker-e2e-');
    const scratch = join(root, 'scratch');
    const work = join(root, 'work');
    await Promise.all([mkdir(scratch, { recursive: true }), mkdir(work, { recursive: true })]);

    const sandbox = new Sandbox({
      scratchBaseDir: scratch,
      driver: new DockerSandboxDriver({ image: 'node:26-slim' }),
    });

    const verified = await sandbox.verify();
    expect(verified.ok).toBe(true);
    expect(verified.confined).toBe(true);
    expect(verified.mechanism).toBe('docker');

    const res = await sandbox.exec({
      command: 'node',
      args: ['-e', `require('node:fs').writeFileSync('out.txt', 'from-docker'); console.log('ok')`],
      cwd: work,
      writableRoots: [work],
      network: { mode: 'none' },
    });
    expect(res.exitCode).toBe(0);
    expect(res.stdout.trim()).toBe('ok');
    expect(await readFile(join(work, 'out.txt'), 'utf8')).toBe('from-docker');
  });

  it('rejects missing paths and directories in resolveHelperPath with typed SandboxError and ignores whitespace helperPath', async () => {
    const tempDir = await makeTempDir('cadre-node-sb-helper-dir-');
    const scratch = join(tempDir, 'scratch');
    await mkdir(scratch, { recursive: true });

    for (const badPath of ['/nonexistent-cadre-helper-xyz', tempDir]) {
      try {
        resolveHelperPath(badPath);
        expect.unreachable(`expected SANDBOX_HELPER_MISSING for ${badPath}`);
      } catch (err) {
        expect(err).toBeInstanceOf(SandboxError);
        expect((err as SandboxError).code).toBe('SANDBOX_HELPER_MISSING');
      }
    }

    // Empty / whitespace helperPath falls back to bundled sibling helper discovery (matching Rust).
    const whitespaceHelperSandbox = new Sandbox({
      mode: 'auto',
      scratchBaseDir: scratch,
      helperPath: '   ',
    });
    const resolved = whitespaceHelperSandbox.resolveHelperPath();
    expect(resolved.toLowerCase()).toContain('cadre-helper');
  });

  it('deterministically tears down child processes when streaming onOutput or isProgress throws', async () => {
    const root = await makeTempDir('cadre-node-sb-stream-throw-');
    const scratch = join(root, 'scratch');
    await mkdir(scratch, { recursive: true });

    const group = new ProcessGroup();
    const sandbox = new Sandbox({
      mode: 'disabled',
      scratchBaseDir: scratch,
      processGroup: group,
    });

    const ac = new AbortController();
    const outputBoom = new Error('onOutput boom');
    await expect(
      sandbox.exec({
        ...nodeEval(`
          process.stdout.write('chunk-1\\n');
          setInterval(() => process.stdout.write('tick\\n'), 50);
        `),
        cwd: root,
        signal: ac.signal,
        onOutput() {
          throw outputBoom;
        },
      }),
    ).rejects.toBe(outputBoom);

    expect(group.trackedCount).toBe(0);

    const progressBoom = new Error('isProgress boom');
    await expect(
      sandbox.exec({
        ...nodeEval(`
          process.stdout.write('chunk-2\\n');
          setInterval(() => process.stdout.write('tick\\n'), 50);
        `),
        cwd: root,
        isProgress() {
          throw progressBoom;
        },
      }),
    ).rejects.toBe(progressBoom);

    expect(group.trackedCount).toBe(0);
  });

  it('uses first-writer-wins for cancelReason between child.cancel() and AbortSignal', async () => {
    const root = await makeTempDir('cadre-node-sb-cancel-fww-');
    const scratch = join(root, 'scratch');
    await mkdir(scratch, { recursive: true });

    const sandbox = new Sandbox({
      mode: 'disabled',
      scratchBaseDir: scratch,
    });

    const ac = new AbortController();
    const firstReason = { source: 'explicit-cancel', seq: 1 };
    const laterAbortReason = { source: 'abort-signal', seq: 2 };

    const child = await sandbox.spawn({
      ...nodeEval(`setTimeout(() => {}, 30_000)`),
      cwd: root,
      signal: ac.signal,
    });

    child.cancel(firstReason);
    ac.abort(laterAbortReason);

    const result = await child.wait();
    expect(result.cancelled).toBe(true);
    expect(result.cancelReason).toBe(firstReason);
  });

  it('bounds post-exit stdout draining when a grandchild keeps stdout open and trickles bytes', async () => {
    const root = await makeTempDir('cadre-node-sb-grandchild-');
    const scratch = join(root, 'scratch');
    await mkdir(scratch, { recursive: true });

    const sandbox = new Sandbox({
      mode: 'disabled',
      scratchBaseDir: scratch,
    });

    // Parent spawns a detached grandchild inheriting stdout that trickles bytes every 40ms
    // for 4 seconds, while the parent exits immediately.
    const started = Date.now();
    const child = await sandbox.spawn({
      ...nodeEval(`
        const { spawn } = require('node:child_process');
        const gc = spawn(
          process.execPath,
          ['-e', 'let n = 0; const t = setInterval(() => { process.stdout.write("."); if (++n >= 100) { clearInterval(t); process.exit(0); } }, 40);'],
          { detached: true, stdio: ['ignore', 'inherit', 'ignore'] },
        );
        gc.unref();
        process.stdout.write('parent-done\\n');
        process.exit(0);
      `),
      cwd: root,
    });

    const chunks: Buffer[] = [];
    const [res] = await Promise.all([
      child.wait(),
      (async () => {
        for await (const chunk of child.stdout) {
          chunks.push(chunk);
        }
      })(),
    ]);

    const elapsedMs = Date.now() - started;
    expect(res.exitCode).toBe(0);
    expect(Buffer.concat(chunks).toString('utf8')).toContain('parent-done');
    // Must stop around POST_EXIT_DRAIN_MAX (1s) instead of waiting ~4s for the grandchild.
    expect(elapsedMs).toBeLessThan(3_000);
  });

  it('supports env unset via null and maxBuffer: 0 on both buffered and streaming exec()', async () => {
    const root = await makeTempDir('cadre-node-sb-env-buf-');
    const scratch = join(root, 'scratch');
    await mkdir(scratch, { recursive: true });

    const sandbox = new Sandbox({
      mode: 'disabled',
      scratchBaseDir: scratch,
    });

    const sentinelKey = 'CADRE_TEST_UNSET_ENV_SENTINEL';
    const prevValue = process.env[sentinelKey];
    process.env[sentinelKey] = 'inherited-secret';
    try {
      const envRes = await sandbox.exec({
        ...nodeEval(`process.stdout.write(JSON.stringify({ present: Object.prototype.hasOwnProperty.call(process.env, ${JSON.stringify(sentinelKey)}), kept: process.env.CADRE_TEST_KEPT_ENV }))`),
        cwd: root,
        env: {
          [sentinelKey]: null,
          CADRE_TEST_KEPT_ENV: 'present-value',
        },
      });
      expect(envRes.exitCode).toBe(0);
      expect(JSON.parse(envRes.stdout)).toEqual({
        present: false,
        kept: 'present-value',
      });
    } finally {
      if (prevValue === undefined) {
        delete process.env[sentinelKey];
      } else {
        process.env[sentinelKey] = prevValue;
      }
    }

    // maxBuffer: 0 on non-streaming exec()
    const zeroBufRes = await sandbox.exec({
      ...nodeEval(`process.stdout.write('stdout-data'); process.stderr.write('stderr-data');`),
      cwd: root,
      maxBuffer: 0,
    });
    expect(zeroBufRes.exitCode).toBe(0);
    expect(zeroBufRes.stdout).toBe('');
    expect(zeroBufRes.stderr).toBe('');

    // maxBuffer: 0 on streaming exec() still invokes onOutput while returning empty buffers
    const streamed: string[] = [];
    const zeroBufStreamRes = await sandbox.exec({
      ...nodeEval(`process.stdout.write('streamed-out'); process.stderr.write('streamed-err');`),
      cwd: root,
      maxBuffer: 0,
      onOutput(chunk) {
        streamed.push(chunk);
      },
    });
    expect(zeroBufStreamRes.exitCode).toBe(0);
    expect(zeroBufStreamRes.stdout).toBe('');
    expect(zeroBufStreamRes.stderr).toBe('');
    expect(streamed.join('')).toContain('streamed-out');
    expect(streamed.join('')).toContain('streamed-err');
  });
});
