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
  it('verifies Docker daemon availability via docker info', async () => {
    const healthy = mockRunner(() => ({ exitCode: 0, stdout: '27.1.0\n' }));
    const driver = new DockerSandboxDriver({ image: 'node:26-slim', processRunner: healthy.fn });
    await expect(driver.checkAvailable()).resolves.toBeUndefined();
    expect(healthy.calls[0]?.args).toEqual(['info', '--format', '{{.ServerVersion}}']);

    const unhealthy = mockRunner(() => ({ exitCode: 1, stderr: 'Cannot connect to Docker daemon' }));
    const badDriver = new DockerSandboxDriver({ image: 'node:26-slim', processRunner: unhealthy.fn });
    await expect(badDriver.checkAvailable()).rejects.toThrow(SandboxUnavailableError);
  });

  it('plugs into Sandbox with mounts, nested RO overlays, safe env forwarding, and resources', async () => {
    const dir = await realpath(await mkdtemp(join(tmpdir(), 'cadre-docker-test-')));
    try {
      const workDir = join(dir, 'work');
      const extraRead = join(dir, 'extra-read');
      const secretFile = join(workDir, '.secret');
      await mkdir(workDir, { recursive: true });
      await mkdir(extraRead, { recursive: true });
      await writeFile(secretFile, 'top-secret');

      const mock = mockRunner((req) => {
        if (req.args?.[0] === 'info') return { exitCode: 0, stdout: '27.1.0' };
        return { exitCode: 0, stdout: 'from-container\n' };
      });
      const driver = new DockerSandboxDriver({
        image: 'node:26-slim',
        resources: { memoryMb: 512, pidsLimit: 128, cpuShares: 512 },
        processRunner: mock.fn,
      });
      const sandbox = new Sandbox({
        driver,
        scratchBaseDir: join(dir, 'scratch'),
        extraReadRoots: [extraRead],
      });
      expect(sandbox.mechanism).toBe('docker');
      expect(sandbox.confined).toBe(true);
      expect(driver.nodeExecutable).toBe('node');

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
      expect(args).toContain('--network');
      expect(args[args.indexOf('--network') + 1]).toBe('none');
      expect(args).toContain('--memory');
      expect(args[args.indexOf('--memory') + 1]).toBe('512m');
      expect(args).toContain('--pids-limit');
      expect(args[args.indexOf('--pids-limit') + 1]).toBe('128');
      expect(args).toContain(`${workDir}:${workDir}:rw`);
      expect(args).toContain(`${extraRead}:${extraRead}:ro`);
      // Credentials are forwarded via `-e KEY` + child env, never `-e KEY=VALUE` in argv
      expect(args).toContain('SECRET_TOKEN');
      expect(args.some((a) => a.includes('shh'))).toBe(false);
      expect(runCall!.env['SECRET_TOKEN']).toBe('shh');
      expect(runCall!.env['FOO']).toBe('bar');
      expect(args.slice(-4)).toEqual(['node:26-slim', 'node', '-e', 'console.log("hi")']);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  it('uses container nodeExecutable during Sandbox.verify(), rejects listeners, and cleans up timed-out containers', async () => {
    const dir = await realpath(await mkdtemp(join(tmpdir(), 'cadre-docker-verify-')));
    try {
      const seenRunCommands: string[] = [];
      let probeStep = 0;
      const mock = mockRunner((req) => {
        if (req.args?.[0] === 'info') return { exitCode: 0, stdout: '27.1.0' };
        if (req.args?.[0] === 'rm') return { exitCode: 0 };
        if (req.args?.[0] === 'run') {
          const imgIdx = req.args.indexOf('node:26-slim');
          const cmd = req.args[imgIdx + 1]!;
          seenRunCommands.push(cmd);
          probeStep += 1;
          if (probeStep === 1) return { exitCode: 0 };
          if (probeStep === 2) return { exitCode: 1, stderr: 'EROFS' };
          if (probeStep === 3) return { exitCode: 42 };
          return { exitCode: 124, timedOut: true, timeoutAxis: 'total' };
        }
        return { exitCode: 0 };
      });

      const driver = new DockerSandboxDriver({ image: 'node:26-slim', processRunner: mock.fn });
      const sandbox = new Sandbox({ driver, scratchBaseDir: join(dir, 'scratch') });

      const verified = await sandbox.verify();
      expect(verified.ok).toBe(true);
      // Verify probes executed `node` inside container rather than host `process.execPath`
      expect(seenRunCommands.slice(0, 3)).toEqual(['node', 'node', 'node']);

      // Loopback listener handoff is rejected cleanly
      await expect(
        sandbox.exec({
          command: 'node',
          args: ['-v'],
          cwd: dir,
          network: { mode: 'none', listeners: [{ name: 'rpc' }] },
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
      const runCall = mock.calls.filter((c) => c.args?.[0] === 'run').at(-1)!;
      const containerName = runCall.args![runCall.args!.indexOf('--name') + 1]!;
      const rmCall = mock.calls.find((c) => c.args?.[0] === 'rm');
      expect(rmCall?.args).toEqual(['rm', '-f', containerName]);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
});
