import type { Action, Completion, Request, RetryPolicy, Task as TaskDefinition } from "./wire.ts";
import type { Context, Execution, SessionOptions } from "./cadre.ts";
import { limit, type Transport } from "./transport.ts";
import { portable, portableCopy } from "./portable.ts";

export type Callback<T> = (ctx: Context) => T | Promise<T>;

export function schemaForWire(schema: Record<string, unknown>) {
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

export function lower(tasks: readonly Task<unknown>[]): TaskDefinition[] {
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

export class AgentError extends Error {
  readonly execution: Execution;
  constructor(execution: Execution, cause?: unknown) {
    super(execution.report.agent?.errorCode ?? (cause ? "RESULT_DECODE_FAILED" : execution.report.status), { cause });
    this.execution = execution;
  }
}

type Operations = Pick<Context, "exec" | "agent" | "check" | "workspace" | "use">;

export class Callbacks {
  readonly #transport: Transport;
  readonly #options: SessionOptions;
  readonly #operations: (invocation: number, signal: AbortSignal) => Operations;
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

  constructor(tasks: readonly Task<unknown>[], signal: AbortSignal | undefined, context: unknown,
              transport: Transport, options: SessionOptions, operations: (invocation: number, signal: AbortSignal) => Operations) {
    this.#transport = transport;
    this.#options = options;
    this.#operations = operations;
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

  event(handleId: number, event: Action) {
    switch (event.type) {
      case "build":
        this.#build(handleId, event).catch(error => this.#transport.fail(error));
        break;
      case "assemble":
        this.values.set(event.reference, Object.fromEntries(
          Object.entries(event.entries).map(([key, ref]) => [key, this.value(ref)]),
        ));
        break;
      case "invoke":
        this.#invoke(handleId, event).catch(error => this.#transport.fail(error));
        break;
      case "attemptCompleted": {
        const hook = this.#complete(handleId, event.invocation);
        this.hooks.add(hook);
        hook.catch(error => this.#transport.fail(error)).finally(() => {
          this.hooks.delete(hook);
          if (!this.hooks.size && this.#transport.draining.delete(this)) this.cancelled();
        });
        break;
      }
      case "attemptSettled": {
        this.completions.delete(event.invocation);
        if (event.status !== "success") this.values.delete(event.invocation);
        if (!this.#options.onAttemptSettled) break;
        const attempt = this.attempts.get(event.invocation);
        if (!attempt) throw new Error("Unexpected attempt settlement");
        this.attempts.delete(event.invocation);
        const warn = (cause: unknown) => process.emitWarning(new Error("Attempt observer failed", { cause }));
        try {
          const notification = this.#options.onAttemptSettled({ ...attempt, status: event.status, message: event.message ?? undefined });
          Promise.resolve(notification).catch(warn);
        } catch (cause) {
          warn(cause);
        }
        break;
      }
      case "cancel": {
        const active = this.active.get(event.invocation);
        if (!active) throw new Error("Unknown invocation");
        active.abort();
        break;
      }
      case "finish": {
        const outcome = event.outcome;
        this.detach?.();
        if (outcome.status === "completed") this.done.resolve(this.view(outcome.outputs));
        else if (outcome.status === "failed") {
          const source = outcome.invocation ?? outcome.builder;
          const cause = source != null ? this.causes.get(source) : undefined;
          this.done.reject(new Error(outcome.message, { cause }));
        } else if (outcome.status === "cancelled") {
          if (this.hooks.size) this.#transport.draining.add(this);
          else this.cancelled();
        } else throw new Error("Unknown outcome");
        this.completions.clear();
        this.values.clear();
        this.#transport.runs.delete(handleId);
        break;
      }
      default: throw new Error("Unknown runtime action");
    }
  }

  async #build(handleId: number, { expansion, source }: Extract<Action, { type: "build" }>) {
    const build = this.tasks.get(expansion)?.build;
    if (!build) throw new Error("Unknown expansion");
    const value = this.value(source);
    const request: Request = { ...this.#transport.header(), method: "graph.built",
      params: { handleId, expansion, tasks: [], error: null } };
    let data: Buffer;
    try {
      const children = build(value);
      request.params.tasks = lower(children);
      data = this.#transport.encode(request);
      for (const child of children) {
        if (!this.tasks.has(child.id)) this.tasks.set(child.id, child);
      }
    } catch (cause) {
      this.causes.set(expansion, cause);
      request.params.tasks = [];
      request.params.error = "expansion builder failed";
      data = this.#transport.encode(request);
    }
    if (!this.#transport.closing && !this.#transport.failure) await this.#transport.enqueue(request, data);
  }

  async #complete(handleId: number, invocation: number) {
    const event = this.completions.get(invocation);
    if (!this.#options.onAttemptCompleted || !event) throw new Error("Unexpected attempt completion");
    this.completions.delete(invocation);
    let success = false;
    try {
      await this.#options.onAttemptCompleted(event);
      success = true;
    } catch (cause) {
      this.hookErrors.push(cause);
      this.causes.set(invocation, cause);
    }
    if (!this.#transport.closing && !this.#transport.failure) {
      await this.#transport.send({ ...this.#transport.header(), method: "graph.acknowledge", params: { handleId, invocation, success } });
    }
  }

  async #invoke(handleId: number, event: Extract<Action, { type: "invoke" }>) {
    const callback = this.tasks.get(event.callback)?.callback ?? this.repairs.get(event.callback);
    if (!callback) throw new Error("Unknown callback");
    const controller = new AbortController();
    const { invocation, completion } = event;
    if (!["native", "portable", "ignore"].includes(completion)) throw new Error("Unknown completion mode");
    if (this.active.has(invocation)) throw new Error("Duplicate invocation");
    this.active.set(invocation, controller);
    const attempt = Object.freeze({ context: this.context, handleId, invocation, task: event.task, callback: event.callback,
      ...(event.parentExpansion != null && { parentExpansion: event.parentExpansion }),
      iteration: event.iteration ?? 1, retry: event.retry });
    if (this.#options.onAttemptSettled) this.attempts.set(invocation, attempt);
    const ctx: Context = { ...this.view(event.bindings), signal: controller.signal, attempt,
      failures: event.failures ?? [],
      ...this.#operations(invocation, controller.signal),
    };
    let error: string | null = null;
    let output: Completion | null = null;
    try {
      await Promise.resolve();
      if (this.#transport.closing) return;
      this.signal?.throwIfAborted();
      controller.signal.throwIfAborted();
      if (this.#options.onBeforeAttempt) {
        await this.#options.onBeforeAttempt(attempt);
        if (this.#transport.closing) return;
        this.signal?.throwIfAborted();
        controller.signal.throwIfAborted();
      }
      const value = await callback(ctx);
      if (completion === "portable") {
        output = { value: portableCopy(value) };
      }
      if (output && Buffer.byteLength(JSON.stringify(output)) > this.#transport.limits.logicalBytes - limit) {
        throw new Error("Output exceeds negotiated budget");
      }
      if (completion !== "ignore") this.values.set(invocation, output ? output.value : value);
      if (this.#options.onAttemptCompleted) {
        this.completions.set(invocation, { ...attempt, output: output ? structuredClone(output.value) : this.values.get(invocation) });
      }
    } catch (cause) {
      this.causes.set(invocation, cause);
      output = null;
      error = `Callback ${event.callback} failed`;
    }
    if (!this.#transport.closing && !this.#transport.failure) {
      const cause = this.causes.get(invocation);
      const agentFailure = cause instanceof AgentError && cause.execution.invocation === invocation;
      await this.#transport.send({ ...this.#transport.header(), method: "graph.respond", params: { handleId, invocation, error, output, agentFailure } });
      this.active.delete(invocation);
    }
  }
}
