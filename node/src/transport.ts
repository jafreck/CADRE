import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { isAbsolute } from "node:path";
import type { Chunk, Problem, Reply, Request, ResultBody, StreamLimits } from "./wire.ts";
import type { Callbacks } from "./run.ts";

export const limit = 64 * 1024;

export class RuntimeError extends Error {
  readonly problem: Problem;
  constructor(problem: Problem) {
    super(`${problem.domain}.${problem.code}: ${problem.message}`);
    this.problem = problem;
  }
}

type Pending = PromiseWithResolvers<ResultBody> & { run?: Callbacks };

export function validateLimits(bounds: StreamLimits) {
  if (!bounds || ![bounds.chunkBytes, bounds.captureBytes, bounds.logicalBytes, bounds.inFlightBytes,
      bounds.resultBytes, bounds.maxGrants, bounds.maxPending, bounds.admissionPending]
      .every(n => Number.isSafeInteger(n) && n > 0 && n <= 0xffffffff) ||
      bounds.chunkBytes > limit / 2 || bounds.logicalBytes < limit || bounds.captureBytes > limit ||
      bounds.admissionPending >= bounds.maxPending ||
      ![bounds.admissionMethods, bounds.replyMethods].every(methods =>
        Array.isArray(methods) && methods.length && methods.every(method => typeof method === "string"))) {
    throw new Error("Incompatible stream limits");
  }
  return bounds;
}

export class Transport {
  readonly child: ChildProcessWithoutNullStreams;
  readonly pending = new Map<number, Pending>();
  readonly #waiters = new Set<() => void>();
  readonly #outbox: { id: number; data: Buffer; offset: number; reply: boolean }[] = [];
  #queuedBytes = 0;
  #replyBytes = 0;
  #stall?: NodeJS.Timeout;
  readonly runs = new Map<number, Callbacks>();
  readonly draining = new Set<Callbacks>();
  readonly #transfers = new Map<number, { total: number; used: number; parts: Buffer[] }>();
  readonly exited = Promise.withResolvers<void>();
  #id = 0;
  closing?: Promise<void>;
  failure?: Error;
  limits!: StreamLimits;
  #tail = Buffer.alloc(0);

