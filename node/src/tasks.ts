import type { Agent, Control, Launch, RetryPolicy, Task as TaskDefinition } from "./wire.ts";
import type { AgentResult, Context, Execution } from "./cadre.ts";
import { portable } from "./portable.ts";

export type Callback<T> = (ctx: Context) => T | Promise<T>;
type Tasks = readonly Task<unknown>[];

export interface Outputs {
  output<T>(task: Task<T>): T;
}

export interface BranchResult {
  selected: string | null;
  outputs: Record<string, unknown>;
}

export interface LoopState extends Outputs {
  readonly iteration: number;
  readonly previous: Record<string, unknown> | undefined;
}

export interface LoopResult {
  iterations: Record<string, unknown>[];
  reason: "while" | "until" | "exhausted";
}

export interface LoopOptions {
  maxIterations: number;
  dependencies?: Tasks;
  while?: (state: LoopState) => boolean;
  until?: (state: LoopState) => boolean;
  requireConvergence?: boolean;
  recover?: (ctx: Context, cause: unknown) => unknown;
}

export interface VerificationLoop {
  body: Task<unknown>;
  repair: { id: string; run: Callback<unknown>; lane?: string };
  maxIterations: number;
}

type Selector = (outputs: Outputs) => string | boolean | null;
type Body = Tasks | ((state: LoopState) => Tasks);
type ControlTask =
  | { kind: "branch"; select: Selector; cases: Record<string, Tasks> }
  | { kind: "loop"; body: Body; options: LoopOptions };

export interface Task<T> {
  readonly id: string;
  readonly callback: Callback<T> | null;
  readonly build?: (source: unknown) => Tasks;
  readonly scoped?: boolean;
  readonly control?: ControlTask;
  readonly dependencies: Tasks;
  readonly outputSchema: Record<string, unknown> | null;
  readonly lane: string;
  readonly weight: number;
  readonly retry?: RetryPolicy;
}

export interface TaskOptions {
  outputSchema?: Record<string, unknown>;
  lane?: string;
  weight?: number;
  retry?: RetryPolicy;
}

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

export function task<T>(
  id: string, callback: Callback<T>, dependencies: Tasks = [], options: TaskOptions = {},
): Task<T> & { readonly callback: Callback<T> } {
  const { lane = "default", weight = 1, retry } = options;
  const outputSchema = options.outputSchema ? schemaForWire(options.outputSchema) : null;
  if (retry) portable(retry);
  return Object.freeze({ id, callback, dependencies, outputSchema, lane, weight, ...(retry && { retry }) });
}

export function agentTask(
  id: string, launch: Launch, agent: Agent, dependencies: Tasks = [], options: Omit<TaskOptions, "outputSchema"> = {},
): Task<AgentResult> {
  return task(id, ctx => ctx.agent(launch, agent), dependencies, options);
}

/** Like ctx.exec, nonzero exits return an execution report rather than throwing. */
export function commandTask(
  id: string, launch: Launch, dependencies: Tasks = [], options: Omit<TaskOptions, "outputSchema"> = {},
): Task<Execution> {
  return task(id, ctx => ctx.exec(launch), dependencies, options);
}

// A chained copy and the references captured before chaining denote the same output.
const originals = new WeakMap<Task<unknown>, Task<unknown>>();

export function bindOutput(outputs: Map<Task<unknown>, unknown>, task: Task<unknown>, value: unknown) {
  for (let ref: Task<unknown> | undefined = task; ref; ref = originals.get(ref)) outputs.set(ref, value);
}

export function chain<T extends Task<unknown>[]>(...tasks: T): T {
  for (let i = 1; i < tasks.length; i++) {
    const previous = tasks[i - 1]!, current = tasks[i]!;
    if (current.dependencies.some(dep => dep.id === previous.id)) continue;
    const copy = Object.freeze({ ...current, dependencies: [...current.dependencies, previous] });
    originals.set(copy, current);
    tasks[i] = copy;
  }
  return tasks;
}

const composite = { callback: null, outputSchema: null, lane: "default", weight: 1 };

/** Build a child DAG from a manifest using IDs unique within the enclosing scope. */
export function expand<S, T>(
  id: string, source: Task<S>, build: (value: S) => readonly Task<T>[],
): Task<Record<string, T>> {
  return Object.freeze({ ...composite, id, dependencies: [source], build: (value: unknown) => build(value as S) });
}

export function mapKey(source: string, index: number): string {
  const key = String(index);
  return key === source ? `i${key}` : key;
}

export function map<S, T>(
  id: string, source: Task<readonly S[]>, apply: (item: S, index: number, ctx: Context) => T | Promise<T>,
  { lane = "default", weight = 1, retry }: Omit<TaskOptions, "outputSchema"> = {},
): Task<T[]> {
  if (retry) portable(retry);
  return Object.freeze({
    ...composite, id, dependencies: [source], scoped: true, lane, weight, ...(retry && { retry }),
    build(value: unknown) {
      if (!Array.isArray(value)) throw new TypeError("Expected an array as map input");
      return Array.from(value, (item, index) => task(mapKey(source.id, index), ctx => apply(item, index, ctx), [source]));
    },
  });
}

export function branch(
  id: string, select: Selector, cases: Record<string, Tasks>, dependencies: Tasks = [],
): Task<BranchResult> {
  const control: ControlTask = { kind: "branch", select, cases };
  return Object.freeze({ ...composite, id, dependencies, control });
}

export function loop(id: string, body: Body, options: LoopOptions): Task<LoopResult> {
  const control: ControlTask = { kind: "loop", body, options };
  return Object.freeze({ ...composite, id, dependencies: options.dependencies ?? [], control });
}

function lowerControl(control: ControlTask): Control {
  if (control.kind === "branch") return { kind: "branch" };
  const { maxIterations, requireConvergence = false, recover } = control.options;
  return { kind: "loop", maxIterations, requireConvergence, recover: recover !== undefined };
}

export function lower(tasks: Tasks): TaskDefinition[] {
  return tasks.map(({ id, dependencies, outputSchema, lane, weight, callback, build, scoped, control, retry }) => {
    if (!build && !control && typeof callback !== "function") throw new TypeError("Expected a task callback");
    return {
      id, dependencies: dependencies.map(d => d.id), outputSchema, lane, weight, ...(retry && { retry }),
      ...(build && { expand: true }), ...(scoped && { scoped }), ...(control && { control: lowerControl(control) }),
    };
  });
}
