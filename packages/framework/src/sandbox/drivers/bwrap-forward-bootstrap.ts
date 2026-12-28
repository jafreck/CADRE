/**
 * Standalone in-sandbox bootstrap entrypoint for Linux `bwrap` host port
 * forwarding.
 *
 * Mounted read-only into `bwrap` and executed directly by Node.js with zero
 * non-builtin imports so the confined process never needs access to the host
 * framework tree. Binds each forwarded port on `127.0.0.1` inside the isolated
 * network namespace, bridges TCP connections over the read-only mounted host
 * Unix domain sockets, and spawns the target command.
 *
 * Usage:
 *   node bwrap-forward-bootstrap.{js,ts} <socketDir> <portsCsv> -- <cmd> [...args]
 *
 * @module sandbox/drivers/bwrap-forward-bootstrap
 */

import { spawn } from 'node:child_process';
import { realpathSync } from 'node:fs';
import { connect, createServer, type Server, type Socket } from 'node:net';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

export interface HostPortForwardBootstrapArgs {
  readonly socketDir: string;
  readonly ports: readonly number[];
  readonly targetCommand: string;
  readonly targetArgs: readonly string[];
}

export interface LocalTcpBridgeSet {
  readonly boundPorts: Readonly<Record<number, number>>;
  close(): void;
}

export function parseHostPortForwardBootstrapArgs(
  argv: readonly string[],
): HostPortForwardBootstrapArgs {
  const [socketDir, portsCsv, sep, targetCommand, ...targetArgs] = argv;
  if (!socketDir || !portsCsv || sep !== '--' || !targetCommand) {
    throw new Error(
      'Invalid bwrap forward bootstrap arguments (expected: <socketDir> <portsCsv> -- <cmd> [...args])',
    );
  }
  const ports = portsCsv.split(',').map((raw) => {
    const parsed = Number(raw);
    if (!Number.isInteger(parsed) || parsed < 1 || parsed > 65535) {
      throw new Error(`Invalid forwarded port: ${raw}`);
    }
    return parsed;
  });
  return { socketDir, ports, targetCommand, targetArgs };
}

export function wireHalfOpenBridge(
  client: Socket,
  upstream: Socket,
  activeSockets: Set<Socket>,
): void {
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
}

export async function startLocalTcpBridges(
  socketDir: string,
  ports: readonly number[],
  options?: { readonly ephemeralListen?: boolean },
): Promise<LocalTcpBridgeSet> {
  const servers: Server[] = [];
  const activeSockets = new Set<Socket>();
  const boundPorts: Record<number, number> = {};
  let shuttingDown = false;

  const close = (): void => {
    if (shuttingDown) return;
    shuttingDown = true;
    for (const srv of servers) {
      if (srv.listening) srv.close();
    }
    for (const sock of activeSockets) sock.destroy();
    activeSockets.clear();
  };

  try {
    for (const port of ports) {
      const sockPath = join(socketDir, `p${port}.sock`);
      const srv = createServer({ allowHalfOpen: true }, (client) => {
        if (shuttingDown) {
          client.destroy();
          return;
        }
        const upstream = connect({ path: sockPath, allowHalfOpen: true });
        wireHalfOpenBridge(client, upstream, activeSockets);
      });
      await new Promise<void>((resolve, reject) => {
        srv.once('error', reject);
        srv.listen(options?.ephemeralListen ? 0 : port, '127.0.0.1', () => {
          srv.off('error', reject);
          srv.on('error', () => undefined);
          resolve();
        });
      });
      const address = srv.address();
      if (address === null || typeof address === 'string') {
        throw new Error(`Forwarded TCP listener for port ${port} has no TCP address`);
      }
      boundPorts[port] = address.port;
      servers.push(srv);
    }
  } catch (err) {
    close();
    throw err;
  }

  return { boundPorts, close };
}

async function runCli(argv: readonly string[]): Promise<void> {
  let bridges: LocalTcpBridgeSet | undefined;
  try {
    const { socketDir, ports, targetCommand, targetArgs } = parseHostPortForwardBootstrapArgs(argv);
    bridges = await startLocalTcpBridges(socketDir, ports);

    const child = spawn(targetCommand, [...targetArgs], {
      cwd: process.cwd(),
      env: process.env,
      stdio: 'inherit',
    });

    for (const sig of ['SIGTERM', 'SIGINT'] as const) {
      process.on(sig, () => {
        try {
          child.kill(sig);
        } catch {
          // Child may already have exited
        }
      });
    }

    child.on('error', (err) => {
      bridges?.close();
      process.stderr.write(`${err.message}\n`);
      process.exit(127);
    });
    child.on('exit', (code, signal) => {
      bridges?.close();
      if (signal) {
        process.kill(process.pid, signal);
      } else {
        process.exit(code ?? 1);
      }
    });
  } catch (err) {
    bridges?.close();
    const message = err instanceof Error ? err.message : String(err);
    process.stderr.write(`${message}\n`);
    process.exit(125);
  }
}

function isMainModule(): boolean {
  const entry = process.argv[1];
  if (!entry) return false;
  try {
    return realpathSync(entry) === realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return false;
  }
}

if (isMainModule()) {
  void runCli(process.argv.slice(2));
}
