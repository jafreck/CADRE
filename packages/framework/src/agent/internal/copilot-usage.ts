/**
 * Internal Copilot CLI usage-receipt security isolation & call-usage deduplication.
 *
 * @module agent/internal/copilot-usage
 */

import { constants, type BigIntStats } from 'node:fs';
import { chmod, lstat, mkdir, mkdtemp, open, readdir, realpath, rename, rmdir, unlink } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { isRecord } from '../../internal/guards.js';
import {
  accumulate,
  hasCounters,
  maximum,
  normalizedCounts,
  readCounters,
  type Evidence,
} from './usage.js';

export interface CopilotUsageReceipt {
  readonly path: string;
  readonly writableRoot: string;
  read(): Promise<string | undefined>;
}

const MAX_RECEIPT_BYTES = 1024 * 1024;
const FILE_NAME = 'usage.json';

function sameInode(a: BigIntStats, b: BigIntStats): boolean {
  return a.dev === b.dev && a.ino === b.ino;
}

async function claimEntry(source: string, claimed: string, reparenting: boolean): Promise<void> {
  try {
    await rename(source, claimed);
  } catch (error) {
    if (!reparenting || (error as NodeJS.ErrnoException).code !== 'EACCES' || !(await lstat(source)).isDirectory()) {
      throw error;
    }
    if (process.platform === 'linux') {
      const linuxOPath = 0o10000000;
      const dir = await open(source, linuxOPath | constants.O_DIRECTORY | constants.O_NOFOLLOW);
      try {
        await chmod(`/proc/self/fd/${dir.fd}`, 0o700);
      } finally {
        await dir.close();
      }
    } else if (process.platform === 'darwin') {
      await chmod(source, 0o700);
    } else {
      throw error;
    }
    await rename(source, claimed);
  }
}

async function removeReceiptDir(hostDir: string): Promise<void> {
  let next = 0;
  async function empty(dir: string): Promise<void> {
    for (const name of await readdir(dir)) {
      const claimed = join(hostDir, `cleanup-${next++}`);
      await claimEntry(join(dir, name), claimed, dir !== hostDir);
      if ((await lstat(claimed)).isDirectory()) {
        await chmod(claimed, 0o700);
        await empty(claimed);
        await rmdir(claimed);
      } else {
        await unlink(claimed);
      }
    }
  }
  await empty(hostDir);
  await rmdir(hostDir);
}

async function collectReceipt(
  hostDir: string,
  writableRoot: string,
  pinnedRoot: BigIntStats,
): Promise<string | undefined> {
  const sealed = join(hostDir, 'sealed');
  const receipt = join(hostDir, FILE_NAME);
  try {
    await rename(writableRoot, sealed);
    if (!sameInode(await lstat(sealed, { bigint: true }), pinnedRoot)) return undefined;
    await rename(join(sealed, FILE_NAME), receipt);
    const entry = await lstat(receipt, { bigint: true });
    if (
      !entry.isFile() || entry.dev !== pinnedRoot.dev || entry.uid !== pinnedRoot.uid
      || entry.nlink !== 1n || entry.size <= 0n || entry.size > MAX_RECEIPT_BYTES
    ) {
      return undefined;
    }

    const file = await open(receipt, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    try {
      const before = await file.stat({ bigint: true });
      if (!sameInode(before, entry) || before.nlink !== 1n || before.size !== entry.size) return undefined;
      const data = Buffer.alloc(Number(before.size));
      let offset = 0;
      while (offset < data.length) {
        const { bytesRead } = await file.read(data, offset, data.length - offset, offset);
        if (bytesRead === 0) return undefined;
        offset += bytesRead;
      }
      const after = await file.stat({ bigint: true });
      return after.nlink === 1n && before.ctimeNs === after.ctimeNs && before.size === after.size
        ? data.toString('utf8')
        : undefined;
    } finally {
      await file.close();
    }
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code === 'ENOENT' || code === 'ELOOP' || code === 'ENOTDIR') return undefined;
    throw error;
  }
}

export async function withCopilotUsageReceipt<T>(
  run: (file: CopilotUsageReceipt) => Promise<T>,
  baseDir: string = tmpdir(),
): Promise<T> {
  const hostDir = await mkdtemp(join(await realpath(baseDir), 'cadre-copilot-'));
  try {
    const writableRoot = join(hostDir, 'output');
    await mkdir(writableRoot, { mode: 0o700 });
    const directory = await open(writableRoot, constants.O_RDONLY | constants.O_DIRECTORY | constants.O_NOFOLLOW);
    let active = true;
    let captured: Promise<string | undefined> | undefined;
    try {
      const pinnedRoot = await directory.stat({ bigint: true });
      const path = join(writableRoot, FILE_NAME);
      await (await open(path, 'wx', 0o600)).close();
      return await run({
        path,
        writableRoot,
        read: () => (active ? (captured ??= collectReceipt(hostDir, writableRoot, pinnedRoot)) : Promise.resolve(undefined)),
      });
    } finally {
      active = false;
      try {
        await captured;
      } finally {
        await directory.close();
      }
    }
  } finally {
    await removeReceiptDir(hostDir);
  }
}

interface Call {
  model: string;
  counters: Evidence;
}
interface IdentifiedCall extends Call {
  aliases: Set<string>;
  covered?: boolean;
}
interface Observation extends Call {
  alias?: string;
}

