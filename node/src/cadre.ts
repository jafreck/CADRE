import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { isAbsolute } from "node:path";
import type { Action, Agent, Completion, Data, Launch, Policy, Problem, Reply, Report, Request, ResultBody, Update } from "./wire.ts";
import type { CheckFailure, Info, Operation, StreamLimits, Verification } from "./wire.ts";
export type { Agent, Launch, Policy, Update, Verification, Snapshot } from "./wire.ts";
import { checkpointView, load, PersistenceError, portable, UncertainAttempt,
  type Checkpoint, type CheckpointStore, type Durability } from "./checkpoint.ts";
export { PersistenceError, Recovery, UncertainAttempt, type CheckpointStore, type Durability } from "./checkpoint.ts";

const limit = 64 * 1024;

export interface Task<T> {
  readonly id: string;
  readonly callback: (ctx: Context) => T | Promise<T>;
  readonly dependencies: readonly Task<unknown>[];
}

export function task<T>(
  id: string,
  callback: Task<T>["callback"],
  dependencies: readonly Task<unknown>[] = [],
): Task<T> {
  return Object.freeze({ id, callback, dependencies });
}

export interface Outputs {
  output<T>(task: Task<T>): T;
}

export interface VerificationLoop {
  body: Task<unknown>;
  repair: Task<unknown>;
  maxIterations: number;
}

function workspace(apply: (operation: Operation) => Promise<Info>) {
  return {
    checkout: (branch: string, base: { base: string; baseSha: string; expectedHead?: string | null }) =>
      apply({ ...base, action: "checkout", branch }),
    inspect: () => apply({ action: "inspect" }),
    commit: (message: string, expectedHead: string) => apply({ action: "commit", expectedHead, message }),
    release: () => apply({ action: "release" }),
    prune: (branch: string, expectedHead: string) => apply({ action: "prune", branch, expectedHead }),
  };
}

export interface Context extends Outputs {
  readonly signal: AbortSignal;
  readonly checkpoint: Checkpoint | undefined;
  exec(launch: Launch): Promise<Execution>;
  agent(launch: Launch, agent: Agent, onUpdate?: Observer): Promise<Execution>;
  readonly iteration: number;
  readonly failures: readonly CheckFailure[];
  check(commands: readonly Launch[]): Promise<Verification>;
  readonly workspace: ReturnType<typeof workspace>;
}

type Observer = (event: Update) => void | Promise<void>;
export interface Execution {
  report: Report;
  stdout: Buffer;
  stderr: Buffer;
  invocation: number | null;
}

class Stream {
  seq = 0;
  updates = 0;
  stdout = Buffer.alloc(0);
  stderr = Buffer.alloc(0);
  limits: StreamLimits;
  observer: Observer | undefined;

  constructor(limits: StreamLimits, observer?: Observer) {
    this.limits = limits;
    this.observer = observer;
  }

  consume(seq: number, data: Data) {
    if (seq !== ++this.seq) throw new Error("Invalid execution stream");
    if (data.type === "agent") {
      if (++this.updates > this.limits.maxUpdates) throw new Error("Agent update limit exceeded");
      Promise.resolve().then(() => this.observer?.(data.update)).catch(() =>
        process.emitWarning("Agent observer failed", { code: "CADRE_OBSERVER" }));
    } else {
      const bytes = Buffer.from(data.base64, "base64");
      const current = this[data.type];
      if (!bytes.length || bytes.length > this.limits.chunkBytes ||
          current.length + bytes.length > this.limits.captureBytes) throw new Error("Invalid output chunk");
      this[data.type] = Buffer.concat([current, bytes]);
    }
  }
}

export class RuntimeError extends Error {
  readonly problem: Problem;
  constructor(problem: Problem) {
    super(`${problem.domain}.${problem.code}: ${problem.message}`);
    this.problem = problem;
  }
}

