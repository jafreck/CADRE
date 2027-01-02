import { resolveRuntime } from "./runtime.ts";
import type { Agent, CheckFailure, Info, Launch, Limits, Operation, Policy, PolicyCheck, Report, Request, Verification } from "./wire.ts";
import { portable } from "./portable.ts";
import { Callbacks, AgentError, type Attempt, type CompletedAttempt, type SettledAttempt } from "./run.ts";
import { lower, schemaForWire, task, type Callback, type Outputs, type Task, type VerificationLoop } from "./tasks.ts";
import { limit, Transport, validateLimits } from "./transport.ts";

export { AgentError, type Attempt, type CompletedAttempt, type SettledAttempt } from "./run.ts";
export { agentTask, branch, chain, commandTask, expand, loop, map, task, type BranchResult, type LoopOptions,
  type LoopResult, type LoopState, type Outputs, type Task, type TaskOptions, type VerificationLoop } from "./tasks.ts";
export { RuntimeError } from "./transport.ts";
export type { Agent, Info, Launch, Limits, Policy, RetryPolicy, Tool, Verification } from "./wire.ts";

const protocolVersion = 5;

function definition(tasks: readonly Task<unknown>[], loops: readonly VerificationLoop[] = []) {
  return { tasks: lower(tasks), loops: loops.map(({ body, repair, maxIterations }) => {
    if (typeof repair?.id !== "string" || typeof repair.run !== "function" || "callback" in repair) {
      throw new TypeError("Expected a named repair callback { id, run }, not a task");
    }
    return { body: body.id, repair: repair.id, maxIterations,
      ...(repair.lane !== undefined && { repairLane: repair.lane }) };
  }) };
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

export interface Context extends Outputs {
  readonly signal: AbortSignal;
  readonly attempt: Attempt;
  exec(launch: Launch): Promise<Execution>;
  agent(launch: Launch, agent: Agent): Promise<AgentResult>;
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

export class VerificationError extends Error {
  readonly verification: Verification;
  constructor(verification: Verification) {
    super(verification.errorCode ?? undefined);
    this.verification = verification;
  }
}

export interface SessionOptions {
  runtime?: string | undefined;
  policy?: Policy;
  repository?: string;
  lanes?: Record<string, number>;
  limits?: Limits;
  onBeforeAttempt?: (event: Attempt) => void | Promise<void>;
  onAttemptCompleted?: (event: CompletedAttempt) => void | Promise<void>;
  onAttemptSettled?: (event: SettledAttempt) => void;
}

export class Session implements AsyncDisposable {
  readonly workspace = workspace(operation => this.#workspace(operation, null));
  readonly #transport: Transport;
  readonly #options: SessionOptions;
  #settlements = false;

  private constructor(binary: string, options: SessionOptions) {
    this.#options = {
      ...(options.onBeforeAttempt && { onBeforeAttempt: options.onBeforeAttempt }),
      ...(options.onAttemptCompleted && { onAttemptCompleted: options.onAttemptCompleted }),
      ...(options.onAttemptSettled && { onAttemptSettled: options.onAttemptSettled }),
    };
    this.#transport = new Transport(binary);
  }

  #operations(invocation: number, signal: AbortSignal): Pick<Context, "exec" | "agent" | "check" | "workspace" | "use"> {
    return {
      exec: launch => this.#process(launch, null, invocation, signal),
      agent: (launch, agent) => this.#agent(launch, agent, invocation, signal),
      check: (commands, options) => this.#check(commands, invocation, null, options, signal),
      workspace: workspace(operation => this.#workspace(operation, invocation, null, signal)),
      use: ({ leaseId }) => ({
        ...this.#use(leaseId, invocation, signal),
        check: (commands, options) => this.#check(commands, invocation, leaseId, options, signal),
      }),
    };
  }

  static async open(options: SessionOptions = {}): Promise<Session> {
    if (!options || typeof options !== "object" || Array.isArray(options)) throw new TypeError("Expected session options");
    if ("snapshotBytes" in options) throw new TypeError("Session snapshots are no longer supported");
    for (const hook of [options.onBeforeAttempt, options.onAttemptCompleted, options.onAttemptSettled]) {
      if (hook !== undefined && typeof hook !== "function") throw new TypeError("Expected an attempt hook function");
    }
    const { runtime, policy, repository, lanes, limits } = options;
    if (lanes) portable(lanes);
    if (limits !== undefined) portable(limits);
    const session = new Session(runtime ?? resolveRuntime(), options);
    const timer = setTimeout(() => session.#transport.fail(new Error("Runtime hello timed out")), 5000);
    try {
      const hello = await session.#transport.send({
        ...session.#transport.header(), method: "runtime.hello",
        params: { protocolVersion, policy: policy ?? null, repository: repository ?? null,
          lanes: lanes ?? null, ...(limits !== undefined && { limits }) },
      });
      // Agent retries retire native errors even without a user observer.
      session.#settlements = !!(policy || session.#options.onAttemptSettled);
      if (hello.protocolVersion !== protocolVersion || hello.maxFrameBytes !== limit ||
          !hello.capabilities?.includes("tasks") || !hello.capabilities.includes("controlFlow") ||
          (lanes && !hello.capabilities.includes("lanes")) ||
          (session.#options.onAttemptCompleted && !hello.capabilities.includes("attemptHooks")) ||
          (session.#settlements && !hello.capabilities.includes("attemptSettled")) ||
          (policy && !hello.capabilities.includes("sandbox")) ||
          (repository && !hello.capabilities.includes("workspace"))) {
        throw new Error("Incompatible runtime");
      }
      session.#transport.limits = validateLimits(hello.streamLimits);
      return session;
    } catch (error) {
      session.#transport.child.kill("SIGKILL");
      await session.#transport.exited.promise;
      throw error;
    } finally {
      clearTimeout(timer);
    }
  }

  use(lease: Info) {
    return this.#use(lease.leaseId, null);
  }

  #use(leaseId: string, invocation: number | null, owner?: AbortSignal) {
    if (!leaseId) throw new Error("Missing workspace lease");
    const apply = (operation: Operation) => this.#workspace(operation, invocation, leaseId, owner);
    const combined = (signal?: AbortSignal) => owner && signal ? AbortSignal.any([owner, signal]) : owner ?? signal;
    return {
      verify: () => this.#verify(invocation, leaseId, owner),
      exec: (launch: Launch, signal?: AbortSignal) => this.#process(launch, null, invocation, combined(signal), leaseId),
      agent: (launch: Launch, agent: Agent, options: { signal?: AbortSignal } = {}) =>
        this.#agent(launch, agent, invocation, combined(options.signal), leaseId),
      inspect: () => apply({ action: "inspect" }),
      status: () => apply({ action: "status" }),
      discard: (expectedHead: string) => apply({ action: "discard", expectedHead }),
      stage: (expectedHead: string) => apply({ action: "stage", expectedHead }),
      diff: () => apply({ action: "diff" }),
      commit: (message: string, expectedHead: string, expectedTree?: string) =>
        apply({ action: "commit", expectedHead, message, ...(expectedTree !== undefined && { expectedTree }) }),
      publish: (branch: string, expectedHead: string) => apply({ action: "publish", branch, expectedHead }),
      release: () => this.#workspace({ action: "release" }, null, leaseId),
    };
  }

  verify() {
    return this.#verify(null, null);
  }

  async #verify(invocation: number | null, leaseId: string | null, signal?: AbortSignal) {
    const result = await this.#transport.send({ ...this.#transport.header(), method: "sandbox.verify", params: { invocation, leaseId } }, undefined, signal);
    if (!result.execution?.proof || (result.invocation ?? null) !== invocation) throw new Error("Missing confinement proof");
    return result.execution;
  }

  async #workspace(operation: Operation, invocation: number | null, leaseId: string | null = null, signal?: AbortSignal) {
    signal?.throwIfAborted();
    const { workspace } = await this.#transport.send({ ...this.#transport.header(), method: "workspace.apply",
      params: { operation, invocation, leaseId } }, undefined, signal);
    if (!workspace) throw new Error("Missing workspace result");
    if (signal?.aborted && (operation.action === "checkout" || operation.action === "private")) {
      // A cancelled invocation cannot submit cleanup work. Release the undelivered lease on the session.
      await this.use(workspace).release();
      signal.throwIfAborted();
    }
    return Object.freeze(workspace);
  }

  async #check(commands: readonly Launch[], invocation: number, leaseId: string | null, options: CheckOptions = {}, signal?: AbortSignal) {
    const result = await this.#transport.send({ ...this.#transport.header(), method: "sandbox.check",
      params: { commands: [...commands], invocation, leaseId,
        policies: [...options.policies ?? []], advisory: [...options.advisory ?? []] } }, undefined, signal);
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
    const header = this.#transport.header();
    const request: Request = agent
      ? { ...header, method: "agent.run", params: { launch, agent, invocation, leaseId } }
      : { ...header, method: "sandbox.exec", params: { launch, invocation, leaseId } };
    const abort = () => {
      if (!this.#transport.closing && this.#transport.pending.has(request.id)) {
        this.#transport.send({ ...this.#transport.header(), method: "runtime.stop", params: { requestId: request.id } })
          .catch(error => this.#transport.fail(error));
      }
    };
    signal?.addEventListener("abort", abort, { once: true });
    try {
      const result = await this.#transport.send(request, undefined, signal);
      if (!result.execution || (result.invocation ?? null) !== invocation) throw new Error("Unexpected process result");
      const stdout = Buffer.from(result.stdout, "base64"), stderr = Buffer.from(result.stderr, "base64");
      if ([stdout, stderr].some(data => data.length > this.#transport.limits.captureBytes)) throw new Error("Invalid command capture");
      return { report: result.execution, invocation, stdout, stderr };
    } finally {
      signal?.removeEventListener("abort", abort);
    }
  }

  async plan(tasks: readonly Task<unknown>[], options: { loops?: readonly VerificationLoop[] } = {}) {
    const { plan } = await this.#transport.send({ ...this.#transport.header(), method: "graph.plan", params: definition(tasks, options.loops) });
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
    if (this.#transport.closing) throw new Error("Session is closing");
    if ("durable" in options) throw new TypeError("Durable runs are no longer supported");
    const { priority = 0, signal } = options;
    signal?.throwIfAborted();
    const run = new Callbacks(tasks, signal, options.context, this.#transport, this.#options,
      (invocation, signal) => this.#operations(invocation, signal));
    const graph = definition(tasks, options.loops);
    for (const { repair } of options.loops ?? []) run.repairs.set(repair.id, repair.run);
    const { handleId } = await this.#transport.send({
      ...this.#transport.header(), method: "graph.start",
      params: { priority, awaitCompletion: Boolean(this.#options.onAttemptCompleted), ...graph,
        ...((this.#settlements || graph.loops.length) && { observeAttempts: true }) },
    }, run, signal);
    if (handleId === undefined) throw new Error("Missing run handle");
    if (signal && this.#transport.runs.has(handleId)) {
      const abort = () => {
        if (!this.#transport.closing) {
          this.#transport.send({ ...this.#transport.header(), method: "runtime.cancel", params: { handleId } })
            .catch(error => this.#transport.fail(error));
        }
      };
      run.detach = () => signal.removeEventListener("abort", abort);
      if (signal.aborted) abort();
      else signal.addEventListener("abort", abort, { once: true });
    }
    const control = async (method: "graph.pause" | "graph.resume") => {
      await this.#transport.send({ ...this.#transport.header(), method, params: { handleId } });
    };
    const hookErrors: readonly unknown[] = run.hookErrors;
    return { result: run.done.promise, hookErrors,
      pause: () => control("graph.pause"), resume: () => control("graph.resume") };
  }

  close() {
    return this.#transport.close();
  }

  [Symbol.asyncDispose]() {
    return this.close();
  }
}
