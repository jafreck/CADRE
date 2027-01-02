import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { isAbsolute } from "node:path";
import { fileURLToPath } from "node:url";
import type { Action, Agent, Chunk, Completion, Launch, Policy, Problem, Reply, Report, Request, ResultBody } from "./wire.ts";
import type { CheckFailure, Info, Operation, PolicyCheck, RetryPolicy, StreamLimits, Task as TaskDefinition, Verification } from "./wire.ts";
import { portable, portableCopy } from "./portable.ts";
export type { Agent, Info, Launch, Policy, RetryPolicy, Verification } from "./wire.ts";

const limit = 64 * 1024;
const protocolVersion = 4;

type Callback<T> = (ctx: Context) => T | Promise<T>;

function schemaForWire(schema: Record<string, unknown>) {
  // Zod decorates the root with a non-enumerable Standard Schema adapter.
  if (Object.getOwnPropertyDescriptor(schema, "~standard")?.enumerable === false) {
    const fields = Object.getOwnPropertyDescriptors(schema);
    delete fields["~standard"];
    schema = Object.defineProperties({}, fields);
  }
  portable(schema);
  return schema;
}

export interface Task<T> {
  readonly id: string;
  readonly callback: Callback<T> | null;
  readonly build?: (source: unknown) => readonly Task<unknown>[];
  readonly dependencies: readonly Task<unknown>[];
  readonly outputSchema: Record<string, unknown> | null;
  readonly lane: string;
  readonly weight: number;
  readonly retry?: RetryPolicy;
}

export function task<T>(
  id: string,
  callback: Callback<T>,
  dependencies: readonly Task<unknown>[] = [],
  options: { outputSchema?: Record<string, unknown>; lane?: string; weight?: number; retry?: RetryPolicy } = {},
): Task<T> & { readonly callback: Callback<T> } {
  const { lane = "default", weight = 1, retry } = options;
  const outputSchema = options.outputSchema ? schemaForWire(options.outputSchema) : null;
  if (retry) portable(retry);
  return Object.freeze({ id, callback, dependencies, outputSchema, lane, weight, ...(retry && { retry }) });
}

/** Build a child DAG from a manifest using run-unique IDs. */
export function expand<S, T>(
  id: string, source: Task<S>, build: (value: S) => readonly Task<T>[],
): Task<Record<string, T>> {
  return Object.freeze({
    id, callback: null, dependencies: [source], outputSchema: null, lane: "default", weight: 1,
    build: (value: unknown) => build(value as S),
  });
}

function lower(tasks: readonly Task<unknown>[]): TaskDefinition[] {
  return tasks.map(({ id, dependencies, outputSchema, lane, weight, build, retry }) => ({
    id, dependencies: dependencies.map(d => d.id), outputSchema, lane, weight, ...(retry && { retry }),
    ...(build && { expand: true }),
  }));
}

export interface Outputs {
  output<T>(task: Task<T>): T;
}

export interface VerificationLoop {
  body: Task<unknown>;
  repair: { id: string; run: Callback<unknown> };
  maxIterations: number;
}

function workspace(apply: (operation: Operation) => Promise<Info>) {
  return {
    checkout: (branch: string, base: { base: string; baseSha: string; expectedHead?: string | null }) =>
      apply({ ...base, action: "checkout", branch }),
    privateCheckout: (revision: string, writable = false) => apply({ action: "private", revision, writable }),
    prune: (branch: string, expectedHead: string) => apply({ action: "prune", branch, expectedHead }),
  };
}

export interface CheckOptions {
  policies?: readonly PolicyCheck[];
  advisory?: readonly number[];
}

export interface Attempt {
  readonly context: unknown;
  readonly handleId: number;
  readonly invocation: number;
  readonly task: string;
  readonly parentExpansion?: string;
  readonly callback: string;
  readonly iteration: number;
  readonly retry: Extract<Action, { type: "invoke" }>["retry"];
}

export interface CompletedAttempt extends Attempt {
  readonly output: unknown;
}

export interface SettledAttempt extends Attempt {
  readonly status: Extract<Action, { type: "attemptSettled" }>["status"];
  readonly message: string | undefined;
}

