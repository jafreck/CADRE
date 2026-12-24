import { EventEmitter } from 'node:events';
import { PassThrough } from 'node:stream';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { spawn } from 'node:child_process';
import { DockerProvider } from '../docker-provider.js';

vi.mock('node:child_process', () => ({
  spawn: vi.fn(),
}));

function makeFakeChild(exitCode: number | null, stdout = '', stderr = '', error?: Error) {
  const child = new EventEmitter() as EventEmitter & {
    stdin: PassThrough;
    stdout: PassThrough;
    stderr: PassThrough;
    kill: ReturnType<typeof vi.fn>;
  };
  child.stdin = new PassThrough();
  child.stdout = new PassThrough();
  child.stderr = new PassThrough();
  child.kill = vi.fn();

  queueMicrotask(() => {
    if (error) {
      child.emit('error', error);
      return;
    }
    if (stdout) child.stdout.write(stdout);
    if (stderr) child.stderr.write(stderr);
    child.stdout.end();
    child.stderr.end();
    child.emit('close', exitCode);
  });

  return child;
}

describe('DockerProvider default streaming runner', () => {
  const spawnMock = spawn as unknown as ReturnType<typeof vi.fn>;

  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('uses spawn("docker", args) and returns session id on success', async () => {
    spawnMock.mockReturnValue(makeFakeChild(0, 'container-from-spawn\n'));

    const provider = new DockerProvider({ image: 'ubuntu:22.04' });
    const session = await provider.createSession({});

    expect(session.sessionId).toBe('container-from-spawn');
    expect(spawn).toHaveBeenCalledWith(
      'docker',
      expect.arrayContaining(['run', '-d', '--init', 'ubuntu:22.04', 'sleep', 'infinity']),
      expect.objectContaining({ stdio: ['pipe', 'pipe', 'pipe'] }),
    );
  });

  it('streams stdout/stderr chunks and forwards stdin when executing commands', async () => {
    spawnMock
      .mockImplementationOnce(() => makeFakeChild(0, 'cid-1\n'))
      .mockImplementationOnce(() => makeFakeChild(0, 'chunk-out', 'chunk-err'));

    const provider = new DockerProvider({ image: 'ubuntu:22.04' });
    const session = await provider.createSession({});

    const chunks: Array<[string, string]> = [];
    const res = await session.exec('cat', [], {
      stdin: 'input-data',
      onData: (chunk, stream) => chunks.push([stream, chunk]),
    });

    expect(res.exitCode).toBe(0);
    expect(res.stdout).toBe('chunk-out');
    expect(res.stderr).toBe('chunk-err');
    expect(chunks).toEqual([
      ['stdout', 'chunk-out'],
      ['stderr', 'chunk-err'],
    ]);
    expect(spawnMock.mock.calls[1][1]).toEqual(['exec', '-i', 'cid-1', 'cat']);
  });

  it('surfaces non-zero exit codes as container startup errors', async () => {
    spawnMock.mockReturnValue(makeFakeChild(137, '', 'killed'));

    const provider = new DockerProvider({ image: 'ubuntu:22.04' });
    await expect(provider.createSession({})).rejects.toThrow('Failed to start Docker container: killed');
  });

  it('surfaces spawn errors as container startup errors', async () => {
    spawnMock.mockReturnValue(makeFakeChild(null, '', '', new Error('docker missing')));

    const provider = new DockerProvider({ image: 'ubuntu:22.04' });
    await expect(provider.createSession({})).rejects.toThrow('Failed to start Docker container: docker missing');
  });
});
