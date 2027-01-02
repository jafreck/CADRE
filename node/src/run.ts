import type { Action, Completion, Decision, Request } from "./wire.ts";
import type { Context, Execution, SessionOptions } from "./cadre.ts";
import { limit, type Transport } from "./transport.ts";
import { portableCopy } from "./portable.ts";
import { bindOutput, lower, mapKey, task, type Callback, type LoopResult, type Outputs, type Task } from "./tasks.ts";

type Decide = Extract<Action, { type: "decide" }>;
type Build = Extract<Action, { type: "build" }>;
type Scope = Map<string, ScopedTask>;

interface ScopedTask {
  definition: Task<unknown>;
  selected?: string | null;
  iterations?: LoopResult["iterations"];
}

function synchronous<T>(value: T): T {
  if (value instanceof Promise) {
    // A rejected async builder must not become an unhandled rejection in the host.
    value.catch(() => {});
    throw new TypeError("Expected a synchronous graph builder or predicate");
  }
  return value;
}

function predicate(value: boolean) {
  if (typeof synchronous(value) !== "boolean") throw new TypeError("Loop predicates must return a boolean");
  return value;
}

export interface Attempt {
  readonly context: unknown;
  readonly handleId: number;
  readonly invocation: number;
  readonly task: string;
  readonly scope: number;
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
  readonly #scopes = new Map<number, Scope>();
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
    this.#scopes.set(0, new Map(tasks.map(definition => [definition.id, { definition }])));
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

