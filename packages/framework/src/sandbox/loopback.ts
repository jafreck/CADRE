/**
 * Cross-platform loopback listener handoff for confined subprocesses.
 *
 * @module sandbox/loopback
 */

import { spawnSync } from 'node:child_process';
import { chmod, mkdir, mkdtemp, realpath, rm } from 'node:fs/promises';
import { connect, createServer, type Server, type Socket } from 'node:net';
import { tmpdir } from 'node:os';
import { isAbsolute, join } from 'node:path';
import {
  SandboxPolicyError,
  SandboxUnavailableError,
  type LoopbackListener,
} from './types.js';

export const LOOPBACK_LISTENER_PORTS_ENV = 'CADRE_LOOPBACK_PORTS';

const MAX_UNIX_SOCKET_PATH_BYTES = process.platform === 'darwin' ? 103 : 107;

function hostPortForwardSocketName(port: number): string {
  return `p${port}.sock`;
}

async function createShortSocketDir(): Promise<string> {
  const rawCandidates = [
    ...(process.platform === 'linux' && process.env['XDG_RUNTIME_DIR'] && isAbsolute(process.env['XDG_RUNTIME_DIR'])
      ? [process.env['XDG_RUNTIME_DIR']]
      : []),
    tmpdir(),
    '/tmp',
  ];
  const seen = new Set<string>();
  for (const candidate of rawCandidates) {
    let realBase: string;
    try {
      realBase = await realpath(candidate);
    } catch {
      continue;
    }
    if (seen.has(realBase)) continue;
    seen.add(realBase);
    const worstCase = join(realBase, 'cf-XXXXXX', hostPortForwardSocketName(65535));
    if (Buffer.byteLength(worstCase, 'utf8') > MAX_UNIX_SOCKET_PATH_BYTES) {
      continue;
    }
    try {
      const dir = await mkdtemp(join(realBase, 'cf-'));
      await chmod(dir, 0o700);
      return dir;
    } catch {
      continue;
    }
  }
  throw new SandboxUnavailableError(
    `Unable to allocate a Unix socket directory within the ${MAX_UNIX_SOCKET_PATH_BYTES}-byte sun_path limit`,
  );
}

export interface HostPortForwarderSet extends AsyncDisposable {
  readonly socketDir: string;
  readonly ports: readonly number[];
  readonly socketPaths: Readonly<Record<number, string>>;
  close(): Promise<void>;
}

export interface LoopbackListenerHandle extends Disposable {
  readonly name: string;
  readonly port: number;
  readonly fd: number;
  close(): void;
}

export interface LoopbackListenerSet extends Disposable {
  readonly listeners: readonly LoopbackListenerHandle[];
  readonly ports: readonly number[];
  readonly environment: Readonly<Record<string, string>>;
  close(): void;
}

interface InternalLoopbackListener {
  readonly handle: LoopbackListenerHandle;
  readonly server: Server;
}

function listenerFileDescriptor(server: Server): number {
  const handle: unknown = Reflect.get(server, '_handle');
  if (typeof handle !== 'object' || handle === null || !('fd' in handle)) {
    throw new Error('Loopback listener has no file descriptor');
  }
  const fd = Reflect.get(handle, 'fd');
  if (typeof fd !== 'number' || !Number.isInteger(fd) || fd < 0) {
    throw new Error('Loopback listener has an invalid file descriptor');
  }
  return fd;
}

function setListenerBlocking(server: Server): boolean {
  const handle: unknown = Reflect.get(server, '_handle');
  if (typeof handle !== 'object' || handle === null) return false;
  const setBlocking: unknown = Reflect.get(handle, 'setBlocking');
  if (typeof setBlocking !== 'function') return false;
  return (setBlocking as (blocking: boolean) => number).call(handle, true) === 0;
}

function clearNonBlockOnListeners(listeners: readonly InternalLoopbackListener[]): void {
  if (listeners.length === 0) return;
  const allCleared = listeners.every(({ server }) => setListenerBlocking(server));
  if (allCleared || process.platform === 'win32') return;
  const fds = listeners.map(({ handle }) => handle.fd);
  spawnSync(
    'python3',
    [
      '-c',
      'import fcntl,os,sys\nfor i in range(int(sys.argv[1])):\n fd=3+i; fcntl.fcntl(fd,fcntl.F_SETFL,fcntl.fcntl(fd,fcntl.F_GETFL)&~os.O_NONBLOCK)',
      String(fds.length),
    ],
    { stdio: ['ignore', 'ignore', 'ignore', ...fds] },
  );
}

