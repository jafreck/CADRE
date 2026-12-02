import { describe, it, expect } from 'vitest';
import { spawnProcess } from '../../../src/runtime/commands/exec.js';

describe('spawnProcess', () => {
  it('streams stdout and stderr chunks via onData while preserving buffered output', async () => {
    const events: Array<{ chunk: string; stream: 'stdout' | 'stderr' }> = [];
    const { promise } = spawnProcess(
      process.execPath,
      ['-e', 'process.stdout.write("out-1"); process.stderr.write("err-1");'],
      {
        onData: (chunk, stream) => events.push({ chunk, stream }),
      },
    );

    const res = await promise;
    expect(res.exitCode).toBe(0);
    expect(res.stdout).toBe('out-1');
    expect(res.stderr).toBe('err-1');
    expect(events.filter((e) => e.stream === 'stdout').map((e) => e.chunk).join('')).toBe('out-1');
    expect(events.filter((e) => e.stream === 'stderr').map((e) => e.chunk).join('')).toBe('err-1');
  });

  it('caps buffered output when maxBuffer is set', async () => {
    const { promise } = spawnProcess(
      process.execPath,
      ['-e', 'process.stdout.write("a".repeat(2000));'],
      { maxBuffer: 128 },
    );

    const res = await promise;
    expect(res.exitCode).toBe(0);
    expect(Buffer.byteLength(res.stdout, 'utf-8')).toBe(128);
  });

  it('terminates child process when AbortSignal aborts', async () => {
    const controller = new AbortController();
    const { promise } = spawnProcess(
      process.execPath,
      ['-e', 'setTimeout(() => {}, 30000);'],
      { signal: controller.signal },
    );

    setTimeout(() => controller.abort(), 30);
    const res = await promise;
    expect(res.exitCode).not.toBe(0);
  });
});