  #scope(id: number): Scope {
    const scope = this.#scopes.get(id);
    if (!scope) throw new Error("Unknown task scope");
    return scope;
  }

  #entries(refs: Record<string, number>): Record<string, unknown> {
    return Object.fromEntries(Object.entries(refs).map(([key, ref]) => [key, this.value(ref)]));
  }

  #view(scope: Scope, refs: Record<string, number>): Outputs {
    const outputs = new Map<Task<unknown>, unknown>();
    for (const [name, ref] of Object.entries(refs)) {
      const task = scope.get(name);
      if (!task) throw new Error("Unknown output task");
      bindOutput(outputs, task.definition, this.value(ref));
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
      case "decide":
        this.#build(handleId, event).catch(error => this.#transport.fail(error));
        break;
      case "assemble": {
        const expansion = this.#scope(event.scope ?? 0).get(event.expansion);
        if (!expansion?.definition.build) throw new Error("Unknown expansion");
        const { dependencies, scoped } = expansion.definition;
        this.values.set(event.reference, scoped
          ? Array.from({ length: Object.keys(event.entries).length }, (_, i) =>
            this.value(event.entries[mapKey(dependencies[0]!.id, i)]!))
          : this.#entries(event.entries));
        break;
      }
      case "resolved": {
        const control = this.#scope(event.scope).get(event.task);
        if (!control?.definition.control) throw new Error("Unknown control task");
        const { reason } = event;
        this.values.set(event.reference, reason === "selected" || reason === "skip"
          ? { selected: control.selected, outputs: this.#entries(event.entries) }
          : { iterations: control.iterations, reason });
        break;
      }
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
        if (event.status !== "failed") this.causes.delete(event.invocation);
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
        if (outcome.status === "completed") this.done.resolve(this.#view(this.#scope(0), outcome.outputs));
        else if (outcome.status === "failed") {
          const source = outcome.invocation ?? outcome.builder;
          const cause = source != null ? this.causes.get(source) : undefined;
          this.done.reject(new Error(outcome.message, { cause }));
        } else if (outcome.status === "cancelled") {
          if (this.hooks.size) this.#transport.draining.add(this);
          else this.cancelled();
        } else throw new Error("Unknown outcome");
        this.completions.clear();
        this.causes.clear();
        this.repairs.clear();
        this.values.clear();
        this.#scopes.clear();
        this.#transport.runs.delete(handleId);
        break;
      }
      default: throw new Error("Unknown runtime action");
    }
  }

  #decide(node: ScopedTask, event: Decide, outputs: Outputs): { decision: Decision; children: readonly Task<unknown>[] } {
    const { control, dependencies } = node.definition;
    if (!control) throw new Error("Expected a control task");
    if (control.kind === "branch") {
      const choice = synchronous(control.select(outputs));
      const selected = typeof choice === "boolean" ? (choice ? "then" : "else") : choice;
      node.selected = selected;
      if (selected === null) return { decision: "skip", children: [] };
      if (typeof selected !== "string" || !Object.hasOwn(control.cases, selected)) {
        throw new Error("Unknown branch case");
      }
      return { decision: "run", children: control.cases[selected]! };
    }

    const { body, options } = control;
    const { iteration, failure } = event;
    const iterations = node.iterations ??= [];
    if (failure != null) {
      const { recover } = options;
      if (!recover || event.atLimit) throw new Error("Unexpected recovery request");
      let id = "recover";
      for (let i = 1; Object.hasOwn(event.bindings, id); i++) id = `recover${i}`;
      return { decision: "recover", children: [task(id, ctx => {
        const cause = this.causes.has(failure) ? this.causes.get(failure) : new Error("Loop body failed");
        this.causes.delete(failure);
        return recover(ctx, cause);
      }, dependencies)] };
    }
    if (event.previous) {
      const previous = this.#entries(event.previous);
      iterations.push(previous);
      if (options.until && predicate(options.until({ ...outputs, iteration: iteration - 1, previous }))) {
        return { decision: "until", children: [] };
      }
    }
    if (event.atLimit) return { decision: "exhausted", children: [] };
    const state = { ...outputs, iteration, previous: iterations.at(-1) };
    if (options.while && !predicate(options.while(state))) return { decision: "while", children: [] };
    return { decision: "run", children: typeof body === "function" ? body(state) : body };
  }

  async #build(handleId: number, event: Build | Decide) {
    if (this.signal?.aborted || this.#transport.closing) return;
    const expansion = event.type === "build" ? event.expansion : event.task;
    const scope = this.#scope(event.scope ?? 0);
    const node = scope.get(expansion);
    if (!node) throw new Error("Unknown builder");
    const request: Request = { ...this.#transport.header(), method: "graph.built",
      params: { handleId, expansion, childScope: event.childScope ?? event.scope ?? 0, tasks: [], error: null } };
    let data: Buffer;
    try {
      let children: readonly Task<unknown>[];
      if (event.type === "decide") {
        const result = this.#decide(node, event, this.#view(scope, event.bindings));
        request.params.decision = result.decision;
        children = result.children;
      } else {
        if (!node.definition.build) throw new Error("Expected an expansion");
        children = node.definition.build(this.value(event.source));
      }
      request.params.tasks = lower(synchronous(children));
      data = this.#transport.encode(request);
      let target = scope;
      if (children.length && event.childScope != null && event.childScope !== (event.scope ?? 0)) {
        target = new Map();
        const imports = event.type === "decide" ? Object.keys(event.bindings) : [node.definition.dependencies[0]!.id];
        for (const name of imports) target.set(name, scope.get(name)!);
        this.#scopes.set(event.childScope, target);
      }
      for (const definition of children) if (!target.has(definition.id)) target.set(definition.id, { definition });
    } catch (cause) {
      this.causes.set(expansion, cause);
      request.params.tasks = [];
      delete request.params.decision;
      request.params.error = event.type === "build" ? "expansion builder failed" : "control builder failed";
      data = this.#transport.encode(request);
    }
    if (!this.signal?.aborted && !this.#transport.closing && !this.#transport.failure) {
      await this.#transport.enqueue(request, data);
    }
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
    const scope = this.#scope(event.scope ?? 0);
    const callback = scope.get(event.callback)?.definition.callback ?? this.repairs.get(event.callback);
    if (!callback) throw new Error("Unknown callback");
    const controller = new AbortController();
    const { invocation, completion } = event;
    if (!["native", "portable", "ignore"].includes(completion)) throw new Error("Unknown completion mode");
    if (this.active.has(invocation)) throw new Error("Duplicate invocation");
    this.active.set(invocation, controller);
    const attempt = Object.freeze({ context: this.context, handleId, invocation, task: event.task, callback: event.callback,
      ...(event.parentExpansion != null && { parentExpansion: event.parentExpansion }),
      scope: event.scope ?? 0, iteration: event.iteration ?? 1, retry: event.retry });
    if (this.#options.onAttemptSettled) this.attempts.set(invocation, attempt);
    const ctx: Context = { ...this.#view(scope, event.bindings), signal: controller.signal, attempt,
      failures: event.failures ?? [],
      ...this.#operations(invocation, controller.signal),
    };
    let error: string | null = null;
    let output: Completion | null = null;
    let approving = false;
    try {
      await Promise.resolve();
      if (this.#transport.closing) return;
      this.signal?.throwIfAborted();
      controller.signal.throwIfAborted();
      if (this.#options.onBeforeAttempt) {
        approving = true;
        await this.#options.onBeforeAttempt(attempt);
        approving = false;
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
      await this.#transport.send({ ...this.#transport.header(), method: "graph.respond",
        params: { handleId, invocation, error, output, agentFailure, ...(approving && { approvalFailed: true }) } });
      this.active.delete(invocation);
    }
  }
}
