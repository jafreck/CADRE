import { randomUUID } from "node:crypto";
import type { Attempt, Context, Durable, Recovery as Decision, Snapshot } from "./wire.ts";
import type { Task } from "./cadre.ts";

export interface CheckpointStore {
  load(runKey: string): Promise<Snapshot | null>;
  save(runKey: string, expectedRevision: number, snapshot: Snapshot): Promise<number>;
}

export interface Durability {
  workflowId: string;
  version: string;
  runKey: string;
  store: CheckpointStore;
  replaySafe?: readonly Task<unknown>[];
  recovery?: Recovery;
}

export class Recovery {
  readonly #decision: Decision;

  private constructor(decision: Decision) {
    this.#decision = decision;
  }

  static invalidate(task: Task<unknown>, revision: number) {
    return new Recovery({ action: "invalidate", task: task.id, revision });
  }

  static retry(error: UncertainAttempt) {
    return new Recovery({ action: "retry", attemptId: error.attempt.attemptId, revision: error.revision });
  }

  static complete(error: UncertainAttempt, value: unknown) {
    return new Recovery({ action: "complete", attemptId: error.attempt.attemptId, revision: error.revision, value });
  }

  toJSON(): Decision {
    return this.#decision;
  }
}

export class UncertainAttempt extends Error {
  readonly attempt: Attempt;
  readonly revision: number;
  readonly metadata: Record<string, unknown>;

  constructor(attempt: Attempt, revision: number, metadata: Record<string, unknown>) {
    super(`Reconcile ${attempt.task} (${attempt.attemptId}) at revision ${revision}`);
    this.attempt = attempt;
    this.revision = revision;
    this.metadata = metadata;
  }
}

export class PersistenceError extends Error {}

const portableDepth = 48;

// Validate before JSON.stringify can erase keys, call toJSON or replace values.
export function portable(value: unknown, maxDepth = portableDepth): void {
  const stack = new Set<object>();
  function visit(item: unknown): void {
    if (item === null || typeof item === "boolean") return;
    if (typeof item === "string" && item.isWellFormed()) return;
    if (typeof item === "number" && Number.isFinite(item) && !Object.is(item, -0) &&
        (!Number.isInteger(item) || Number.isSafeInteger(item))) return;
    if (typeof item !== "object" || stack.has(item) || stack.size >= maxDepth) {
      throw new TypeError("Expected acyclic portable JSON");
    }
    const array = Array.isArray(item);
    const proto = Object.getPrototypeOf(item);
    if (array ? proto !== Array.prototype : proto !== Object.prototype && proto !== null) {
      throw new TypeError("Expected a plain JSON object or array");
    }
    const keys = Reflect.ownKeys(item);
    if (array && keys.length !== item.length + 1) throw new TypeError("Sparse or extended array");
    stack.add(item);
    for (const [index, key] of keys.entries()) {
      if (array && key === "length") continue;
      const field = Object.getOwnPropertyDescriptor(item, key);
      if (typeof key !== "string" || !key.isWellFormed() || !field?.enumerable ||
          !("value" in field) || (array && key !== String(index))) {
        throw new TypeError("Non-JSON property");
      }
      visit(field.value);
    }
    stack.delete(item);
  }
  visit(value);
}

export function portableCopy(value: unknown): unknown {
  portable(value);
  // JSON duplicates shared subobjects; structuredClone would preserve aliases until restore.
  return JSON.parse(JSON.stringify(value));
}

function validateSnapshot(snapshot: Snapshot | null) {
  // Check the entire host object before reading fields, including property descriptors.
  // The deepest container is snapshot.expansions[].tasks[].outputSchema.
  portable(snapshot, portableDepth + 5);
  if (!snapshot) return;
  for (const values of [snapshot.outputs, snapshot.metadata]) {
    for (const value of Object.values(values)) portable(value);
  }
  for (const { tasks } of [snapshot.fingerprint, ...snapshot.expansions ?? []]) {
    for (const task of tasks) if (task.outputSchema != null) portable(task.outputSchema);
  }
}

export async function load(options: Durability): Promise<Durable> {
  const { workflowId, version, runKey, store, replaySafe = [] } = options;
  const recovery = options.recovery?.toJSON() ?? null;
  const snapshot = await store.load(runKey);
  validateSnapshot(snapshot);
  portable(recovery, portableDepth + 1);
  return { workflowId, version, runKey, writer: randomUUID(), replaySafe: replaySafe.map(t => t.id), snapshot, recovery };
}

export interface Checkpoint {
  readonly attempt: Attempt;
  readonly revision: number;
  getMetadata(key: string): unknown;
  setMetadata(key: string, value: unknown): void;
  flush(): Promise<void>;
}

export function checkpointView(data: Context, flush: (changes: Record<string, unknown>) => Promise<number>) {
  const metadata = new Map(Object.entries(data.metadata));
  let changes: Record<string, unknown> = Object.create(null);
  const view: Checkpoint = {
    attempt: data.attempt,
    get revision() { return data.revision; },
    getMetadata(key) {
      return structuredClone(metadata.get(key));
    },
    setMetadata(key, value) {
      if (typeof key !== "string" || !key.isWellFormed()) throw new TypeError("Invalid metadata key");
      changes[key] = portableCopy(value);
      metadata.set(key, changes[key]);
    },
    async flush() {
      // Completion must not reapply flushed keys over a sibling's later writes.
      const batch = changes;
      const committed = flush(batch);
      changes = Object.create(null);
      try {
        data.revision = await committed;
      } catch (error) {
        changes = Object.assign(batch, changes);
        throw error;
      }
    },
  };
  return { view, get changes() { return changes; } };
}