class Callbacks {
  readonly tasks: Map<string, Task<unknown>>;
  readonly values = new Map<number, unknown>();
  readonly done = Promise.withResolvers<Outputs>();
  seq = 0;
  active?: { id: number; controller: AbortController };
  cause?: unknown;
  store: CheckpointStore | undefined;
  saveError?: unknown;
  flush?: PromiseWithResolvers<number>;
  detach?: () => void;

  constructor(tasks: readonly Task<unknown>[], store?: CheckpointStore) {
    this.store = store;
    this.tasks = new Map(tasks.map(t => [t.id, t]));
  }

  view(refs: Record<string, number>): Outputs {
    const outputs = new Map<Task<unknown>, unknown>();
    for (const [name, ref] of Object.entries(refs)) {
      const task = this.tasks.get(name);
      if (!task || !this.values.has(ref)) throw new Error("Unknown output reference");
      const value = this.values.get(ref);
      outputs.set(task, this.store ? structuredClone(value) : value);
    }
    return {
      output: <T>(task: Task<T>) => {
        if (!outputs.has(task)) throw new Error(`No output for ${task.id} in this view`);
        return outputs.get(task) as T;
      },
    };
  }
}

type Pending = PromiseWithResolvers<ResultBody> & { run?: Callbacks; stream?: Stream };

