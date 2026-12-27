import { afterAll, describe, expect, it } from 'vitest';
import { execFile } from 'node:child_process';
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Sandbox } from '@cadre-dev/framework/sandbox';
import { DockerSandboxDriver } from '@cadre-dev/sandbox-docker';

const RUN_DOCKER_E2E = process.env['CADRE_E2E_DOCKER'] === '1';
const IMAGE = process.env['CADRE_DOCKER_TEST_IMAGE'] ?? 'node:26-slim';

function dockerExec(args: string[]): Promise<{ stdout: string; stderr: string; exitCode: number }> {
  return new Promise((resolve) => {
    execFile('docker', args, (error, stdout, stderr) => {
      resolve({ stdout, stderr, exitCode: error ? 1 : 0 });
    });
  });
}

describe.skipIf(!RUN_DOCKER_E2E)('DockerSandboxDriver real container E2E (requires Docker)', () => {
  const tempDirs: string[] = [];

  async function makeDir(prefix: string): Promise<string> {
    const dir = await realpath(await mkdtemp(join(tmpdir(), prefix)));
    tempDirs.push(dir);
    return dir;
  }

  afterAll(async () => {
    for (const dir of tempDirs) {
      await rm(dir, { recursive: true, force: true }).catch(() => undefined);
    }
  });

  it('passes checkAvailable() and Sandbox.verify() against a real Docker daemon', async () => {
    const dir = await makeDir('cadre-docker-e2e-verify-');
    const driver = new DockerSandboxDriver({ image: IMAGE });
    await expect(driver.checkAvailable()).resolves.toBeUndefined();

    const sandbox = new Sandbox({ driver, scratchBaseDir: join(dir, 'scratch') });
    const verified = await sandbox.verify();
    expect(verified).toMatchObject({ ok: true, confined: true, mechanism: 'docker' });
  }, 60_000);

  it('enforces writable mounts, .git read-only overlays, env forwarding, stdin, and resource limits', async () => {
    const dir = await makeDir('cadre-docker-e2e-io-');
    const work = join(dir, 'work');
    await mkdir(work, { recursive: true });
    await writeFile(join(work, '.git'), 'gitdir: /protected\n');

    const driver = new DockerSandboxDriver({
      image: IMAGE,
      resources: { memoryMb: 128, pidsLimit: 64 },
    });
    const sandbox = new Sandbox({ driver, scratchBaseDir: join(dir, 'scratch') });

    // Stdin + env forwarding + positive write
    const ok = await sandbox.exec({
      command: 'node',
      args: [
        '-e',
        'const fs=require("node:fs"); const inp=fs.readFileSync(0,"utf8"); fs.writeFileSync("out.txt", process.env.SECRET_KEY + ":" + inp); console.log("DONE");',
      ],
      cwd: work,
      network: { mode: 'none' },
      writableRoots: [work],
      env: { SECRET_KEY: 'topsecret' },
      stdin: 'payload',
    });
    expect(ok.exitCode).toBe(0);
    expect(ok.stdout.trim()).toBe('DONE');
    expect(await readFile(join(work, 'out.txt'), 'utf8')).toBe('topsecret:payload');

    // .git overlay is read-only
    const gitMutate = await sandbox.exec({
      command: 'node',
      args: ['-e', `require("node:fs").writeFileSync(${JSON.stringify(join(work, '.git'))}, "hacked")`],
      cwd: work,
      network: { mode: 'none' },
      writableRoots: [work],
    });
    expect(gitMutate.exitCode).not.toBe(0);
    expect(await readFile(join(work, '.git'), 'utf8')).toBe('gitdir: /protected\n');
  }, 60_000);

  it('removes timed-out containers cleanly via docker rm -f', async () => {
    const dir = await makeDir('cadre-docker-e2e-timeout-');
    const work = join(dir, 'work');
    await mkdir(work, { recursive: true });

    const driver = new DockerSandboxDriver({ image: IMAGE });
    const sandbox = new Sandbox({ driver, scratchBaseDir: join(dir, 'scratch') });

    const res = await sandbox.exec({
      command: 'node',
      args: ['-e', 'setTimeout(() => {}, 60000)'],
      cwd: work,
      network: { mode: 'none' },
      writableRoots: [work],
      timeout: { totalMs: 1_500 },
    });
    expect(res.timedOut).toBe(true);

    // No lingering cadre-sbx- containers remain
    const ps = await dockerExec(['ps', '-a', '--filter', 'name=cadre-sbx-', '--format', '{{.Names}}']);
    expect(ps.stdout.trim()).toBe('');
  }, 60_000);
});