export function callAliases(data: Record<string, unknown>): string[] {
  const aliases: string[] = [];
  const alias = (kind: string, value: unknown): void => {
    if (typeof value === 'string' && value) aliases.push(`${kind}:${value}`);
  };
  alias('api', data['model_call_id'] ?? data['apiCallId']);
  alias('req', data['request_id'] ?? data['requestId']);
  alias('req', data['github_request_id']);
  if (isRecord(data['accounting'])) {
    const { sourceSessionId, usageId } = data['accounting'];
    if (typeof sourceSessionId === 'string' && typeof usageId === 'string') {
      alias('accounting', JSON.stringify([sourceSessionId, usageId]));
    }
  }
  return aliases;
}

export class CopilotCallUsage {
  private readonly aliases = new Map<string, IdentifiedCall>();
  private readonly calls = new Set<IdentifiedCall>();
  private readonly snapshots = new Map<string, Evidence>();
  private readonly conversations = new Map<string, Call>();
  private readonly messages = new Map<string, Observation>();
  private readonly usageEvents = new Map<string, Observation>();
  private nextUsage = 0;

  observe(
    data: Record<string, unknown>,
    modelHint?: string,
    kind?: 'message' | 'usage' | 'identity' | 'covered',
    eventId?: string,
    conversation?: string,
  ): void {
    const model = (typeof data['model'] === 'string' && data['model']) || modelHint || 'unknown';
    const counters = kind === 'identity' || kind === 'covered' ? {} : readCounters(data);
    const aliases = callAliases(data);

    const record = (observations: Map<string, Observation>, key: string, value: Evidence): void => {
      const previous = observations.get(key);
      observations.set(key, {
        model: model === 'unknown' ? previous?.model ?? model : model,
        counters: maximum(previous?.counters ?? {}, value),
        alias: aliases[0] ?? previous?.alias,
      });
    };
    if (kind === 'message' && typeof data['messageId'] === 'string' && counters.output !== undefined) {
      record(this.messages, data['messageId'], { output: counters.output });
    }
    if (kind === 'usage' && hasCounters(counters)) {
      record(
        this.usageEvents,
        eventId ? `event:${eventId}` : aliases[0] ?? `anonymous:${++this.nextUsage}`,
        counters,
      );
    }
    if (!aliases.length) {
      if (hasCounters(counters)) {
        if (conversation) {
          const key = JSON.stringify([conversation, model]);
          this.conversations.set(key, {
            model,
            counters: maximum(this.conversations.get(key)?.counters ?? {}, counters),
          });
        } else {
          this.snapshots.set(model, maximum(this.snapshots.get(model) ?? {}, counters));
        }
      }
      return;
    }

    let call: IdentifiedCall | undefined;
    for (const id of aliases) {
      const previous = this.aliases.get(id);
      if (!previous || previous === call) continue;
      if (!call) {
        call = previous;
      } else {
        call.counters = maximum(call.counters, previous.counters);
        call.covered ||= previous.covered;
        if (call.model === 'unknown') call.model = previous.model;
        this.calls.delete(previous);
        for (const oldId of previous.aliases) {
          this.aliases.set(oldId, call);
          call.aliases.add(oldId);
        }
      }
    }
    if (!call && !hasCounters(counters) && aliases.length < 2 && kind !== 'covered') return;
    call ??= { model, counters: {}, aliases: new Set() };
    if (call.model === 'unknown') call.model = model;
    if (kind === 'covered') call.covered = true;
    call.counters = maximum(call.counters, counters);
    this.calls.add(call);
    for (const id of aliases) {
      call.aliases.add(id);
      this.aliases.set(id, call);
    }
  }

  totals(): { models: Map<string, Evidence>; aggregate: Evidence } {
    const sums = (calls: Iterable<Call>): Map<string, Evidence> => {
      const totals = new Map<string, Evidence>();
      for (const { model, counters } of calls) {
        if (!hasCounters(counters)) continue;
        const total = totals.get(model) ?? {};
        const row = normalizedCounts(counters);
        accumulate(total, { ...row, reasoning: counters.reasoning, suspect: counters.suspect });
        totals.set(model, total);
      }
      return totals;
    };
    const models = new Map<string, Evidence>();
    let aggregate: Evidence = {};
    const grouped = (observations: Map<string, Observation>): Iterable<Call> => {
      const byCall = new Map<IdentifiedCall | string, Call>();
      for (const [id, obs] of observations) {
        const call = obs.alias ? this.aliases.get(obs.alias) : undefined;
        if (call?.covered) continue;
        const key = call || id;
        byCall.set(key, {
          model: call?.model || obs.model,
          counters: maximum(byCall.get(key)?.counters ?? {}, obs.counters),
        });
      }
      return byCall.values();
    };
    for (const source of [
      sums([...this.calls].filter((call) => !call.covered)),
      sums(grouped(this.messages)),
      sums(grouped(this.usageEvents)),
      sums(this.conversations.values()),
      this.snapshots,
    ]) {
      const total: Evidence = {};
      for (const [model, counters] of source) {
        if (model !== 'unknown') models.set(model, maximum(models.get(model) ?? {}, counters));
        accumulate(total, counters);
      }
      aggregate = maximum(aggregate, total);
    }
    const named: Evidence = {};
    for (const row of models.values()) accumulate(named, row);
    return { models, aggregate: maximum(aggregate, named) };
  }
}
