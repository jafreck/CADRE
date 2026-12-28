/**
 * Host-side Unix domain socket forwarders for Linux `bwrap` isolated loopback
 * port forwarding.
 *
 * Allocates a short private (`0o700`) runtime directory independent of
 * `scratchBaseDir` to stay well under Linux's 108-byte `sockaddr_un.sun_path`
 * limit, listens on one Unix socket per declared port, and bridges accepted
 * connections to `127.0.0.1:<port>` on the host.
 *
 * @module sandbox/drivers/bwrap-forward
 */

import { existsSync } from 'node:fs';
import { chmod, mkdir, mkdtemp, realpath, rm } from 'node:fs/promises';
import { connect, createServer, type Server, type Socket } from 'node:net';
import { tmpdir } from 'node:os';
import { isAbsolute, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { validateForwardHostPorts } from '../loopback.js';
import { SandboxPolicyError, SandboxUnavailableError } from '../types.js';
import { wireHalfOpenBridge } from './bwrap-forward-bootstrap.js';

const MAX_UNIX_SOCKET_PATH_BYTES = process.platform === 'darwin' ? 103 : 107;

export interface HostPortForwarderSet extends AsyncDisposable {
  readonly socketDir: string;
  readonly ports: readonly number[];
  readonly socketPaths: Readonly<Record<number, string>>;
  close(): Promise<void>;
}

function hostPortForwardSocketName(port: number): string {
  return `p${port}.sock`;
}

export function resolveBwrapForwardBootstrapPath(moduleUrl: string = import.meta.url): string {
  const preferredExt = moduleUrl.endsWith('.ts') ? '.ts' : '.js';
  const fallbackExt = preferredExt === '.ts' ? '.js' : '.ts';
  const preferred = fileURLToPath(new URL(`./bwrap-forward-bootstrap${preferredExt}`, moduleUrl));
  if (existsSync(preferred)) return preferred;
  return fileURLToPath(new URL(`./bwrap-forward-bootstrap${fallbackExt}`, moduleUrl));
}

export function buildBwrapForwardBootstrapArgs(
  bootstrapPath: string,
  socketDir: string,
  ports: readonly number[],
  targetCommand: string,
  targetArgs: readonly string[],
): string[] {
  return [bootstrapPath, socketDir, ports.join(','), '--', targetCommand, ...targetArgs];
}

async function createShortSocketDir(): Promise<string> {
  const rawCandidates = [
    ...(process.platform === 'linux'
      && process.env['XDG_RUNTIME_DIR']
      && isAbsolute(process.env['XDG_RUNTIME_DIR'])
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
        wireHalfOpenBridge(client, upstream, activeSockets);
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
