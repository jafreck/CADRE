import { spawnSync } from 'node:child_process';
import { createServer, type Server } from 'node:net';
import {
  SandboxPolicyError,
  SandboxUnavailableError,
  type SandboxLoopbackListener,
} from './types.js';

export const LOOPBACK_LISTENER_PORTS_ENV = 'CADRE_LOOPBACK_PORTS';

export interface ActiveLoopbackListener {
  readonly name: string;
  readonly port: number;
  readonly fd: number;
  readonly server: Server;
}

export interface PreparedLoopbackListeners {
  readonly listeners: readonly ActiveLoopbackListener[];
  readonly environment: Readonly<Record<string, string>>;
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

function clearNonBlockOnListeners(listeners: readonly ActiveLoopbackListener[]): void {
  if (listeners.length === 0) return;
  const allCleared = listeners.every(({ server }) => setListenerBlocking(server));
  if (allCleared || process.platform === 'win32') return;
  const fds = listeners.map(({ fd }) => fd);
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

export function validateLoopbackListeners(
  requests: readonly { readonly name: string; readonly host?: '127.0.0.1' }[],
): void {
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

/**
 * Build an inline Node.js bootstrap executed inside Linux bubblewrap's isolated
 * network namespace so loopback listeners are bound inside that namespace and
 * inherited as `LISTEN_FDS` (`fd = 3..N`) with `LISTEN_FDNAMES` and
 * `CADRE_LOOPBACK_PORTS` matching macOS semantics.
 */
export function buildLinuxLoopbackBootstrap(
  listeners: readonly SandboxLoopbackListener[],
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
  requests: readonly { readonly name: string }[],
): Promise<PreparedLoopbackListeners> {
  const listeners: ActiveLoopbackListener[] = [];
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
      const address = server.address();
      if (address === null || typeof address === 'string') {
        throw new Error(`Loopback listener ${request.name} has no TCP address`);
      }
      listeners.push({
        name: request.name,
        port: address.port,
        fd: listenerFileDescriptor(server),
        server,
      });
    }
  } catch (error) {
    closeLoopbackListeners(listeners);
    throw error;
  }
  clearNonBlockOnListeners(listeners);
  return {
    listeners,
    environment: listeners.length === 0
      ? {}
      : {
          LISTEN_FDS: String(listeners.length),
          LISTEN_FDNAMES: listeners.map(({ name }) => name).join(':'),
          [LOOPBACK_LISTENER_PORTS_ENV]: JSON.stringify(
            Object.fromEntries(listeners.map(({ name, port }) => [name, port])),
          ),
        },
  };
}

export function closeLoopbackListeners(listeners: readonly ActiveLoopbackListener[]): void {
  for (const { server } of listeners) {
    if (server.listening) server.close();
  }
}