export interface Context extends Outputs {
  readonly signal: AbortSignal;
  readonly attempt: Attempt;
  exec(launch: Launch): Promise<Execution>;
  agent(launch: Launch, agent: Agent): Promise<AgentResult>;
  readonly iteration: number;
  readonly retry: Extract<Action, { type: "invoke" }>["retry"];
  readonly failures: readonly CheckFailure[];
  check(commands: readonly Launch[], options?: CheckOptions): Promise<Verification>;
  readonly workspace: ReturnType<typeof workspace>;
  use(lease: Info): ReturnType<Session["use"]> & Pick<Context, "check">;
}

export interface Execution {
  report: Report;
  stdout: Buffer;
  stderr: Buffer;
  invocation: number | null;
}

export interface AgentResult extends Execution {
  output: unknown;
  decode<T>(decode: (value: unknown) => T): T;
}

export class AgentError extends Error {
  readonly execution: Execution;
  constructor(execution: Execution, cause?: unknown) {
    super(execution.report.agent?.errorCode ?? (cause ? "RESULT_DECODE_FAILED" : execution.report.status), { cause });
    this.execution = execution;
  }
}

export class VerificationError extends Error {
  readonly verification: Verification;
  constructor(verification: Verification) {
    super(verification.errorCode ?? undefined);
    this.verification = verification;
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
  readonly context: unknown;
  readonly signal: AbortSignal | undefined;
  readonly tasks: Map<string, Task<unknown>>;
  readonly repairs = new Map<string, Callback<unknown>>();
  readonly values = new Map<number, unknown>();
  readonly done = Promise.withResolvers<Outputs>();
  seq = 0;
  readonly active = new Map<number, AbortController>();
  readonly attempts = new Map<number, Attempt>();
  readonly completions = new Map<number, CompletedAttempt>();
  readonly hookErrors: unknown[] = [];
  readonly hooks = new Set<Promise<void>>();
  readonly causes = new Map<number | string, unknown>();
  detach?: () => void;

  constructor(tasks: readonly Task<unknown>[], signal: AbortSignal | undefined, context: unknown) {
    this.context = context;
    this.signal = signal;
    this.tasks = new Map(tasks.map(t => [t.id, t]));
  }

  value(ref: number): unknown {
    if (!this.values.has(ref)) throw new Error("Unknown output reference");
    return this.values.get(ref);
  }

  cancelled() {
    const error = new DOMException("Cancelled", "AbortError");
    if (this.hookErrors.length) Object.defineProperty(error, "cause", {
      value: this.hookErrors.length === 1 ? this.hookErrors[0] : new AggregateError(this.hookErrors),
    });
    this.done.reject(error);
  }

  view(refs: Record<string, number>): Outputs {
    const outputs = new Map<Task<unknown>, unknown>();
    for (const [name, ref] of Object.entries(refs)) {
      const task = this.tasks.get(name);
      if (!task) throw new Error("Unknown output task");
      outputs.set(task, this.value(ref));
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

export interface SessionOptions {
  runtime?: string | undefined;
  policy?: Policy;
  repository?: string;
  lanes?: Record<string, number>;
  onBeforeAttempt?: (event: Attempt) => void | Promise<void>;
  onAttemptCompleted?: (event: CompletedAttempt) => void | Promise<void>;
  onAttemptSettled?: (event: SettledAttempt) => void;
}

function validateLimits(bounds: StreamLimits) {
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

export class Session implements AsyncDisposable {
  readonly workspace = workspace(operation => this.#workspace(operation, null));
  readonly #child: ChildProcessWithoutNullStreams;
  readonly #pending = new Map<number, Pending>();
  readonly #outbox: { id: number; data: Buffer; offset: number; reply: boolean }[] = [];
  #queuedBytes = 0;
  #replyBytes = 0;
  #stall?: NodeJS.Timeout;
  readonly #runs = new Map<number, Callbacks>();
  readonly #draining = new Set<Callbacks>();
  readonly #transfers = new Map<number, { total: number; used: number; parts: Buffer[] }>();
  readonly #exited = Promise.withResolvers<void>();
  #id = 0;
  #closing?: Promise<void>;
  #failure?: Error;
  readonly #before: SessionOptions["onBeforeAttempt"];
  readonly #completed: SessionOptions["onAttemptCompleted"];
  readonly #settled: SessionOptions["onAttemptSettled"];
  #settlements = false;
  #limits!: StreamLimits;
  #tail = Buffer.alloc(0);

  private constructor(binary: string, options: SessionOptions) {
    this.#before = options.onBeforeAttempt;
    this.#completed = options.onAttemptCompleted;
    this.#settled = options.onAttemptSettled;
    if (!isAbsolute(binary)) throw new Error("Expected an absolute runtime path");
    const child = this.#child = spawn(binary, ["serve"]);
    const fail = (error: Error) => this.#fail(error);
    child.on("error", fail);
    child.stdin.on("error", fail);
    child.stdin.on("drain", () => this.#write());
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
        this.#fail(new Error("Invalid runtime stream", { cause }));
      }
    });
    child.once("close", (code, signal) => {
      clearTimeout(this.#stall);
      if (!this.#closing || code !== 0 || used || this.#pending.size || this.#runs.size || this.#transfers.size) {
        this.#fail(new Error(`Runtime exited (${signal ?? code}): ${this.#tail}`));
      }
      this.#exited.resolve();
    });
  }

  static async open(options: SessionOptions = {}): Promise<Session> {
    if (!options || typeof options !== "object" || Array.isArray(options)) throw new TypeError("Expected session options");
    if ("snapshotBytes" in options) throw new TypeError("Session snapshots are no longer supported");
    for (const hook of [options.onBeforeAttempt, options.onAttemptCompleted, options.onAttemptSettled]) {
      if (hook !== undefined && typeof hook !== "function") throw new TypeError("Expected an attempt hook function");
    }
    const { runtime, policy, repository, lanes } = options;
    if (lanes) portable(lanes);
    const session = new Session(runtime ?? fileURLToPath(import.meta.resolve("@cadre-dev/runtime-linux-x64-gnu")), options);
    const timer = setTimeout(() => session.#fail(new Error("Runtime hello timed out")), 5000);
    try {
      const hello = await session.#send({
        ...session.#header(), method: "runtime.hello",
        params: { protocolVersion, policy: policy ?? null, repository: repository ?? null,
          lanes: lanes ?? null },
      });
      if (hello.protocolVersion !== protocolVersion || hello.maxFrameBytes !== limit ||
          !hello.capabilities?.includes("tasks") || (lanes && !hello.capabilities.includes("lanes")) ||
          (session.#completed && !hello.capabilities.includes("attemptHooks")) ||
          (session.#settled && !hello.capabilities.includes("attemptSettled")) ||
          (policy && !hello.capabilities.includes("sandbox")) ||
          (repository && !hello.capabilities.includes("workspace"))) {
        throw new Error("Incompatible runtime");
      }
      session.#limits = validateLimits(hello.streamLimits);
      session.#settlements = hello.capabilities.includes("attemptSettled");
      return session;
    } catch (error) {
      session.#child.kill("SIGKILL");
      await session.#exited.promise;
      throw error;
    } finally {
      clearTimeout(timer);
    }
  }

  use(lease: Info) {
    return this.#use(lease.leaseId, null);
  }

  #use(leaseId: string, invocation: number | null) {
    if (!leaseId) throw new Error("Missing workspace lease");
    const apply = (operation: Operation) => this.#workspace(operation, invocation, leaseId);
    return {
      verify: () => this.#verify(invocation, leaseId),
      exec: (launch: Launch, signal?: AbortSignal) => this.#process(launch, null, invocation, signal, leaseId),
      agent: (launch: Launch, agent: Agent, options: { signal?: AbortSignal } = {}) =>
        this.#agent(launch, agent, invocation, options.signal, leaseId),
      inspect: () => apply({ action: "inspect" }),
      diff: () => apply({ action: "diff" }),
      commit: (message: string, expectedHead: string) => apply({ action: "commit", expectedHead, message }),
      publish: (branch: string, expectedHead: string) => apply({ action: "publish", branch, expectedHead }),
      release: () => this.#workspace({ action: "release" }, null, leaseId),
    };
  }

  verify() {
    return this.#verify(null, null);
  }

  async #verify(invocation: number | null, leaseId: string | null) {
    const result = await this.#send({ ...this.#header(), method: "sandbox.verify", params: { invocation, leaseId } });
    if (!result.execution?.proof || (result.invocation ?? null) !== invocation) throw new Error("Missing confinement proof");
    return result.execution;
  }

  async #workspace(operation: Operation, invocation: number | null, leaseId: string | null = null, signal?: AbortSignal) {
    signal?.throwIfAborted();
    const { workspace } = await this.#send({ ...this.#header(), method: "workspace.apply",
      params: { operation, invocation, leaseId } });
    if (!workspace) throw new Error("Missing workspace result");
    if (signal?.aborted && (operation.action === "checkout" || operation.action === "private")) {
      // A cancelled invocation cannot submit cleanup work. Release the undelivered lease on the session.
      await this.use(workspace).release();
      signal.throwIfAborted();
    }
    return Object.freeze(workspace);
  }

  async #check(commands: readonly Launch[], invocation: number, leaseId: string | null, options: CheckOptions = {}) {
    const result = await this.#send({ ...this.#header(), method: "sandbox.check",
      params: { commands: [...commands], invocation, leaseId,
        policies: [...options.policies ?? []], advisory: [...options.advisory ?? []] } });
    if (!result.verification || result.invocation !== invocation) throw new Error("Unexpected verification result");
    if (result.verification.errorCode != null) throw new VerificationError(result.verification);
    return result.verification;
  }

  exec(launch: Launch, signal?: AbortSignal) {
    return this.#process(launch, null, null, signal);
  }

  agent(launch: Launch, agent: Agent, options: { signal?: AbortSignal } = {}) {
    return this.#agent(launch, agent, null, options.signal);
  }

  async #agent(launch: Launch, agent: Agent, invocation: number | null, signal?: AbortSignal,
               leaseId: string | null = null): Promise<AgentResult> {
    if (agent.output?.mode === "json") {
      agent = { ...agent, output: { ...agent.output, schema: schemaForWire(agent.output.schema) } };
    }
    if (agent.output) portable(agent.output, 49);
    const execution = await this.#process(launch, agent, invocation, signal, leaseId);
    const outcome = execution.report.agent;
    if (!outcome || execution.report.status !== "completed" || outcome.output?.mode !== agent.output?.mode ||
        (agent.transcript != null && (!outcome.transcript?.complete || outcome.transcript.id !== agent.transcript))) {
      throw new AgentError(execution);
    }
    const output = outcome.output?.value;
    return { ...execution, output, decode<T>(decode: (value: unknown) => T) {
      try { return decode(output); }
      catch (cause) { throw new AgentError(execution, cause); }
    } };
  }

  async #process(launch: Launch, agent: Agent | null, invocation: number | null,
                 signal?: AbortSignal, leaseId: string | null = null): Promise<Execution> {
    signal?.throwIfAborted();
    const header = this.#header();
    const request: Request = agent
      ? { ...header, method: "agent.run", params: { launch, agent, invocation, leaseId } }
      : { ...header, method: "sandbox.exec", params: { launch, invocation, leaseId } };
    const abort = () => {
      if (!this.#closing && this.#pending.has(header.id)) {
        this.#send({ ...this.#header(), method: "runtime.stop", params: { requestId: header.id } })
          .catch(error => this.#fail(error));
      }
    };
    signal?.addEventListener("abort", abort, { once: true });
    try {
      const result = await this.#send(request);
      if (!result.execution || (result.invocation ?? null) !== invocation) throw new Error("Unexpected process result");
      const stdout = Buffer.from(result.stdout, "base64"), stderr = Buffer.from(result.stderr, "base64");
      if ([stdout, stderr].some(data => data.length > this.#limits.captureBytes)) throw new Error("Invalid command capture");
      return { report: result.execution, invocation, stdout, stderr };
    } finally {
      signal?.removeEventListener("abort", abort);
    }
  }

  async plan(tasks: readonly Task<unknown>[]) {
    const { plan } = await this.#send({ ...this.#header(), method: "graph.plan", params: { tasks: lower(tasks) } });
    if (!plan) throw new Error("Missing graph plan");
    return plan;
  }

  async runSlot<T>(callback: Callback<T>, options: {
    lane?: string; weight?: number; priority?: number; signal?: AbortSignal; context?: unknown;
  } = {}): Promise<T> {
    const { lane = "default", weight = 1, ...run } = options;
    const slot = task("slot", callback, [], { lane, weight });
    const { result } = await this.start([slot], run);
    return (await result).output(slot);
  }

  async start(tasks: readonly Task<unknown>[], options: {
    priority?: number; signal?: AbortSignal; loops?: readonly VerificationLoop[]; context?: unknown;
  } = {}) {
    if (this.#closing) throw new Error("Session is closing");
    if ("durable" in options) throw new TypeError("Durable runs are no longer supported");
    const { priority = 0, signal } = options;
    signal?.throwIfAborted();
    const run = new Callbacks(tasks, signal, options.context);
    const loops = (options.loops ?? []).map(({ body, repair, maxIterations }) => {
      if (typeof repair?.id !== "string" || typeof repair.run !== "function" || "callback" in repair) {
        throw new TypeError("Expected a named repair callback { id, run }, not a task");
      }
      run.repairs.set(repair.id, repair.run);
      return { body: body.id, repair: repair.id, maxIterations };
    });
    const { handleId } = await this.#send({
      ...this.#header(), method: "graph.start",
      params: { priority, awaitCompletion: Boolean(this.#completed), loops, tasks: lower(tasks),
        ...((this.#settled || (loops.length && this.#settlements)) && { observeAttempts: true }) },
    }, run);
    if (handleId === undefined) throw new Error("Missing run handle");
    if (signal && this.#runs.has(handleId)) {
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
    const control = async (method: "graph.pause" | "graph.resume") => {
      await this.#send({ ...this.#header(), method, params: { handleId } });
    };
    return { result: run.done.promise, get hookErrors(): readonly unknown[] { return run.hookErrors; },
      pause: () => control("graph.pause"), resume: () => control("graph.resume") };
  }

  #header() {
    return { kind: "request" as const, id: ++this.#id };
  }

  #encode(request: Request) {
    const json = JSON.stringify(request);
    if (Buffer.byteLength(json) > (this.#limits?.logicalBytes ?? limit - 1)) throw new Error("Request exceeds logical budget");
    return Buffer.from(json);
  }

  async #send(request: Request, run?: Callbacks): Promise<ResultBody> {
    if (this.#failure) throw this.#failure;
    if (this.#closing && request.method !== "runtime.close") throw new Error("Session is closing");
    return this.#enqueue(request, this.#encode(request), run);
  }

  #enqueue(request: Request, data: Buffer, run?: Callbacks): Promise<ResultBody> {
    const reply = request.method === "runtime.hello" ? false : this.#checkQueue(request, data.length);
    const pending: Pending = Promise.withResolvers<ResultBody>();
    if (run) pending.run = run;
    this.#pending.set(request.id, pending);
    if (reply) this.#replyBytes += data.length;
    else this.#queuedBytes += data.length;
    this.#outbox.push({ id: request.id, data, offset: 0, reply });
    if (!this.#child.stdin.writableNeedDrain) this.#write();
    return pending.promise;
  }

  #checkQueue(request: Request, bytes: number) {
    const { admissionMethods, replyMethods, admissionPending, maxPending, maxGrants, logicalBytes, inFlightBytes } = this.#limits;
    const release = request.method === "workspace.apply" && request.params.operation.action === "release";
    const admission = admissionMethods.includes(request.method) && !release;
    const reply = replyMethods.includes(request.method);
    // Allow one oversized admission on an idle pipe. Reserve a control window and one reply per grant.
    const total = this.#queuedBytes + this.#replyBytes + this.#child.stdin.writableLength;
    const pressured = this.#pending.size >= admissionPending || (total > 0 && total + bytes > inFlightBytes);
    const full = reply ? this.#replyBytes + bytes > maxGrants * logicalBytes
      : this.#queuedBytes + bytes > Math.max(logicalBytes, inFlightBytes) + Math.max(limit, inFlightBytes);
    if (full || this.#pending.size >= maxPending || (admission && pressured)) {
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
          const bytes = data.subarray(offset, offset + this.#limits.chunkBytes);
          const part: Chunk = { kind: "chunk", transfer: id, total: data.length, offset, base64: bytes.toString("base64") };
          frame = JSON.stringify(part) + "\n";
          item.offset += bytes.length;
        }
        if (item.offset === data.length) {
          this.#outbox.shift();
          if (item.reply) this.#replyBytes -= data.length;
          else this.#queuedBytes -= data.length;
        }
        if (!this.#child.stdin.write(frame)) {
          this.#stall = setTimeout(() => this.#fail(new Error("Runtime writer stalled")), 5000);
          return;
        }
      }
    } catch (error) {
      this.#fail(new Error("Runtime write failed", { cause: error }));
    }
  }

  #chunk(chunk: Chunk, decoder: TextDecoder) {
    const { transfer, total, offset } = chunk;
    const partial = this.#transfers.get(transfer) ?? { total, used: 0, parts: [] };
    const data = Buffer.from(chunk.base64, "base64");
    if (!Number.isSafeInteger(total) || total < limit || total > this.#limits.logicalBytes ||
        !Number.isSafeInteger(transfer) || partial.total !== total || offset !== partial.used ||
        data.length !== Math.min(this.#limits.chunkBytes, total - offset) ||
        data.toString("base64") !== chunk.base64 || this.#transfers.size > 128) throw new Error("Invalid output chunk");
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
      case "build":
        this.#build(handleId, run, event).catch(error => this.#fail(error));
        break;
      case "assemble":
        run.values.set(event.reference, Object.fromEntries(
          Object.entries(event.entries).map(([key, ref]) => [key, run.value(ref)]),
        ));
        break;
      case "invoke":
        this.#invoke(handleId, run, event).catch(error => this.#fail(error));
        break;
      case "attemptCompleted": {
        const hook = this.#complete(handleId, run, event.invocation);
        run.hooks.add(hook);
        hook.catch(error => this.#fail(error)).finally(() => {
          run.hooks.delete(hook);
          if (!run.hooks.size && this.#draining.delete(run)) run.cancelled();
        });
        break;
      }
      case "attemptSettled": {
        run.completions.delete(event.invocation);
        if (event.status !== "success") run.values.delete(event.invocation);
        if (!this.#settled) break;
        const attempt = run.attempts.get(event.invocation);
        if (!attempt) throw new Error("Unexpected attempt settlement");
        run.attempts.delete(event.invocation);
        const warn = (cause: unknown) => process.emitWarning(new Error("Attempt observer failed", { cause }));
        try {
          const notification = this.#settled({ ...attempt, status: event.status, message: event.message ?? undefined });
          Promise.resolve(notification).catch(warn);
        } catch (cause) {
          warn(cause);
        }
        break;
      }
      case "cancel": {
        const active = run.active.get(event.invocation);
        if (!active) throw new Error("Unknown invocation");
        active.abort();
        break;
      }
      case "finish": {
        const outcome = event.outcome;
        run.detach?.();
        if (outcome.status === "completed") run.done.resolve(run.view(outcome.outputs));
        else if (outcome.status === "failed") {
          const source = outcome.invocation ?? outcome.builder;
          const cause = source != null ? run.causes.get(source) : undefined;
          run.done.reject(new Error(outcome.message, { cause }));
        } else if (outcome.status === "cancelled") {
          if (run.hooks.size) this.#draining.add(run);
          else run.cancelled();
        } else throw new Error("Unknown outcome");
        run.completions.clear();
        run.values.clear();
        this.#runs.delete(handleId);
        break;
      }
      default: throw new Error("Unknown runtime action");
    }
  }

  async #build(handleId: number, run: Callbacks, { expansion, source }: Extract<Action, { type: "build" }>) {
    const build = run.tasks.get(expansion)?.build;
    if (!build) throw new Error("Unknown expansion");
    const value = run.value(source);
    const request: Request = { ...this.#header(), method: "graph.built",
      params: { handleId, expansion, tasks: [], error: null } };
    let data: Buffer;
    try {
      const children = build(value);
      request.params.tasks = lower(children);
      data = this.#encode(request);
      for (const child of children) {
        if (!run.tasks.has(child.id)) run.tasks.set(child.id, child);
      }
    } catch (cause) {
      run.causes.set(expansion, cause);
      request.params.tasks = [];
      request.params.error = "expansion builder failed";
      data = this.#encode(request);
    }
    if (!this.#closing && !this.#failure) await this.#enqueue(request, data);
  }

  async #complete(handleId: number, run: Callbacks, invocation: number) {
    const event = run.completions.get(invocation);
    if (!this.#completed || !event) throw new Error("Unexpected attempt completion");
    run.completions.delete(invocation);
    let success = false;
    try {
      await this.#completed(event);
      success = true;
    } catch (cause) {
      run.hookErrors.push(cause);
      run.causes.set(invocation, cause);
    }
    if (!this.#closing && !this.#failure) {
      await this.#send({ ...this.#header(), method: "graph.acknowledge", params: { handleId, invocation, success } });
    }
  }

  async #invoke(handleId: number, run: Callbacks, event: Extract<Action, { type: "invoke" }>) {
    const callback = run.tasks.get(event.callback)?.callback ?? run.repairs.get(event.callback);
    if (!callback) throw new Error("Unknown callback");
    const controller = new AbortController();
    const { invocation, completion } = event;
    if (!["native", "portable", "ignore"].includes(completion)) throw new Error("Unknown completion mode");
    if (run.active.has(invocation)) throw new Error("Duplicate invocation");
    run.active.set(invocation, controller);
    const attempt = Object.freeze({ context: run.context, handleId, invocation, task: event.task, callback: event.callback,
      ...(event.parentExpansion != null && { parentExpansion: event.parentExpansion }),
      iteration: event.iteration ?? 1, retry: event.retry });
    if (this.#settled) run.attempts.set(invocation, attempt);
    const ctx: Context = { ...run.view(event.bindings), signal: controller.signal, attempt,
      iteration: event.iteration ?? 1, failures: event.failures ?? [], retry: event.retry,
      exec: launch => this.#process(launch, null, invocation),
      agent: (launch, agent) => this.#agent(launch, agent, invocation),
      check: (commands, options) => this.#check(commands, invocation, null, options),
      workspace: workspace(operation => this.#workspace(operation, invocation, null, controller.signal)),
      use: ({ leaseId }) => ({
        ...this.#use(leaseId, invocation),
        check: (commands, options) => this.#check(commands, invocation, leaseId, options),
      }),
    };
    let error: string | null = null;
    let output: Completion | null = null;
    try {
      await Promise.resolve();
      if (this.#closing) return;
      run.signal?.throwIfAborted();
      controller.signal.throwIfAborted();
      if (this.#before) {
        await this.#before(attempt);
        if (this.#closing) return;
        run.signal?.throwIfAborted();
        controller.signal.throwIfAborted();
      }
      const value = await callback(ctx);
      if (completion === "portable") {
        output = { value: portableCopy(value) };
      }
      if (output && Buffer.byteLength(JSON.stringify(output)) > this.#limits.logicalBytes - limit) {
        throw new Error("Output exceeds negotiated budget");
      }
      if (completion !== "ignore") run.values.set(invocation, output ? output.value : value);
      if (this.#completed) {
        run.completions.set(invocation, { ...attempt, output: output ? structuredClone(output.value) : run.values.get(invocation) });
      }
    } catch (cause) {
      run.causes.set(invocation, cause);
      output = null;
      error = `Callback ${event.callback} failed`;
    }
    if (!this.#closing && !this.#failure) {
      const cause = run.causes.get(invocation);
      const agentFailure = cause instanceof AgentError && cause.execution.invocation === invocation;
      await this.#send({ ...this.#header(), method: "graph.respond", params: { handleId, invocation, error, output, agentFailure } });
      run.active.delete(invocation);
    }
  }

  #fail(error: Error) {
    if (this.#failure) return;
    this.#failure = error;
    clearTimeout(this.#stall);
    this.#outbox.length = 0;
    this.#queuedBytes = this.#replyBytes = 0;
    for (const pending of this.#pending.values()) pending.reject(error);
    for (const run of this.#runs.values()) {
      run.detach?.();
      for (const active of run.active.values()) {
        active.abort();
      }
      run.done.reject(error);
    }
    this.#pending.clear();
    this.#runs.clear();
    for (const run of this.#draining) run.done.reject(error);
    this.#draining.clear();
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
      await Promise.allSettled(Array.from(this.#draining, run => run.done.promise));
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