export function validateForwardHostPorts(
  ports: readonly number[] | undefined,
): readonly number[] {
  if (!ports || ports.length === 0) return [];
  const unique: number[] = [];
  const seen = new Set<number>();
  for (const port of ports) {
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      throw new SandboxPolicyError(`Invalid forwardHostPorts entry: ${String(port)}`);
    }
    if (!seen.has(port)) {
      seen.add(port);
      unique.push(port);
    }
  }
  return unique;
}

export async function openHostPortForwarders(
  ports: readonly number[],
  socketDir?: string,
): Promise<HostPortForwarderSet> {
  if (process.platform === 'win32') {
    throw new SandboxUnavailableError(
      'Host port forwarding over Unix sockets is only supported on POSIX platforms',
    );
  }
  const validated = validateForwardHostPorts(ports);
  const ownedSocketDir = socketDir === undefined;
  const resolvedSocketDir = socketDir ?? (await createShortSocketDir());

  if (!ownedSocketDir) {
    for (const port of validated) {
      const sockPath = join(resolvedSocketDir, hostPortForwardSocketName(port));
      if (Buffer.byteLength(sockPath, 'utf8') > MAX_UNIX_SOCKET_PATH_BYTES) {
        throw new SandboxPolicyError(
          `Unix socket path exceeds ${MAX_UNIX_SOCKET_PATH_BYTES}-byte platform limit: ${sockPath}`,
        );
      }
    }
    await mkdir(resolvedSocketDir, { recursive: true, mode: 0o700 });
  }

  const servers: Server[] = [];
  const socketPaths: Record<number, string> = {};
  const unlinkPaths: string[] = [];
  const activeSockets = new Set<Socket>();
  let closed = false;

  const close = async (): Promise<void> => {
    if (closed) return;
    closed = true;
    const closePromises = servers
      .filter((srv) => srv.listening)
      .map((srv) => new Promise<void>((resolve) => srv.close(() => resolve())));
    for (const sock of activeSockets) sock.destroy();
    activeSockets.clear();
    await Promise.all(closePromises);
    if (ownedSocketDir) {
      await rm(resolvedSocketDir, { recursive: true, force: true }).catch(() => undefined);
    } else {
      for (const p of unlinkPaths) {
        await rm(p, { force: true }).catch(() => undefined);
      }
    }
  };

  try {
    for (const port of validated) {
      const sockPath = join(resolvedSocketDir, hostPortForwardSocketName(port));
      const server = createServer({ allowHalfOpen: true }, (client) => {
        if (closed) {
          client.destroy();
          return;
        }
        const upstream = connect({ host: '127.0.0.1', port, allowHalfOpen: true });
        activeSockets.add(client);
        activeSockets.add(upstream);
        const destroyBoth = (): void => {
          activeSockets.delete(client);
          activeSockets.delete(upstream);
          if (!client.destroyed) client.destroy();
          if (!upstream.destroyed) upstream.destroy();
        };
        client.on('error', destroyBoth);
        upstream.on('error', destroyBoth);
        client.on('close', (hadError) => {
          activeSockets.delete(client);
          if (hadError) {
            if (!upstream.destroyed) upstream.destroy();
          } else if (!upstream.writableEnded && !upstream.destroyed) {
            upstream.end();
          }
        });
        upstream.on('close', (hadError) => {
          activeSockets.delete(upstream);
          if (hadError) {
            if (!client.destroyed) client.destroy();
          } else if (!client.writableEnded && !client.destroyed) {
            client.end();
          }
        });
        client.pipe(upstream);
        upstream.pipe(client);
      });

      await new Promise<void>((resolve, reject) => {
        server.once('error', reject);
        server.listen(sockPath, () => {
          server.off('error', reject);
          server.on('error', () => undefined);
          resolve();
        });
      });
      await chmod(sockPath, 0o600).catch(() => undefined);
      unlinkPaths.push(sockPath);
      servers.push(server);
      socketPaths[port] = sockPath;
    }
  } catch (error) {
    await close();
    throw error;
  }

  return {
    socketDir: resolvedSocketDir,
    ports: validated,
    socketPaths,
    close,
    [Symbol.asyncDispose]: close,
  };
}

