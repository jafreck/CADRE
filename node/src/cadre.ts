import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { isAbsolute } from "node:path";
import type { Action, Problem, Reply, Request, ResultBody } from "./wire.ts";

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

export interface Context extends Outputs {
  readonly signal: AbortSignal;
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
  detach?: () => void;

  constructor(tasks: readonly Task<unknown>[]) {
    this.tasks = new Map(tasks.map(t => [t.id, t]));
  }

  view(refs: Record<string, number>): Outputs {
    const outputs = new Map<Task<unknown>, unknown>();
    for (const [name, ref] of Object.entries(refs)) {
      const task = this.tasks.get(name);
      if (!task || !this.values.has(ref)) throw new Error("Unknown output reference");
      outputs.set(task, this.values.get(ref));
    }
    return {
      output: <T>(task: Task<T>) => {
        if (!outputs.has(task)) throw new Error(`No output for ${task.id} in this view`);
        return outputs.get(task) as T;
      },
    };
  }
}

type Pending = PromiseWithResolvers<ResultBody> & { run?: Callbacks };

export class Session implements AsyncDisposable {
  readonly #child: ChildProcessWithoutNullStreams;
  readonly #pending = new Map<number, Pending>();
  readonly #runs = new Map<number, Callbacks>();
  readonly #exited = Promise.withResolvers<void>();
  #id = 0;
  #closing?: Promise<void>;
  #failure?: Error;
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

  static async open(binary: string): Promise<Session> {
    const session = new Session(binary);
    const timer = setTimeout(() => session.#fail(new Error("Runtime hello timed out")), 5000);
    try {
      const hello = await session.#send({
        ...session.#header(), method: "runtime.hello", params: { protocolVersion: 1 },
      });
      if (hello.protocolVersion !== 1 || hello.maxFrameBytes !== limit ||
          !hello.capabilities?.includes("tasks")) {
        throw new Error("Incompatible runtime");
      }
      return session;
    } catch (error) {
      session.#child.kill("SIGKILL");
      await session.#exited.promise;
      throw error;
    } finally {
      clearTimeout(timer);
    }
  }

  async start(tasks: readonly Task<unknown>[], options: { priority?: number; signal?: AbortSignal } = {}) {
    if (this.#closing) throw new Error("Session is closing");
    const { priority = 0, signal } = options;
    signal?.throwIfAborted();
    const run = new Callbacks(tasks);
    const { handleId } = await this.#send({
      ...this.#header(), method: "graph.start",
      params: { priority, tasks: tasks.map(t => ({ id: t.id, dependencies: t.dependencies.map(d => d.id) })) },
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

  async #send(request: Request, run?: Callbacks): Promise<ResultBody> {
    if (this.#failure) throw this.#failure;
    const frame = Buffer.from(JSON.stringify(request) + "\n");
    if (frame.length > limit) throw new Error("Request exceeds 64 KiB");
    // Bound queued starts; leave room for responses, cancellation and close.
    if (run && (this.#pending.size >= 64 || this.#child.stdin.writableLength + frame.length > 4 * limit)) {
      throw new Error("Runtime request queue full");
    }
    const pending: Pending = Promise.withResolvers<ResultBody>();
    if (run) pending.run = run;
    this.#pending.set(request.id, pending);
    this.#child.stdin.write(frame);
    return pending.promise;
  }

  #receive(reply: Reply) {
    if (reply.kind !== "event") {
      const pending = this.#pending.get(reply.id);
      if (!pending) throw new Error("Unknown request");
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
        if (outcome.status === "completed") run.done.resolve(run.view(outcome.outputs));
        else if (outcome.status === "failed") run.done.reject(new Error(outcome.message, { cause: run.cause }));
        else if (outcome.status === "cancelled") run.done.reject(new DOMException("Cancelled", "AbortError"));
        else throw new Error("Unknown outcome");
        this.#runs.delete(handleId);
        break;
      }
      default: throw new Error("Unknown runtime action");
    }
  }

  async #invoke(handleId: number, run: Callbacks, event: Extract<Action, { type: "invoke" }>) {
    const task = run.tasks.get(event.callback);
    if (!task) throw new Error("Unknown callback");
    const controller = new AbortController();
    const { invocation } = event;
    run.active = { id: invocation, controller };
    const ctx = { ...run.view(event.bindings), signal: controller.signal };
    let error: string | null = null;
    try {
      const value = await Promise.resolve().then(() => task.callback(ctx));
      run.values.set(invocation, value);
    } catch (cause) {
      run.cause = cause;
      error = `Callback ${task.id} failed`;
    }
    if (!this.#closing && !this.#failure) {
      await this.#send({ ...this.#header(), method: "graph.respond", params: { handleId, invocation, error } });
      if (run.active?.id === invocation) delete run.active;
    }
  }

  #fail(error: Error) {
    if (this.#failure) return;
    this.#failure = error;
    for (const pending of this.#pending.values()) pending.reject(error);
    for (const run of this.#runs.values()) {
      run.detach?.();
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