export class Session implements AsyncDisposable {
  readonly workspace = workspace(operation => this.#workspace(operation, null));
  readonly #child: ChildProcessWithoutNullStreams;
  readonly #pending = new Map<number, Pending>();
  readonly #runs = new Map<number, Callbacks>();
  readonly #exited = Promise.withResolvers<void>();
  #id = 0;
  #closing?: Promise<void>;
  #failure?: Error;
  #checkpoints = false;
  #limits!: StreamLimits;
  #tail = Buffer.alloc(0);

  private constructor(binary: string) {
    if (!isAbsolute(binary)) throw new Error("Expected an absolute runtime path");
    const child = this.#child = spawn(binary, ["serve"]);
    const fail = (error: Error) => this.#fail(error);
    child.on("error", fail);
    child.stdin.on("error", fail);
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
          this.#receive(JSON.parse(decoder.decode(frame.subarray(0, used))));
          used = 0;
          chunk = chunk.subarray(nl + 1);
        }
      } catch (cause) {
        this.#fail(new Error("Invalid runtime stream", { cause }));
      }
    });
    child.once("close", (code, signal) => {
      if (!this.#closing || code !== 0 || used || this.#pending.size || this.#runs.size) {
        this.#fail(new Error(`Runtime exited (${signal ?? code}): ${this.#tail}`));
      }
      this.#exited.resolve();
    });
  }

  static async open(binary: string, policy?: Policy, repository?: string): Promise<Session> {
    const session = new Session(binary);
    const timer = setTimeout(() => session.#fail(new Error("Runtime hello timed out")), 5000);
    try {
      const hello = await session.#send({
        ...session.#header(), method: "runtime.hello",
        params: { protocolVersion: 1, policy: policy ?? null, repository: repository ?? null },
      });
      if (hello.protocolVersion !== 1 || hello.maxFrameBytes !== limit ||
          !hello.capabilities?.includes("tasks") || (policy && !hello.capabilities.includes("sandbox")) ||
          (repository && !hello.capabilities.includes("workspace"))) {
        throw new Error("Incompatible runtime");
      }
      const bounds = hello.streamLimits;
      if (!bounds || ![bounds.chunkBytes, bounds.captureBytes, bounds.maxUpdates].every(
        n => Number.isSafeInteger(n) && n > 0 && n <= limit) ||
        bounds.chunkBytes > bounds.captureBytes || bounds.maxUpdates > 256) {
        throw new Error("Incompatible stream limits");
      }
      session.#limits = bounds;
      session.#checkpoints = hello.capabilities.includes("checkpoints");
      return session;
    } catch (error) {
      session.#child.kill("SIGKILL");
      await session.#exited.promise;
      throw error;
    } finally {
      clearTimeout(timer);
    }
  }

  async verify() {
    const { execution } = await this.#send({ ...this.#header(), method: "sandbox.verify", params: {} });
    if (!execution?.proof) throw new Error("Missing confinement proof");
    return execution;
  }

  async #workspace(operation: Operation, invocation: number | null) {
    const { workspace } = await this.#send({ ...this.#header(), method: "workspace.apply",
      params: { operation, invocation } });
    if (!workspace) throw new Error("Missing workspace result");
    return workspace;
  }

  async #check(commands: readonly Launch[], invocation: number) {
    const result = await this.#send({ ...this.#header(), method: "sandbox.check",
      params: { commands: [...commands], invocation } });
    if (!result.verification || result.invocation !== invocation) throw new Error("Unexpected verification result");
    return result.verification;
  }

  exec(launch: Launch, signal?: AbortSignal) {
    return this.#process(launch, null, null, signal);
  }

  agent(launch: Launch, agent: Agent, options: { signal?: AbortSignal; onUpdate?: Observer } = {}) {
    return this.#process(launch, agent, null, options.signal, options.onUpdate);
  }

  async #process(launch: Launch, agent: Agent | null, invocation: number | null,
                 signal?: AbortSignal, observer?: Observer): Promise<Execution> {
    signal?.throwIfAborted();
    const header = this.#header();
    const stream = new Stream(this.#limits, observer);
    const request: Request = agent
      ? { ...header, method: "agent.run", params: { launch, agent, invocation, stream: !!observer } }
      : { ...header, method: "sandbox.exec", params: { launch, invocation } };
    const abort = () => {
      if (!this.#closing && this.#pending.has(header.id)) {
        this.#send({ ...this.#header(), method: "runtime.stop", params: { requestId: header.id } })
          .catch(error => this.#fail(error));
      }
    };
    signal?.addEventListener("abort", abort, { once: true });
    try {
      const result = await this.#send(request, undefined, stream);
      if (!result.execution || (result.invocation ?? null) !== invocation) throw new Error("Unexpected process result");
      return { report: result.execution, invocation, stdout: stream.stdout, stderr: stream.stderr };
    } finally {
      signal?.removeEventListener("abort", abort);
    }
  }

  async start(tasks: readonly Task<unknown>[], options: {
    priority?: number; signal?: AbortSignal; durable?: Durability; loops?: readonly VerificationLoop[];
  } = {}) {
    if (this.#closing) throw new Error("Session is closing");
    const { priority = 0, signal } = options;
    signal?.throwIfAborted();
    if (options.durable && !this.#checkpoints) throw new Error("Runtime lacks checkpoint support");
    const durable = options.durable ? await load(options.durable) : null;
    signal?.throwIfAborted();
    const definitions = options.loops ?? [];
    const loops = definitions.map(({ body, repair, maxIterations }) => {
      if (repair.dependencies.length) throw new Error("Repair callbacks inherit the body's dependencies");
      return { body: body.id, repair: repair.id, maxIterations };
    });
    const run = new Callbacks([...tasks, ...definitions.map(loop => loop.repair)], options.durable?.store);
    const { handleId } = await this.#send({
      ...this.#header(), method: "graph.start",
      params: { priority, durable, loops, tasks: tasks.map(t => ({ id: t.id, dependencies: t.dependencies.map(d => d.id) })) },
    }, run);
    if (signal && handleId !== undefined && this.#runs.has(handleId)) {
      const abort = () => {
        if (!this.#closing) {
          this.#send({ ...this.#header(), method: "runtime.cancel", params: { handleId } })
            .catch(error => this.#fail(error));
        }
      };
      run.detach = () => signal.removeEventListener("abort", abort);
      if (signal.aborted) abort();
      else signal.addEventListener("abort", abort, { once: true });
    }
    return { result: run.done.promise };
  }

  #header() {
    return { kind: "request" as const, id: ++this.#id };
  }

  async #send(request: Request, run?: Callbacks, stream?: Stream): Promise<ResultBody> {
    if (this.#failure) throw this.#failure;
    if (this.#closing && request.method !== "runtime.close") throw new Error("Session is closing");
    const frame = Buffer.from(JSON.stringify(request) + "\n");
    if (frame.length > limit) throw new Error("Request exceeds 64 KiB");
    // Bound queued starts; leave room for responses, cancellation and close.
    if ((run || stream || ["sandbox.verify", "sandbox.check", "workspace.apply"].includes(request.method)) &&
        (this.#pending.size >= 64 || this.#child.stdin.writableLength + frame.length > 4 * limit)) {
      throw new Error("Runtime request queue full");
    }
    const pending: Pending = Promise.withResolvers<ResultBody>();
    if (run) pending.run = run;
    if (stream) pending.stream = stream;
    this.#pending.set(request.id, pending);
    this.#child.stdin.write(frame);
    return pending.promise;
  }

  #receive(reply: Reply) {
    if (reply.kind !== "event") {
      const pending = this.#pending.get(reply.id);
      if (!pending) throw new Error("Unknown request");
      if (reply.kind === "stream") {
        if (!pending.stream) throw new Error("Unexpected process data");
        pending.stream.consume(reply.seq, reply.data);
        return;
      }
      if (reply.kind === "err") {
        pending.reject(new RuntimeError(reply.error));
      } else if (reply.kind === "ok") {
        if (pending.run) {
          const id = reply.result.handleId;
          if (id === undefined || !Number.isInteger(id) || id <= 0 || this.#runs.has(id)) {
            throw new Error("Invalid run handle");
          }
          this.#runs.set(id, pending.run);
        }
        pending.resolve(reply.result);
      } else throw new Error("Invalid runtime reply");
      this.#pending.delete(reply.id);
      return;
    }
    const { handleId, event } = reply;
    const run = this.#runs.get(handleId);
    if (!run || ++run.seq !== reply.seq) throw new Error("Unexpected runtime event");
    switch (event.type) {
      case "restore":
        for (const [id, value] of Object.entries(event.values)) run.values.set(Number(id), value);
        break;
      case "saveCheckpoint":
        this.#save(handleId, run, event).catch(error => this.#fail(error));
        break;
      case "flushed":
        if (!run.flush || run.active?.id !== event.invocation) throw new Error("Unexpected flush");
        if (event.committed) run.flush.resolve(event.revision);
        else run.flush.reject(new PersistenceError("Flush not committed", { cause: run.saveError }));
        delete run.flush;
        break;
      case "invoke":
        this.#invoke(handleId, run, event).catch(error => this.#fail(error));
        break;
      case "cancel":
        if (run.active?.id !== event.invocation) throw new Error("Unknown invocation");
        run.active.controller.abort();
        break;
      case "finish": {
        const outcome = event.outcome;
        run.detach?.();
        run.flush?.reject(new PersistenceError("Run ended before flush"));
        if (outcome.status === "completed") run.done.resolve(run.view(outcome.outputs));
        else if (outcome.status === "uncertain") {
          run.done.reject(new UncertainAttempt(outcome.attempt, outcome.revision, outcome.metadata));
        } else if (outcome.status === "persistenceError") {
          run.done.reject(new PersistenceError(outcome.message, { cause: run.saveError }));
        } else if (outcome.status === "failed") run.done.reject(new Error(outcome.message, { cause: run.cause }));
        else if (outcome.status === "cancelled") run.done.reject(new DOMException("Cancelled", "AbortError"));
        else throw new Error("Unknown outcome");
        this.#runs.delete(handleId);
        break;
      }
      default: throw new Error("Unknown runtime action");
    }
  }

  async #save(handleId: number, run: Callbacks, event: Extract<Action, { type: "saveCheckpoint" }>) {
    if (!run.store) throw new Error("Missing checkpoint store");
    const { snapshot, expectedRevision } = event;
    const { revision, runKey } = snapshot;
    let committed: number | null = null;
    try {
      const result = await run.store.save(runKey, expectedRevision, snapshot);
      if (result !== revision) throw new Error(`Unexpected committed revision ${result}`);
      committed = result;
    } catch (error) {
      run.saveError = error;
    }
    if (!this.#closing && !this.#failure) {
      await this.#send({ ...this.#header(), method: "graph.saved", params: { handleId, revision, committed } });
    }
  }

  async #invoke(handleId: number, run: Callbacks, event: Extract<Action, { type: "invoke" }>) {
    const task = run.tasks.get(event.callback);
    if (!task) throw new Error("Unknown callback");
    const controller = new AbortController();
    const { invocation } = event;
    run.active = { id: invocation, controller };
    if (Boolean(event.durable) !== Boolean(run.store)) throw new Error("Wrong invocation mode");
    const checkpoint = event.durable && checkpointView(event.durable, changes => {
      if (run.flush || run.active?.id !== invocation || this.#closing || controller.signal.aborted) {
        throw new Error("Flush requires an active callback and no outstanding flush");
      }
      const pending = run.flush = Promise.withResolvers<number>();
      this.#send({ ...this.#header(), method: "graph.flush", params: { handleId, invocation, changes } })
        .catch(error => {
          delete run.flush;
          pending.reject(error);
        });
      return pending.promise;
    });
    const ctx: Context = { ...run.view(event.bindings), signal: controller.signal, checkpoint: checkpoint?.view,
      iteration: event.iteration ?? 1, failures: event.failures ?? [],
      exec: launch => this.#process(launch, null, invocation),
      agent: (launch, agent, observe) => this.#process(launch, agent, invocation, undefined, observe),
      check: commands => this.#check(commands, invocation),
      workspace: workspace(operation => this.#workspace(operation, invocation)),
    };
    let error: string | null = null;
    let output: Completion | null = null;
    try {
      const value = await Promise.resolve().then(() => task.callback(ctx));
      if (checkpoint) {
        portable(value);
        output = { value: structuredClone(value), changes: checkpoint.changes };
        if (Buffer.byteLength(JSON.stringify(output)) > 24 * 1024) throw new Error("Durable result too large");
      }
      run.values.set(invocation, output ? output.value : value);
    } catch (cause) {
      run.cause = cause;
      output = null;
      error = `Callback ${task.id} failed`;
    }
    if (run.flush) await Promise.allSettled([run.flush.promise]);
    if (!this.#closing && !this.#failure) {
      await this.#send({ ...this.#header(), method: "graph.respond", params: { handleId, invocation, error, output } });
      if (run.active?.id === invocation) delete run.active;
    }
  }

  #fail(error: Error) {
    if (this.#failure) return;
    this.#failure = error;
    for (const pending of this.#pending.values()) pending.reject(error);
    for (const run of this.#runs.values()) {
      run.detach?.();
      run.flush?.reject(error);
      run.active?.controller.abort();
      run.done.reject(error);
    }
    this.#pending.clear();
    this.#runs.clear();
    this.#child.kill("SIGKILL");
  }

  close(): Promise<void> {
    return this.#closing ??= this.#shutdown();
  }

  async #shutdown() {
    if (this.#failure) return this.#exited.promise;
    const timer = setTimeout(() => this.#fail(new Error("Runtime close timed out")), 5000);
    try {
      await this.#send({ ...this.#header(), method: "runtime.close", params: {} });
      await this.#exited.promise;
      if (this.#failure) throw this.#failure;
    } catch (error) {
      this.#child.kill("SIGKILL");
      await this.#exited.promise;
      throw error;
    } finally {
      clearTimeout(timer);
    }
  }

  [Symbol.asyncDispose]() {
    return this.close();
  }
}