export function buildLinuxHostPortForwardBootstrap(
  socketDir: string,
  ports: readonly number[],
  targetCmd: string,
  targetArgs: readonly string[],
): string {
  const dir = JSON.stringify(socketDir);
  const portList = JSON.stringify(ports);
  const cmd = JSON.stringify(targetCmd);
  const args = JSON.stringify(targetArgs);
  return [
    `const net = require('node:net');`,
    `const path = require('node:path');`,
    `const cp = require('node:child_process');`,
    `const socketDir = ${dir};`,
    `const ports = ${portList};`,
    `(async () => {`,
    `  const servers = [];`,
    `  const sockets = new Set();`,
    `  let shuttingDown = false;`,
    `  const shutdown = () => {`,
    `    if (shuttingDown) return;`,
    `    shuttingDown = true;`,
    `    for (const srv of servers) { if (srv.listening) srv.close(); }`,
    `    for (const s of sockets) s.destroy();`,
    `    sockets.clear();`,
    `  };`,
    `  try {`,
    `    for (const port of ports) {`,
    `      const sockPath = path.join(socketDir, 'p' + port + '.sock');`,
    `      const srv = net.createServer({ allowHalfOpen: true }, (client) => {`,
    `        if (shuttingDown) { client.destroy(); return; }`,
    `        sockets.add(client);`,
    `        const upstream = net.connect({ path: sockPath, allowHalfOpen: true });`,
    `        sockets.add(upstream);`,
    `        const destroyBoth = () => {`,
    `          sockets.delete(client); sockets.delete(upstream);`,
    `          if (!client.destroyed) client.destroy();`,
    `          if (!upstream.destroyed) upstream.destroy();`,
    `        };`,
    `        client.on('error', destroyBoth);`,
    `        upstream.on('error', destroyBoth);`,
    `        client.on('close', (hadError) => {`,
    `          sockets.delete(client);`,
    `          if (hadError) { if (!upstream.destroyed) upstream.destroy(); }`,
    `          else if (!upstream.writableEnded && !upstream.destroyed) upstream.end();`,
    `        });`,
    `        upstream.on('close', (hadError) => {`,
    `          sockets.delete(upstream);`,
    `          if (hadError) { if (!client.destroyed) client.destroy(); }`,
    `          else if (!client.writableEnded && !client.destroyed) client.end();`,
    `        });`,
    `        client.pipe(upstream);`,
    `        upstream.pipe(client);`,
    `      });`,
    `      await new Promise((res, rej) => {`,
    `        srv.once('error', rej);`,
    `        srv.listen(port, '127.0.0.1', () => { srv.off('error', rej); srv.on('error', () => {}); res(); });`,
    `      });`,
    `      servers.push(srv);`,
    `    }`,
    `    const child = cp.spawn(${cmd}, ${args}, {`,
    `      cwd: process.cwd(),`,
    `      env: process.env,`,
    `      stdio: 'inherit',`,
    `    });`,
    `    for (const sig of ['SIGTERM', 'SIGINT']) {`,
    `      process.on(sig, () => { try { child.kill(sig); } catch {} });`,
    `    }`,
    `    child.on('error', (err) => { shutdown(); process.stderr.write(String(err.message) + '\\n'); process.exit(127); });`,
    `    child.on('exit', (code, signal) => {`,
    `      shutdown();`,
    `      if (signal) process.kill(process.pid, signal);`,
    `      else process.exit(code == null ? 1 : code);`,
    `    });`,
    `  } catch (err) {`,
    `    shutdown();`,
    `    process.stderr.write(String(err && err.message || err) + '\\n');`,
    `    process.exit(125);`,
    `  }`,
    `})();`,
  ].join('\n');
}

export function validateLoopbackListeners(requests: readonly LoopbackListener[]): void {
  if (requests.length === 0) return;
  if (process.platform !== 'darwin' && process.platform !== 'linux' && process.platform !== 'win32') {
    throw new SandboxUnavailableError(
      `Loopback listener handoff is not supported on platform ${process.platform}`,
    );
  }
  const names = new Set<string>();
  for (const request of requests) {
    if (!/^[A-Za-z][A-Za-z0-9_.-]{0,63}$/.test(request.name)) {
      throw new SandboxPolicyError(`Invalid loopback listener name: ${request.name}`);
    }
    if (names.has(request.name)) {
      throw new SandboxPolicyError(`Duplicate loopback listener name: ${request.name}`);
    }
    if (request.host !== undefined && request.host !== '127.0.0.1') {
      throw new SandboxPolicyError(`Unsupported loopback listener host: ${request.host}`);
    }
    names.add(request.name);
  }
}