  constructor(binary: string) {
    if (!isAbsolute(binary)) throw new Error("Expected an absolute runtime path");
    const child = this.child = spawn(binary, ["serve"]);
    const fail = (error: Error) => this.fail(error);
    child.on("error", fail);
    child.stdin.on("error", fail);
    child.stdin.on("drain", () => {
      this.#write();
      this.#wake();
    });
    child.stdout.on("error", fail);
    child.stderr.on("error", fail);
    child.stderr.on("data", (chunk: Buffer) => {
      this.#tail = Buffer.from(Buffer.concat([this.#tail, chunk]).subarray(-4096));
    });
    const frame = Buffer.alloc(limit);
    const decoder = new TextDecoder("utf-8", { fatal: true });
    let used = 0;
    child.stdout.on("data", (chunk: Buffer) => {
      try {
        while (chunk.length) {
          const nl = chunk.indexOf(10);
          const size = nl < 0 ? chunk.length : nl;
          if (used + size >= limit) throw new Error("Runtime frame exceeds 64 KiB");
          used += chunk.copy(frame, used, 0, size);
          if (nl < 0) return;
          const message: Reply | Chunk = JSON.parse(decoder.decode(frame.subarray(0, used)));
          if (message.kind === "chunk") this.#chunk(message, decoder);
          else this.#receive(message);
          used = 0;
          chunk = chunk.subarray(nl + 1);
        }
      } catch (cause) {
        this.fail(new Error("Invalid runtime stream", { cause }));
      }
    });
    child.once("close", (code, signal) => {
      clearTimeout(this.#stall);
      if (!this.closing || code !== 0 || used || this.pending.size || this.runs.size || this.#transfers.size) {
        this.fail(new Error(`Runtime exited (${signal ?? code}): ${this.#tail}`));
      }
      this.exited.resolve();
    });
  }

  header() {
    return { kind: "request" as const, id: ++this.#id };
  }

  encode(request: Request) {
    const json = JSON.stringify(request);
    if (Buffer.byteLength(json) > (this.limits?.logicalBytes ?? limit - 1)) throw new Error("Request exceeds logical budget");
    return Buffer.from(json);
  }

  #wake() {
    if (this.failure || this.closing) {
      for (const wake of this.#waiters) wake();
      this.#waiters.clear();
    } else {
      this.#waiters.values().next().value?.();
    }
  }

  async send(request: Request, run?: Callbacks, signal?: AbortSignal): Promise<ResultBody> {
    if (this.failure) throw this.failure;
    if (this.closing && request.method !== "runtime.close") throw new Error("Session is closing");
    const release = request.method === "workspace.apply" && request.params.operation.action === "release";
    if (request.method === "runtime.hello" || release || !this.limits.admissionMethods.includes(request.method)) {
      return this.enqueue(request, this.encode(request), run);
    }
    // Only the first waiter encodes a request. Control messages and callback replies
    // bypass admission, so a cancellation can always unblock a saturated session.
    const launches = request.method === "sandbox.check" ? request.params.commands
      : request.method === "sandbox.exec" || request.method === "agent.run" ? [request.params.launch] : [];
    const started = performance.now();
    // Preserve invalid timeout values for the runtime's normal policy rejection.
    const budgets = launches.map(launch => launch.timeoutMs ?? 30000);
    const budget = budgets.every(ms => Number.isInteger(ms) && ms >= 1 && ms <= 3_600_000)
      ? budgets.reduce((a, b) => Math.min(a, b), Infinity) : Infinity;
    let resume: (() => void) | undefined;
    let timer: NodeJS.Timeout | undefined;
    const wake = () => resume?.();
    try {
      while (true) {
        signal?.throwIfAborted();
        if (this.failure) throw this.failure;
        if (this.closing) throw new Error("Session is closing");
        const elapsed = Math.floor(performance.now() - started);
        if (resume && elapsed >= budget) {
          throw new RuntimeError({ domain: "runtime", code: "TIMED_OUT", message: "timed out before admission" });
        }
        if (this.pending.size < this.limits.admissionPending &&
            (!this.#waiters.size || this.#waiters.values().next().value === wake)) {
          if (resume) {
            request.id = ++this.#id;
          }
          if (resume && Number.isFinite(budget)) {
            const adjusted = launches.map((launch, i) => ({ ...launch, timeoutMs: budgets[i]! - elapsed }));
            if (request.method === "sandbox.check") request.params.commands = adjusted;
            if (request.method === "sandbox.exec" || request.method === "agent.run") request.params.launch = adjusted[0]!;
          }
          const data = this.encode(request);
          const total = this.#queuedBytes + this.#replyBytes + this.child.stdin.writableLength;
          if (!total || total + data.length <= this.limits.inFlightBytes) {
            return this.enqueue(request, data, run);
          }
        }
        const ready = Promise.withResolvers<void>();
        resume = ready.resolve;
        this.#waiters.add(wake);
        if (Number.isFinite(budget)) timer = setTimeout(wake, budget - elapsed);
        signal?.addEventListener("abort", wake, { once: true });
        try { await ready.promise; }
        finally {
          clearTimeout(timer);
          signal?.removeEventListener("abort", wake);
        }
      }
    } finally {
      if (this.#waiters.delete(wake)) this.#wake();
    }
  }

  enqueue(request: Request, data: Buffer, run?: Callbacks): Promise<ResultBody> {
    const reply = request.method === "runtime.hello" ? false : this.#checkQueue(request, data.length);
    const pending: Pending = Promise.withResolvers<ResultBody>();
    if (run) pending.run = run;
    this.pending.set(request.id, pending);
    if (reply) this.#replyBytes += data.length;
    else this.#queuedBytes += data.length;
    this.#outbox.push({ id: request.id, data, offset: 0, reply });
    if (!this.child.stdin.writableNeedDrain) this.#write();
    return pending.promise;
  }

  #checkQueue(request: Request, bytes: number) {
    const { replyMethods, maxPending, maxGrants, logicalBytes, inFlightBytes } = this.limits;
    const reply = replyMethods.includes(request.method);
    // Allow one oversized admission on an idle pipe. Reserve a control window and one reply per grant.
    const full = reply ? this.#replyBytes + bytes > maxGrants * logicalBytes
      : this.#queuedBytes + bytes > Math.max(logicalBytes, inFlightBytes) + Math.max(limit, inFlightBytes);
    if (full || this.pending.size >= maxPending) {
      throw new Error("Runtime request queue full");
    }
    return reply;
  }

  #write() {
    clearTimeout(this.#stall);
    try {
      while (this.#outbox.length) {
        const item = this.#outbox[0]!;
        const { id, data, offset } = item;
        let frame: string | Buffer;
        if (data.length < limit) {
          frame = Buffer.concat([data, Buffer.from("\n")]);
          item.offset = data.length;
        } else {
          const bytes = data.subarray(offset, offset + this.limits.chunkBytes);
          const part: Chunk = { kind: "chunk", transfer: id, total: data.length, offset, base64: bytes.toString("base64") };
          frame = JSON.stringify(part) + "\n";
          item.offset += bytes.length;
        }
        if (item.offset === data.length) {
          this.#outbox.shift();
          if (item.reply) this.#replyBytes -= data.length;
          else this.#queuedBytes -= data.length;
        }
        if (!this.child.stdin.write(frame)) {
          this.#stall = setTimeout(() => this.fail(new Error("Runtime writer stalled")), 5000);
          return;
        }
      }
    } catch (error) {
      this.fail(new Error("Runtime write failed", { cause: error }));
    }
  }

  #chunk(chunk: Chunk, decoder: TextDecoder) {
    const { transfer, total, offset } = chunk;
    const partial = this.#transfers.get(transfer) ?? { total, used: 0, parts: [] };
    const data = Buffer.from(chunk.base64, "base64");
    if (!Number.isSafeInteger(total) || total < limit || total > this.limits.logicalBytes ||
        !Number.isSafeInteger(transfer) || partial.total !== total || offset !== partial.used ||
        data.length !== Math.min(this.limits.chunkBytes, total - offset) ||
        data.toString("base64") !== chunk.base64 || this.#transfers.size > this.limits.maxPending) throw new Error("Invalid output chunk");
    partial.parts.push(data);
    partial.used += data.length;
    if (partial.used < total) this.#transfers.set(transfer, partial);
    else {
      this.#transfers.delete(transfer);
      this.#receive(JSON.parse(decoder.decode(Buffer.concat(partial.parts))));
    }
  }

  #receive(reply: Reply) {
    if (reply.kind !== "event") {
      const pending = this.pending.get(reply.id);
      if (!pending) throw new Error("Unknown request");
      if (reply.kind === "err") {
        pending.reject(new RuntimeError(reply.error));
      } else if (reply.kind === "ok") {
        if (pending.run) {
          const id = reply.result.handleId;
          if (id === undefined || !Number.isInteger(id) || id <= 0 || this.runs.has(id)) {
            throw new Error("Invalid run handle");
          }
          this.runs.set(id, pending.run);
        }
        pending.resolve(reply.result);
      } else throw new Error("Invalid runtime reply");
      this.pending.delete(reply.id);
      this.#wake();
      return;
    }
    const { handleId, event } = reply;
    const run = this.runs.get(handleId);
    if (!run || ++run.seq !== reply.seq) throw new Error("Unexpected runtime event");
    run.event(handleId, event);
  }

  fail(error: Error) {
    if (this.failure) return;
    this.failure = error;
    this.#wake();
    clearTimeout(this.#stall);
    this.#outbox.length = 0;
    this.#queuedBytes = this.#replyBytes = 0;
    for (const pending of this.pending.values()) pending.reject(error);
    for (const run of this.runs.values()) {
      run.detach?.();
      for (const active of run.active.values()) {
        active.abort();
      }
      run.done.reject(error);
    }
    this.pending.clear();
    this.runs.clear();
    for (const run of this.draining) run.done.reject(error);
    this.draining.clear();
    this.child.kill("SIGKILL");
  }

  close(): Promise<void> {
    this.closing ??= this.#shutdown();
    this.#wake();
    return this.closing;
  }

  async #shutdown() {
    if (this.failure) return this.exited.promise;
    const timer = setTimeout(() => this.fail(new Error("Runtime close timed out")), 5000);
    try {
      await this.send({ ...this.header(), method: "runtime.close", params: {} });
      await this.exited.promise;
      await Promise.allSettled(Array.from(this.draining, run => run.done.promise));
      if (this.failure) throw this.failure;
    } catch (error) {
      this.child.kill("SIGKILL");
      await this.exited.promise;
      throw error;
    } finally {
      clearTimeout(timer);
    }
  }

}
