import { describe, expect, it } from 'vitest';
import { Sandbox, SandboxUnavailableError, type ProcessRunRequest, type SandboxExecResult } from '@cadre-dev/framework/sandbox';
import { DockerSandboxDriver } from '@cadre-dev/sandbox-docker';
import { mkdtemp, rm } from 'node:fs/promises';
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

  it('plugs directly into Sandbox coordinator with mounts, resources, and network policy', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'cadre-docker-test-'));
    try {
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
      });
      expect(sandbox.mechanism).toBe('docker');
      expect(sandbox.confined).toBe(true);

      const res = await sandbox.exec({
        command: 'node',
        args: ['-e', 'console.log("hi")'],
        cwd: dir,
        network: { mode: 'none' },
        writableRoots: [dir],
        env: { FOO: 'bar' },
      });

      expect(res.exitCode).toBe(0);
      expect(res.stdout).toBe('from-container\n');

      const runCall = mock.calls.find((c) => c.args?.[0] === 'run');
      expect(runCall).toBeDefined();
      const args = runCall!.args!;
      expect(args).toContain('--network');
      expect(args[args.indexOf('--network') + 1]).toBe('none');
      expect(args).toContain('--memory');
      expect(args[args.indexOf('--memory') + 1]).toBe('512m');
      expect(args).toContain('--pids-limit');
      expect(args[args.indexOf('--pids-limit') + 1]).toBe('128');
      expect(args).toContain(`${dir}:${dir}:rw`);
      expect(args).toContain('FOO=bar');
      expect(args.slice(-4)).toEqual(['node:26-slim', 'node', '-e', 'console.log("hi")']);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
});
