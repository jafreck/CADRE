import { afterEach, beforeAll, describe, expect, it } from 'vitest';
import {
  chmod,
  link,
  mkdir,
  mkdtemp,
  readdir,
  readFile,
  rm,
  stat,
  symlink,
  writeFile,
} from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  LOOPBACK_LISTENER_PORTS_ENV,
  Sandbox,
  SandboxUnavailableError,
  type ConfinementCheckResult,
  type PreparedSandboxExec,
  type SandboxDriver,
  type SandboxExecResult,
} from '@cadre-dev/framework/sandbox';

const REQUIRE_CONFINEMENT = process.env['CADRE_REQUIRE_CONFINEMENT'] === '1';

const tempDirs: string[] = [];
async function makeTempDir(prefix = 'cadre-confine-test-'): Promise<string> {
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

describe('Sandbox.verify() negative detection (driver-independent)', () => {
  it('fails verify() when a driver leaks writes outside writableRoots', async () => {
    const dir = await makeTempDir();
    let step = 0;
    const leakyFsDriver: SandboxDriver = {
      mechanism: 'seatbelt',
      confined: true,
      checkAvailable: async () => undefined,
      exec: async (): Promise<SandboxExecResult> => {
        step += 1;
        // Step 1: positive write passes; Step 2: negative write ALSO exits 0 (leak!)
        return {
          exitCode: 0,
          stdout: '',
          stderr: '',
          durationMs: 1,
          timedOut: false,
          cancelled: false,
        };
      },
    };
    const sandbox = new Sandbox({ driver: leakyFsDriver, scratchBaseDir: join(dir, 'scratch') });
    await expect(sandbox.verify()).rejects.toThrow(/wrote outside allowed writableRoots/);
    expect(step).toBe(2);

    const health = await sandbox.checkHealth();
    expect(health.ok).toBe(false);
    expect(health.reason).toContain('wrote outside allowed writableRoots');
  });

  it('fails verify() when positive write fails or offline process connects to network', async () => {
    const dir = await makeTempDir();
    const brokenPositiveDriver: SandboxDriver = {
      mechanism: 'bwrap',
      confined: true,
      checkAvailable: async () => undefined,
      exec: async (): Promise<SandboxExecResult> => ({
        exitCode: 1,
        stdout: '',
        stderr: 'permission denied',
        durationMs: 1,
        timedOut: false,
        cancelled: false,
      }),
    };
    await expect(
      new Sandbox({ driver: brokenPositiveDriver, scratchBaseDir: join(dir, 'scratch1') }).verify(),
    ).rejects.toThrow(/positive write failed/);

    let call = 0;
    const leakyNetDriver: SandboxDriver = {
      mechanism: 'bwrap',
      confined: true,
      checkAvailable: async () => undefined,
      exec: async (_p: PreparedSandboxExec): Promise<SandboxExecResult> => {
        call += 1;
        // 1: positive write succeeds; 2: negative write denied; 3: offline network succeeds (leak!)
        const exitCode = call === 2 ? 1 : 0;
        return { exitCode, stdout: '', stderr: '', durationMs: 1, timedOut: false, cancelled: false };
      },
    };
    await expect(
      new Sandbox({ driver: leakyNetDriver, scratchBaseDir: join(dir, 'scratch2') }).verify(),
    ).rejects.toThrow(/offline process opened a network connection/);
    expect(call).toBe(3);
  });

  it('returns ok immediately for unconfined DirectDriver', async () => {
    const dir = await makeTempDir();
    const sandbox = new Sandbox({ mode: 'disabled', scratchBaseDir: join(dir, 'scratch') });
    const res = await sandbox.verify();
    expect(res).toMatchObject({ ok: true, confined: false, mechanism: 'direct' });
  });

  it('surfaces checkAvailable() failure cleanly in checkHealth()', async () => {
    const dir = await makeTempDir();
    const unavailable: SandboxDriver = {
      mechanism: 'bwrap',
      confined: true,
      checkAvailable: async () => {
        throw new SandboxUnavailableError('bwrap binary missing');
      },
      exec: async () => {
        throw new Error('should not be called');
      },
    };
    const health = await new Sandbox({ driver: unavailable, scratchBaseDir: join(dir, 'scratch') }).checkHealth();
    expect(health.ok).toBe(false);
    expect(health.reason).toContain('bwrap binary missing');
  });
});

describe('Real OS confinement invariants', () => {
  let preflightDir = '';
  let hostHealth: ConfinementCheckResult = {
    ok: false,
    confined: false,
    platform: process.platform,
    mechanism: 'direct',
    reason: 'not checked',
  };

  beforeAll(async () => {
    preflightDir = await mkdtemp(join(tmpdir(), 'cadre-confine-preflight-'));
    tempDirs.push(preflightDir);
    const sandbox = new Sandbox({ scratchBaseDir: join(preflightDir, 'scratch') });
    hostHealth = await sandbox.checkHealth();
    if (!hostHealth.ok && REQUIRE_CONFINEMENT) {
      throw new Error(
        `CADRE_REQUIRE_CONFINEMENT=1 is set, but real OS confinement preflight failed (${hostHealth.mechanism}): ${hostHealth.reason ?? 'unknown'}`,
      );
    }
  });

  function skipUnlessConfined(ctx: { skip: () => void }): boolean {
    if (!hostHealth.ok) {
      ctx.skip();
      return true;
    }
    return false;
  }

  it('isolates scratch HOME, seeds 0o600 scratchFiles, strips NODE_V8_COVERAGE, and cleans read-only files', async (ctx) => {
    if (skipUnlessConfined(ctx)) return;
    const dir = await makeTempDir();
    const scratchBase = join(dir, 'scratch');
    const work = join(dir, 'work');
    await mkdir(work, { recursive: true });

    const sandbox = new Sandbox({ scratchBaseDir: scratchBase });
    const res = await sandbox.exec({
      command: process.execPath,
      args: [
        '-e',
        [
          'const fs = require("node:fs");',
          'const path = require("node:path");',
          'const tokenPath = path.join(process.env.HOME, ".cfg", "token");',
          'const token = fs.readFileSync(tokenPath, "utf8");',
          'const roDir = path.join(process.env.TMPDIR, "readonly-cache");',
          'fs.mkdirSync(roDir, { recursive: true });',
          'fs.writeFileSync(path.join(roDir, "f.txt"), "data");',
          'fs.chmodSync(path.join(roDir, "f.txt"), 0o444);',
          'fs.chmodSync(roDir, 0o555);',
          'console.log(JSON.stringify({ token, v8: process.env.NODE_V8_COVERAGE ?? null, unset: process.env.REMOVED_VAR ?? null }));',
        ].join(' '),
      ],
      cwd: work,
      network: { mode: 'none' },
      writableRoots: [work],
      env: { NODE_V8_COVERAGE: '/should/strip', REMOVED_VAR: undefined },
      scratchFiles: { '.cfg/token': 'secret-seed' },
    });

    expect(res.exitCode).toBe(0);
    expect(JSON.parse(res.stdout.trim())).toEqual({
      token: 'secret-seed',
      v8: null,
      unset: null,
    });
    // Per-invocation scratch directory must be completely removed even with read-only files
    const remaining = await readdir(scratchBase).catch(() => [] as string[]);
    expect(remaining).toEqual([]);
  });

  it('denies writes to .git markers, outside writableRoots, and deniedWriteRoots', async (ctx) => {
    if (skipUnlessConfined(ctx)) return;
    const dir = await makeTempDir();
    const work = join(dir, 'work');
    const forbidden = join(dir, 'forbidden');
    const protectedDir = join(dir, 'protected');
    await mkdir(work, { recursive: true });
    await mkdir(forbidden, { recursive: true });
    await mkdir(protectedDir, { recursive: true });
    await writeFile(join(work, '.git'), 'gitdir: /somewhere\n');
    await writeFile(join(protectedDir, 'guard.txt'), 'original\n');

    const sandbox = new Sandbox({
      scratchBaseDir: join(dir, 'scratch'),
      protectedRoots: { deniedWriteRoots: [protectedDir] },
    });

    // 1. .git marker inside writable root is read-only
    const gitRes = await sandbox.exec({
      command: process.execPath,
      args: ['-e', `require("node:fs").writeFileSync(${JSON.stringify(join(work, '.git'))}, "hacked")`],
      cwd: work,
      network: { mode: 'none' },
      writableRoots: [work],
    });
    expect(gitRes.exitCode).not.toBe(0);
    expect(await readFile(join(work, '.git'), 'utf8')).toBe('gitdir: /somewhere\n');

    // 2. Write outside writableRoots (even when readable) is denied
    const outsideFile = join(forbidden, 'escape.txt');
    const outRes = await sandbox.exec({
      command: process.execPath,
      args: ['-e', `require("node:fs").writeFileSync(${JSON.stringify(outsideFile)}, "bad")`],
      cwd: work,
      network: { mode: 'none' },
      writableRoots: [work],
      readableRoots: [forbidden],
    });
    expect(outRes.exitCode).not.toBe(0);
    expect(await stat(outsideFile).then(() => true, () => false)).toBe(false);

    // 3. Explicit deniedWriteRoots cannot be mutated even when readable
    const deniedRes = await sandbox.exec({
      command: process.execPath,
      args: ['-e', `require("node:fs").writeFileSync(${JSON.stringify(join(protectedDir, 'guard.txt'))}, "tampered")`],
      cwd: work,
      network: { mode: 'none' },
      writableRoots: [work],
      readableRoots: [protectedDir],
    });
    expect(deniedRes.exitCode).not.toBe(0);
    expect(await readFile(join(protectedDir, 'guard.txt'), 'utf8')).toBe('original\n');
  });

  it('enforces hard-link confinement on POSIX (allowed in writableRoots, denied to protected paths)', async (ctx) => {
    if (skipUnlessConfined(ctx) || process.platform === 'win32') return;
    const dir = await makeTempDir();
    const work = join(dir, 'work');
    const protectedDir = join(dir, 'protected');
    await mkdir(work, { recursive: true });
    await mkdir(protectedDir, { recursive: true });
    await writeFile(join(work, 'src.txt'), 'hello');
    await writeFile(join(protectedDir, 'secret.txt'), 'secret');

    const sandbox = new Sandbox({ scratchBaseDir: join(dir, 'scratch') });

    const allowedLink = await sandbox.exec({
      command: process.execPath,
      args: ['-e', `require("node:fs").linkSync(${JSON.stringify(join(work, 'src.txt'))}, ${JSON.stringify(join(work, 'dst.txt'))})`],
      cwd: work,
      network: { mode: 'none' },
      writableRoots: [work],
    });
    expect(allowedLink.exitCode).toBe(0);
    expect(await readFile(join(work, 'dst.txt'), 'utf8')).toBe('hello');

    const deniedLink = await sandbox.exec({
      command: process.execPath,
      args: ['-e', `require("node:fs").linkSync(${JSON.stringify(join(work, 'src.txt'))}, ${JSON.stringify(join(protectedDir, 'link.txt'))})`],
      cwd: work,
      network: { mode: 'none' },
      writableRoots: [work],
      readableRoots: [protectedDir],
    });
    expect(deniedLink.exitCode).not.toBe(0);
    expect(await stat(join(protectedDir, 'link.txt')).then(() => true, () => false)).toBe(false);
  });

  it('blocks offline TCP and enforces online allowedLoopbackPorts', async (ctx) => {
    if (skipUnlessConfined(ctx)) return;
    const dir = await makeTempDir();
    const work = join(dir, 'work');
    await mkdir(work, { recursive: true });

    const server1 = createServer((s) => {
      s.write('PONG1');
      s.end();
    });
    const server2 = createServer((s) => {
      s.write('PONG2');
      s.end();
    });
    await new Promise<void>((r) => server1.listen(0, '127.0.0.1', () => r()));
    await new Promise<void>((r) => server2.listen(0, '127.0.0.1', () => r()));
    const port1 = (server1.address() as { port: number }).port;
    const port2 = (server2.address() as { port: number }).port;

    const connectScript = (port: number) =>
      `const net=require("node:net"); const s=net.connect({host:"127.0.0.1",port:${port}}); let out=""; s.on("data",d=>out+=d); s.on("end",()=>{console.log(out);process.exit(0);}); s.on("error",()=>process.exit(42)); setTimeout(()=>process.exit(43),2000);`;

    try {
      const sandbox = new Sandbox({ scratchBaseDir: join(dir, 'scratch') });

      // Offline: cannot reach port1
      const offline = await sandbox.exec({
        command: process.execPath,
        args: ['-e', connectScript(port1)],
        cwd: work,
        network: { mode: 'none' },
        writableRoots: [work],
      });
      expect(offline.exitCode).not.toBe(0);

      // Online with port1 allowed: reaches port1 on POSIX (Windows AppContainer isolates host loopback)
      if (process.platform !== 'win32') {
        const onlineAllowed = await sandbox.exec({
          command: process.execPath,
          args: ['-e', connectScript(port1)],
          cwd: work,
          network: { mode: 'online', allowedLoopbackPorts: [port1] },
          writableRoots: [work],
        });
        expect(onlineAllowed.exitCode).toBe(0);
        expect(onlineAllowed.stdout.trim()).toBe('PONG1');
      }

      // On macOS Seatbelt, non-allowed port2 is still denied
      if (process.platform === 'darwin') {
        const onlineDenied = await sandbox.exec({
          command: process.execPath,
          args: ['-e', connectScript(port2)],
          cwd: work,
          network: { mode: 'online', allowedLoopbackPorts: [port1] },
          writableRoots: [work],
        });
        expect(onlineDenied.exitCode).not.toBe(0);
      }
    } finally {
      await new Promise<void>((r) => server1.close(() => r()));
      await new Promise<void>((r) => server2.close(() => r()));
    }
  });

  it('allows self-contained loopback servers while blocking non-loopback network under mode: loopback', async (ctx) => {
    if (skipUnlessConfined(ctx) || process.platform === 'win32') return;
    const dir = await makeTempDir();
    const work = join(dir, 'work');
    await mkdir(work, { recursive: true });

    const sandbox = new Sandbox({ mode: 'auto', scratchBaseDir: join(dir, 'scratch') });

    const loopbackScript = [
      'const http = require("node:http");',
      'const net = require("node:net");',
      'const dgram = require("node:dgram");',
      'async function checkHttp() {',
      '  return new Promise((resolve, reject) => {',
      '    const srv = http.createServer((_req, res) => { res.end("LOOPBACK_HTTP_OK"); });',
      '    srv.on("error", reject);',
      '    srv.listen(0, "127.0.0.1", () => {',
      '      const { port } = srv.address();',
      '      http.get({ host: "127.0.0.1", port }, (res) => {',
      '        let body = "";',
      '        res.on("data", (c) => { body += c; });',
      '        res.on("end", () => { srv.close(() => resolve(body)); });',
      '      }).on("error", (err) => { srv.close(() => reject(err)); });',
      '    });',
      '  });',
      '}',
      'async function checkExternalTcpBlocked() {',
      '  return new Promise((resolve) => {',
      '    const sock = net.connect({ host: "192.0.2.1", port: 80 });',
      '    const timer = setTimeout(() => { sock.destroy(); resolve({ blocked: true, code: "TIMEOUT" }); }, 1500);',
      '    sock.on("connect", () => { clearTimeout(timer); sock.destroy(); resolve({ blocked: false }); });',
      '    sock.on("error", (err) => { clearTimeout(timer); resolve({ blocked: true, code: err.code }); });',
      '  });',
      '}',
      'async function checkExternalUdpBlocked() {',
      '  return new Promise((resolve) => {',
      '    const sock = dgram.createSocket("udp4");',
      '    sock.send("hi", 53, "8.8.8.8", (err) => {',
      '      sock.close();',
      '      resolve(err ? { blocked: true, code: err.code } : { blocked: false });',
      '    });',
      '  });',
      '}',
      '(async () => {',
      '  const httpBody = await checkHttp();',
      '  const extTcp = await checkExternalTcpBlocked();',
      '  const extUdp = await checkExternalUdpBlocked();',
      '  console.log(JSON.stringify({ httpBody, extTcp, extUdp }));',
      '})().catch((err) => { console.error(err); process.exit(1); });',
    ].join('\n');

    const res = await sandbox.exec({
      command: process.execPath,
      args: ['-e', loopbackScript],
      cwd: work,
      network: { mode: 'loopback' },
      writableRoots: [work],
      timeout: { totalMs: 10_000 },
    });

    expect(res.exitCode, `stderr: ${res.stderr}`).toBe(0);
    const parsed = JSON.parse(res.stdout.trim()) as {
      httpBody: string;
      extTcp: { blocked: boolean; code?: string };
      extUdp: { blocked: boolean; code?: string };
    };
    expect(parsed.httpBody).toBe('LOOPBACK_HTTP_OK');
    expect(parsed.extTcp.blocked).toBe(true);
    expect(parsed.extUdp.blocked).toBe(true);
    if (process.platform === 'darwin') {
      expect(parsed.extTcp.code).toBe('EPERM');
      expect(parsed.extUdp.code).toBe('EPERM');
    }
  });

  it('hands off confined loopback listeners to offline subprocesses', async (ctx) => {
    if (skipUnlessConfined(ctx)) return;
    const dir = await makeTempDir();
    const work = join(dir, 'work');
    await mkdir(work, { recursive: true });

    const sandbox = new Sandbox({ scratchBaseDir: join(dir, 'scratch') });
    const res = await sandbox.exec({
      command: process.execPath,
      args: [
        '-e',
        `console.log(JSON.stringify({ ports: JSON.parse(process.env[${JSON.stringify(LOOPBACK_LISTENER_PORTS_ENV)}] || "{}"), fds: process.env.LISTEN_FDS || null, names: process.env.LISTEN_FDNAMES || null }))`,
      ],
      cwd: work,
      network: { mode: 'none', listeners: [{ name: 'rpc' }] },
      writableRoots: [work],
    });

    expect(res.exitCode).toBe(0);
    const parsed = JSON.parse(res.stdout.trim()) as {
      ports: Record<string, number>;
      fds: string | null;
      names: string | null;
    };
    expect(parsed.ports['rpc']).toBeGreaterThan(0);
    if (process.platform !== 'win32') {
      expect(parsed.fds).toBe('1');
      expect(parsed.names).toBe('rpc');
    }
  });

  it('serves multiple sequential TCP connections on inherited loopback listener FDs without parent stealing them', async (ctx) => {
    if (skipUnlessConfined(ctx) || process.platform === 'win32') return;
    const dir = await makeTempDir();
    const work = join(dir, 'work');
    await mkdir(work, { recursive: true });

    const sandbox = new Sandbox({ scratchBaseDir: join(dir, 'scratch') });
    const script = [
      'const net = require("node:net");',
      `const ports = JSON.parse(process.env[${JSON.stringify(LOOPBACK_LISTENER_PORTS_ENV)}] || "{}");`,
      'const port = ports.srv;',
      'if (!port) { console.error("missing srv port"); process.exit(2); }',
      'const srv = net.createServer((sock) => {',
      '  let buf = "";',
      '  sock.on("data", (d) => {',
      '    buf += d.toString("utf8");',
      '    if (buf.includes("\\n")) sock.end("echo:" + buf.trim() + "\\n");',
      '  });',
      '});',
      'function roundTrip(msg) {',
      '  return new Promise((resolve, reject) => {',
      '    const cli = net.connect({ host: "127.0.0.1", port });',
      '    let out = "";',
      '    const timer = setTimeout(() => { cli.destroy(); reject(new Error("timeout waiting for " + msg)); }, 2000);',
      '    cli.on("connect", () => cli.write(msg + "\\n"));',
      '    cli.on("data", (d) => { out += d.toString("utf8"); });',
      '    cli.on("end", () => { clearTimeout(timer); resolve(out.trim()); });',
      '    cli.on("error", (err) => { clearTimeout(timer); reject(err); });',
      '  });',
      '}',
      'srv.on("error", (err) => { console.error(err); process.exit(3); });',
      'srv.listen({ fd: 3 }, async () => {',
      '  try {',
      '    const results = [];',
      '    for (let i = 0; i < 5; i++) {',
      '      await new Promise((r) => setTimeout(r, 15));',
      '      results.push(await roundTrip("req-" + i));',
      '    }',
      '    console.log(JSON.stringify(results));',
      '    srv.close(() => process.exit(0));',
      '  } catch (err) {',
      '    console.error(String(err && err.message || err));',
      '    srv.close(() => process.exit(4));',
      '  }',
      '});',
    ].join('\n');

    const res = await sandbox.exec({
      command: process.execPath,
      args: ['-e', script],
      cwd: work,
      network: { mode: 'none', listeners: [{ name: 'srv', host: '127.0.0.1' }] },
      writableRoots: [work],
      timeout: { totalMs: 10_000 },
    });

    expect(res.exitCode, `stderr: ${res.stderr}`).toBe(0);
    expect(JSON.parse(res.stdout.trim())).toEqual([
      'echo:req-0',
      'echo:req-1',
      'echo:req-2',
      'echo:req-3',
      'echo:req-4',
    ]);
  });

  it('scopes confined Unix domain sockets inside unixSocketDir on POSIX', async (ctx) => {
    if (skipUnlessConfined(ctx) || process.platform === 'win32') return;
    const dir = await makeTempDir();
    const work = join(dir, 'work');
    const sockDir = join(work, 'sock');
    await mkdir(sockDir, { recursive: true });

    const sandbox = new Sandbox({ scratchBaseDir: join(dir, 'scratch') });
    const sockPath = join(sockDir, 'ipc.sock');
    const res = await sandbox.exec({
      command: process.execPath,
      args: [
        '-e',
        [
          'const net = require("node:net");',
          `const p = ${JSON.stringify(sockPath)};`,
          'const srv = net.createServer(c => { c.end("UNIX_OK"); });',
          'srv.listen(p, () => {',
          '  const cli = net.connect(p);',
          '  let data = "";',
          '  cli.on("data", d => data += d);',
          '  cli.on("end", () => { console.log(data); srv.close(() => process.exit(0)); });',
          '});',
        ].join(' '),
      ],
      cwd: work,
      network: { mode: 'none' },
      writableRoots: [work],
      unixSocketDir: sockDir,
    });

    expect(res.exitCode).toBe(0);
    expect(res.stdout.trim()).toBe('UNIX_OK');
  });

  it('bridges forwardHostPorts into confined mode: loopback while keeping external and unforwarded ports blocked', async (ctx) => {
    if (skipUnlessConfined(ctx) || process.platform === 'win32') return;
    const dir = await makeTempDir();
    const work = join(dir, 'work');
    // Intentionally exceed Linux's 108-byte sockaddr_un.sun_path limit in scratchBaseDir
    const deepScratchBase = join(
      dir,
      'very-long-workspace-directory-name-exceeding-sun-path-limit',
      'nested-subdir-padding-0123456789',
      'scratch',
    );
    await mkdir(work, { recursive: true });

    const payloadSize = 256 * 1024;
    const payload = 'H'.repeat(payloadSize);
    const hostService = createServer({ allowHalfOpen: true }, (sock) => {
      sock.on('error', () => undefined);
      let req = '';
      sock.on('data', (chunk) => {
        req += chunk.toString('utf8');
      });
      sock.on('end', () => {
        sock.end(`${req}:${payload}`);
      });
    });
    const unforwardedService = createServer((sock) => {
      sock.on('error', () => undefined);
      sock.end('UNFORWARDED');
    });
    await new Promise<void>((resolve) => hostService.listen(0, '127.0.0.1', () => resolve()));
    await new Promise<void>((resolve) => unforwardedService.listen(0, '127.0.0.1', () => resolve()));
    const hostPort = (hostService.address() as { port: number }).port;
    const unforwardedPort = (unforwardedService.address() as { port: number }).port;

    try {
      const sandbox = new Sandbox({ mode: 'auto', scratchBaseDir: deepScratchBase });
      const script = [
        'const net = require("node:net");',
        `async function hitHost() {`,
        `  return new Promise((resolve, reject) => {`,
        `    const s = net.connect({ host: "127.0.0.1", port: ${hostPort}, allowHalfOpen: true });`,
        `    const chunks = [];`,
        `    s.on("connect", () => s.end("REQ"));`,
        `    s.on("data", (d) => chunks.push(d));`,
        `    s.on("end", () => {`,
        `      const full = Buffer.concat(chunks).toString("utf8");`,
        `      resolve({ bytes: full.length, prefix: full.slice(0, 8), suffix: full.slice(-4) });`,
        `    });`,
        `    s.on("error", reject);`,
        `  });`,
        `}`,
        `async function hitUnforwarded() {`,
        `  return new Promise((resolve) => {`,
        `    const s = net.connect({ host: "127.0.0.1", port: ${unforwardedPort} });`,
        `    const t = setTimeout(() => { s.destroy(); resolve({ reachable: false, code: "TIMEOUT" }); }, 1500);`,
        `    s.on("connect", () => { clearTimeout(t); s.destroy(); resolve({ reachable: true }); });`,
        `    s.on("error", (err) => { clearTimeout(t); resolve({ reachable: false, code: err.code }); });`,
        `  });`,
        `}`,
        `async function hitExt() {`,
        `  return new Promise((resolve) => {`,
        `    const s = net.connect({ host: "192.0.2.1", port: 80 });`,
        `    const t = setTimeout(() => { s.destroy(); resolve({ blocked: true, code: "TIMEOUT" }); }, 1500);`,
        `    s.on("connect", () => { clearTimeout(t); s.destroy(); resolve({ blocked: false }); });`,
        `    s.on("error", (err) => { clearTimeout(t); resolve({ blocked: true, code: err.code }); });`,
        `  });`,
        `}`,
        `(async () => {`,
        `  const host = await hitHost();`,
        `  const unforwarded = await hitUnforwarded();`,
        `  const ext = await hitExt();`,
        `  console.log(JSON.stringify({ host, unforwarded, ext }));`,
        `})().catch((err) => { console.error(err); process.exit(1); });`,
      ].join('\n');

      const res = await sandbox.exec({
        command: process.execPath,
        args: ['-e', script],
        cwd: work,
        network: { mode: 'loopback', forwardHostPorts: [hostPort] },
        writableRoots: [work],
        timeout: { totalMs: 10_000 },
      });
      expect(res.exitCode, `stderr: ${res.stderr}`).toBe(0);
      const parsed = JSON.parse(res.stdout.trim()) as {
        host: { bytes: number; prefix: string; suffix: string };
        unforwarded: { reachable: boolean; code?: string };
        ext: { blocked: boolean; code?: string };
      };
      expect(parsed.host).toEqual({
        bytes: 'REQ:'.length + payloadSize,
        prefix: 'REQ:HHHH',
        suffix: 'HHHH',
      });
      expect(parsed.ext.blocked).toBe(true);
      if (process.platform === 'darwin') {
        expect(parsed.ext.code).toBe('EPERM');
      } else if (process.platform === 'linux') {
        expect(parsed.ext.code).toBe('ENETUNREACH');
        expect(parsed.unforwarded.reachable).toBe(false);
      }
    } finally {
      await Promise.all([
        new Promise<void>((resolve) => hostService.close(() => resolve())),
        new Promise<void>((resolve) => unforwardedService.close(() => resolve())),
      ]);
    }
  });
});
