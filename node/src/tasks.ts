import type { Control, RetryPolicy, Task as TaskDefinition } from "./wire.ts";
import type { Context } from "./cadre.ts";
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

export interface VerificationLoop {
  body: Task<unknown>;
  repair: { id: string; run: Callback<unknown> };
  maxIterations: number;
}

type Selector = (outputs: Outputs) => string | boolean | null;
type ControlTask = { kind: "branch"; select: Selector; cases: Record<string, Tasks> };

export interface Task<T> {
  readonly id: string;
  readonly callback: Callback<T> | null;
  readonly build?: (source: unknown) => Tasks;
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

const composite = { callback: null, outputSchema: null, lane: "default", weight: 1 };

/** Build a child DAG from a manifest using IDs unique within the enclosing scope. */
export function expand<S, T>(
  id: string, source: Task<S>, build: (value: S) => readonly Task<T>[],
): Task<Record<string, T>> {
  return Object.freeze({ ...composite, id, dependencies: [source], build: (value: unknown) => build(value as S) });
}

export function branch(
  id: string, select: Selector, cases: Record<string, Tasks>, dependencies: Tasks = [],
): Task<BranchResult> {
  const control: ControlTask = { kind: "branch", select, cases };
  return Object.freeze({ ...composite, id, dependencies, control });
}

function lowerControl(control: ControlTask): Control {
  return { kind: control.kind };
}

export function lower(tasks: Tasks): TaskDefinition[] {
  return tasks.map(({ id, dependencies, outputSchema, lane, weight, callback, build, control, retry }) => {
    if (!build && !control && typeof callback !== "function") throw new TypeError("Expected a task callback");
    return {
      id, dependencies: dependencies.map(d => d.id), outputSchema, lane, weight, ...(retry && { retry }),
      ...(build && { expand: true }), ...(control && { control: lowerControl(control) }),
    };
  });
}