export function buildLinuxLoopbackBootstrap(
  listeners: readonly LoopbackListener[],
  targetCmd: string,
  targetArgs: readonly string[],
): string {
  const names = JSON.stringify(listeners.map(({ name }) => name));
  const cmd = JSON.stringify(targetCmd);
  const args = JSON.stringify(targetArgs);
  return [
    `const net = require('node:net');`,
    `const cp = require('node:child_process');`,
    `const names = ${names};`,
    `(async () => {`,
    `  const servers = [];`,
    `  const ports = {};`,
    `  try {`,
    `    for (const name of names) {`,
    `      const srv = net.createServer();`,
    `      await new Promise((res, rej) => { srv.once('error', rej); srv.listen(0, '127.0.0.1', res); });`,
    `      servers.push(srv);`,
    `      ports[name] = srv.address().port;`,
    `    }`,
    `    const fds = servers.map(s => s._handle.fd);`,
    `    const cleared = servers.every(s => typeof s._handle?.setBlocking === 'function' && s._handle.setBlocking(true) === 0);`,
    `    if (!cleared) {`,
    `      cp.spawnSync('python3', ['-c', 'import fcntl,os,sys\\nfor i in range(int(sys.argv[1])):\\n fd=3+i; fcntl.fcntl(fd,fcntl.F_SETFL,fcntl.fcntl(fd,fcntl.F_GETFL)&~os.O_NONBLOCK)', String(names.length)], { stdio: ['ignore', 'ignore', 'ignore', ...fds] });`,
    `    }`,
    `    const env = Object.assign({}, process.env, {`,
    `      LISTEN_FDS: String(names.length),`,
    `      LISTEN_FDNAMES: names.join(':'),`,
    `      ${LOOPBACK_LISTENER_PORTS_ENV}: JSON.stringify(ports),`,
    `    });`,
    `    const child = cp.spawn(${cmd}, ${args}, {`,
    `      cwd: process.cwd(),`,
    `      env,`,
    `      stdio: ['inherit', 'inherit', 'inherit', ...fds],`,
    `    });`,
    `    for (const srv of servers) srv.close();`,
    `    for (const sig of ['SIGTERM', 'SIGINT']) {`,
    `      process.on(sig, () => { try { child.kill(sig); } catch {} });`,
    `    }`,
    `    child.on('error', err => { process.stderr.write(String(err.message) + '\\n'); process.exit(127); });`,
    `    child.on('exit', (code, signal) => {`,
    `      if (signal) process.kill(process.pid, signal);`,
    `      else process.exit(code == null ? 1 : code);`,
    `    });`,
    `  } catch (err) {`,
    `    for (const srv of servers) { if (srv.listening) srv.close(); }`,
    `    process.stderr.write(String(err && err.message || err) + '\\n');`,
    `    process.exit(125);`,
    `  }`,
    `})();`,
  ].join('\n');
}

export async function openLoopbackListeners(
  requests: readonly LoopbackListener[],
): Promise<LoopbackListenerSet> {
  const internal: InternalLoopbackListener[] = [];
  const closeAll = (): void => {
    for (const { handle } of internal) {
      handle.close();
    }
  };
  try {
    for (const request of requests) {
      const server = createServer();
      await new Promise<void>((resolve, reject) => {
        const failed = (error: Error): void => reject(error);
        server.once('error', failed);
        server.listen(0, '127.0.0.1', () => {
          server.off('error', failed);
          resolve();
        });
      });
      let port: number;
      let fd: number;
      try {
        const address = server.address();
        if (address === null || typeof address === 'string') {
          throw new Error(`Loopback listener ${request.name} has no TCP address`);
        }
        port = address.port;
        fd = listenerFileDescriptor(server);
      } catch (err) {
        if (server.listening) server.close();
        throw err;
      }
      const close = (): void => {
        if (server.listening) server.close();
      };
      internal.push({
        server,
        handle: {
          name: request.name,
          port,
          fd,
          close,
          [Symbol.dispose]: close,
        },
      });
    }
  } catch (error) {
    closeAll();
    throw error;
  }
  clearNonBlockOnListeners(internal);
  const listeners = internal.map(({ handle }) => handle);
  const ports = listeners.map(({ port }) => port);
  return {
    listeners,
    ports,
    environment: listeners.length === 0
      ? {}
      : {
          LISTEN_FDS: String(listeners.length),
          LISTEN_FDNAMES: listeners.map(({ name }) => name).join(':'),
          [LOOPBACK_LISTENER_PORTS_ENV]: JSON.stringify(
            Object.fromEntries(listeners.map(({ name, port }) => [name, port])),
          ),
        },
    close: closeAll,
    [Symbol.dispose]: closeAll,
  };
}
