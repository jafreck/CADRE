import { describe, it, expect } from 'vitest';
import { ProcessTracker, isProcessGroupAlive, spawnProcess } from '../../../src/runtime/commands/exec.js';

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
    expect(res.stdoutTruncated).toBeUndefined();
    expect(res.stderrTruncated).toBeUndefined();
    expect(events.filter((e) => e.stream === 'stdout').map((e) => e.chunk).join('')).toBe('out-1');
    expect(events.filter((e) => e.stream === 'stderr').map((e) => e.chunk).join('')).toBe('err-1');
  });

  it('caps buffered output and sets stdoutTruncated when maxBuffer is exceeded', async () => {
    const { promise } = spawnProcess(
      process.execPath,
      ['-e', 'process.stdout.write("a".repeat(2000));'],
      { maxBuffer: 128 },
    );

    const res = await promise;
    expect(res.exitCode).toBe(0);
    expect(Buffer.byteLength(res.stdout, 'utf-8')).toBe(128);
    expect(res.stdoutTruncated).toBe(true);
    expect(res.stderrTruncated).toBeUndefined();
  });

  it('terminates child process and SIGTERM-ignoring grandchild when AbortSignal aborts', async () => {
    const controller = new AbortController();
    let leafPid: number | undefined;
    const { promise, process: child } = spawnProcess(
      process.execPath,
      [
        '-e',
        `const { spawn } = require('node:child_process');
         spawn(process.execPath, ['-e', 'process.on("SIGTERM", () => {}); console.log("LEAF:" + process.pid); setTimeout(() => process.exit(0), 10000);'], { stdio: ['ignore', 'inherit', 'inherit'] });
         setTimeout(() => process.exit(0), 10000);`,
      ],
      {
        signal: controller.signal,
        exitCloseGraceMs: 80,
        killGraceMs: 100,
        onData: (chunk, stream) => {
          if (stream === 'stdout') {
            const match = chunk.match(/LEAF:(\d+)/);
            if (match) {
              leafPid = Number(match[1]);
              controller.abort();
            }
          }
        },
      },
    );

    try {
      const res = await promise;
      expect(leafPid).toBeDefined();
      expect(res.exitCode).not.toBe(0);
      // Give the kernel a brief tick to reap SIGKILLed leaf
      await new Promise((r) => setTimeout(r, 50));
      let alive = true;
      try {
        process.kill(leafPid!, 0);
      } catch (err) {
        if ((err as NodeJS.ErrnoException).code === 'ESRCH') alive = false;
      }
      expect(alive).toBe(false);
    } finally {
      if (child.pid && isProcessGroupAlive(child.pid)) {
        try { process.kill(-child.pid, 'SIGKILL'); } catch { /* already dead */ }
      }
    }
  });
});

describe('ProcessTracker', () => {
  it('terminates only processes registered in its own scope and awaits exit', async () => {
    const trackerA = new ProcessTracker();
    const trackerB = new ProcessTracker();
    const a = spawnProcess(process.execPath, ['-e', 'setTimeout(() => {}, 30000);']);
    const b = spawnProcess(process.execPath, ['-e', 'setTimeout(() => {}, 30000);']);
    trackerA.track(a.process);
    trackerB.track(b.process);

    try {
      expect(trackerA.getCount()).toBe(1);
      expect(trackerB.getCount()).toBe(1);

      await trackerA.killAll(1_500);
      expect(trackerA.getCount()).toBe(0);
      expect(trackerB.getCount()).toBe(1);
    } finally {
      await trackerB.killAll(1_500).catch(() => {});
    }
  });
});
