import { describe, expect, it } from 'vitest';
import {
  Sandbox,
  SandboxUnavailableError,
  type ProcessRunRequest,
  type SandboxExecResult,
} from '@cadre-dev/framework/sandbox';
import { DockerSandboxDriver } from '@cadre-dev/sandbox-docker';
import { mkdir, mkdtemp, realpath, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

function mockRunner(handler: (req: ProcessRunRequest) => Partial<SandboxExecResult>) {
  const calls: ProcessRunRequest[] = [];
  const fn = async (req: ProcessRunRequest): Promise<SandboxExecResult> => {
    calls.push(req);
    return {
      exitCode: 0,
      stdout: '',
      stderr: '',
      durationMs: 1,
      timedOut: false,
      cancelled: false,
      ...handler(req),
    };
  };
  return { fn, calls };
}

describe('DockerSandboxDriver', () => {
  it('validates image option and verifies Docker daemon availability via docker info', async () => {
    expect(() => new DockerSandboxDriver({ image: '   ' })).toThrow(/non-empty image/);

    const healthy = mockRunner(() => ({ exitCode: 0, stdout: '27.1.0\n' }));
    const driver = new DockerSandboxDriver({
      image: 'node:26-slim',
      dockerCommand: 'podman',
      nodeCommand: '/usr/local/bin/node',
      processRunner: healthy.fn,
    });
    expect(driver.nodeExecutable).toBe('/usr/local/bin/node');
    await expect(driver.checkAvailable()).resolves.toBeUndefined();
    expect(healthy.calls[0]?.command).toBe('podman');
    expect(healthy.calls[0]?.args).toEqual(['info', '--format', '{{.ServerVersion}}']);

    const unhealthy = mockRunner(() => ({ exitCode: 1, stderr: 'Cannot connect to Docker daemon' }));
    const badDriver = new DockerSandboxDriver({ image: 'node:26-slim', processRunner: unhealthy.fn });
    await expect(badDriver.checkAvailable()).rejects.toThrow(SandboxUnavailableError);

    const timedOut = mockRunner(() => ({ exitCode: 0, timedOut: true }));
    await expect(new DockerSandboxDriver({ image: 'node:26-slim', processRunner: timedOut.fn }).checkAvailable()).rejects.toThrow(
      SandboxUnavailableError,
    );
  });

  it('plugs into Sandbox with mounts, nested RO overlays, ulimits, extraRunArgs, online bridge, and safe env forwarding', async () => {
    const dir = await realpath(await mkdtemp(join(tmpdir(), 'cadre-docker-test-')));
    try {
      const workDir = join(dir, 'work');
      const extraRead = join(dir, 'extra-read');
      const nestedSecret = join(workDir, 'secrets');
      await mkdir(nestedSecret, { recursive: true });
      await mkdir(extraRead, { recursive: true });
      await writeFile(join(workDir, '.git'), 'gitdir: /somewhere\n');
      await writeFile(join(nestedSecret, 'key.txt'), 'secret');

      const mock = mockRunner((req) => {
        if (req.args?.[0] === 'info') return { exitCode: 0, stdout: '27.1.0' };
        return { exitCode: 0, stdout: 'from-container\n' };
      });
      const driver = new DockerSandboxDriver({
        image: 'node:26-slim',
        resources: {
          memoryMb: 512,
          pidsLimit: 128,
          cpuShares: 512,
          ulimits: [{ type: 'nofile', soft: 1024, hard: 2048 }],
        },
        extraRunArgs: ['--cap-drop=ALL'],
        processRunner: mock.fn,
      });
      const sandbox = new Sandbox({
        driver,
        scratchBaseDir: join(dir, 'scratch'),
        extraReadRoots: [extraRead],
      });
      expect(sandbox.mechanism).toBe('docker');
      expect(sandbox.confined).toBe(true);
      expect(driver.capabilities).toEqual({
        loopback: true,
        forwardHostPorts: false,
        loopbackListeners: false,
      });
      expect(sandbox.capabilities).toEqual(driver.capabilities);
      expect(driver.nodeExecutable).toBe('node');

      // Offline execution
      const res = await sandbox.exec({
        command: 'node',
        args: ['-e', 'console.log("hi")'],
        cwd: workDir,
        network: { mode: 'none' },
        writableRoots: [workDir],
        env: { FOO: 'bar', SECRET_TOKEN: 'shh' },
      });

      expect(res.exitCode).toBe(0);
      expect(res.stdout).toBe('from-container\n');

      const runCall = mock.calls.find((c) => c.args?.[0] === 'run');
      expect(runCall).toBeDefined();
      const args = runCall!.args!;
      expect(args).toContain('--name');
      expect(args[args.indexOf('--network') + 1]).toBe('none');
      expect(args[args.indexOf('--memory') + 1]).toBe('512m');
      expect(args[args.indexOf('--pids-limit') + 1]).toBe('128');
      expect(args[args.indexOf('--cpu-shares') + 1]).toBe('512');
      expect(args[args.indexOf('--ulimit') + 1]).toBe('nofile=1024:2048');
      expect(args).toContain('--cap-drop=ALL');
      expect(args).toContain(`${workDir}:${workDir}:rw`);
      expect(args).toContain(`${join(workDir, '.git')}:${join(workDir, '.git')}:ro`);
      expect(args).toContain(`${extraRead}:${extraRead}:ro`);
      // Credentials are forwarded via `-e KEY` + child env, never `-e KEY=VALUE` in argv
      expect(args).toContain('SECRET_TOKEN');
      expect(args.some((a) => a.includes('shh'))).toBe(false);
      expect(runCall!.env['SECRET_TOKEN']).toBe('shh');
      expect(runCall!.env['FOO']).toBe('bar');
      expect(args.slice(-4)).toEqual(['node:26-slim', 'node', '-e', 'console.log("hi")']);

      // Online execution maps to `--network bridge` and mounts nested strictDenyWriteRoots as :ro
      const nestedRes = await driver.exec({
        request: { command: 'node', args: ['-v'], cwd: workDir, network: { mode: 'online' }, readableRoots: [extraRead] },
        cwd: workDir,
        targetCommand: 'node',
        targetArgs: ['-v'],
        readRoots: [],
        explicitReadRoots: [],
        writableDirs: [workDir],
        requestedWritable: [workDir],
        readOnlyPaths: [],
        strictDenyWriteRoots: [nestedSecret],
        defaultDenyParentRoots: [],
        env: { A: '1' },
        extraPath: [],
        invocationDir: '',
        scratchDir: '',
        homeDir: '',
        allowedLoopbackPorts: [],
        allowLocalLoopback: false,
        listeners: [],
      });
      expect(nestedRes.exitCode).toBe(0);
      const onlineArgs = mock.calls.at(-1)!.args!;
      expect(onlineArgs[onlineArgs.indexOf('--network') + 1]).toBe('bridge');
      expect(onlineArgs).toContain(`${nestedSecret}:${nestedSecret}:ro`);
      expect(onlineArgs).toContain(`${extraRead}:${extraRead}:ro`);

      // Loopback mode maps to `--network none` (isolated container loopback, no external network)
      const loopbackArgs = driver.buildRunArgs({
        request: { command: 'node', args: ['-v'], cwd: workDir, network: { mode: 'loopback' } },
        cwd: workDir,
        targetCommand: 'node',
        targetArgs: ['-v'],
        readRoots: [],
        explicitReadRoots: [],
        writableDirs: [workDir],
        requestedWritable: [workDir],
        readOnlyPaths: [],
        strictDenyWriteRoots: [],
        defaultDenyParentRoots: [],
        env: {},
        extraPath: [],
        invocationDir: '',
        scratchDir: '',
        homeDir: '',
        allowedLoopbackPorts: [],
        allowLocalLoopback: false,
        listeners: [],
      });
      expect(loopbackArgs[loopbackArgs.indexOf('--network') + 1]).toBe('none');
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  it('uses container nodeExecutable during Sandbox.verify(), rejects listeners, and cleans up timed-out or cancelled containers', async () => {
    const dir = await realpath(await mkdtemp(join(tmpdir(), 'cadre-docker-verify-')));
    try {
      const seenRunCommands: string[] = [];
      let probeStep = 0;
      let rmAttempts = 0;
      const mock = mockRunner((req) => {
        if (req.args?.[0] === 'info') return { exitCode: 0, stdout: '27.1.0' };
        if (req.args?.[0] === 'rm') {
          rmAttempts += 1;
          if (rmAttempts === 1) {
            return { exitCode: 1, stderr: 'Error response from daemon: removal of container is already in progress' };
          }
          if (rmAttempts === 2) {
            return { exitCode: 1, stderr: 'Error response from daemon: No such container' };
          }
          return { exitCode: 0 };
        }
        if (req.args?.[0] === 'run') {
          const imgIdx = req.args.indexOf('node:26-slim');
          const cmd = req.args[imgIdx + 1]!;
          seenRunCommands.push(cmd);
          probeStep += 1;
          if (probeStep === 1) return { exitCode: 0 };
          if (probeStep === 2) return { exitCode: 1, stderr: 'EROFS' };
          if (probeStep === 3) return { exitCode: 42 };
          if (probeStep === 4) return { exitCode: 124, timedOut: true, timeoutAxis: 'total' };
          return { exitCode: 130, cancelled: true };
        }
        return { exitCode: 0 };
      });

      const driver = new DockerSandboxDriver({ image: 'node:26-slim', processRunner: mock.fn });
      const sandbox = new Sandbox({ driver, scratchBaseDir: join(dir, 'scratch') });

      const verified = await sandbox.verify();
      expect(verified.ok).toBe(true);
      expect(verified.capabilities).toEqual({
        loopback: true,
        forwardHostPorts: false,
        loopbackListeners: false,
      });
      expect(seenRunCommands.slice(0, 3)).toEqual(['node', 'node', 'node']);

      // Loopback listener handoff and host port forwarding are rejected cleanly
      await expect(
        sandbox.exec({
          command: 'node',
          args: ['-v'],
          cwd: dir,
          network: { mode: 'none', listeners: [{ name: 'rpc' }] },
          writableRoots: [dir],
        }),
      ).rejects.toThrow(SandboxUnavailableError);

      await expect(
        sandbox.exec({
          command: 'node',
          args: ['-v'],
          cwd: dir,
          network: { mode: 'loopback', forwardHostPorts: [8020] },
          writableRoots: [dir],
        }),
      ).rejects.toThrow(SandboxUnavailableError);

      // Timed-out container invokes `docker rm -f <containerName>`
      const timedOut = await sandbox.exec({
        command: 'node',
        args: ['-e', 'setTimeout(()=>{},10000)'],
        cwd: dir,
        network: { mode: 'none' },
        writableRoots: [dir],
        timeout: { totalMs: 50 },
      });
      expect(timedOut.timedOut).toBe(true);
      const timedRun = mock.calls.filter((c) => c.args?.[0] === 'run').at(-1)!;
      const timedName = timedRun.args![timedRun.args!.indexOf('--name') + 1]!;
      expect(mock.calls.some((c) => c.args?.[0] === 'rm' && c.args?.[2] === timedName)).toBe(true);

      // Cancelled container ALSO invokes `docker rm -f <containerName>`
      const cancelled = await sandbox.exec({
        command: 'node',
        args: ['-e', 'setTimeout(()=>{},10000)'],
        cwd: dir,
        network: { mode: 'none' },
        writableRoots: [dir],
      });
      expect(cancelled.cancelled).toBe(true);
      const cancelRun = mock.calls.filter((c) => c.args?.[0] === 'run').at(-1)!;
      const cancelName = cancelRun.args![cancelRun.args!.indexOf('--name') + 1]!;
      expect(mock.calls.some((c) => c.args?.[0] === 'rm' && c.args?.[2] === cancelName)).toBe(true);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
});
