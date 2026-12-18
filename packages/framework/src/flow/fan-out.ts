import { FlowCycleError, type FlowCheckpointSnapshot, type FlowFanOutJob, type FlowNode } from './types.js';

export function isExecutionSegment(value: unknown): value is string {
  return typeof value === 'string' && value.length > 0 &&
    value !== '.' && value !== '..' && value !== '__proto__' && !/[\/\\\0]/.test(value);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  if (value === null || typeof value !== 'object') return false;
  const prototype = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

function copyPayload(value: unknown, ancestors = new Set<object>()): unknown {
  if (value === null || typeof value === 'string' || typeof value === 'boolean' ||
      (typeof value === 'number' && Number.isFinite(value))) return value;
  if (typeof value !== 'object' || ancestors.has(value)) {
    throw new Error('payload must be JSON data');
  }
  ancestors.add(value);
  try {
    if (Array.isArray(value)) return Object.freeze(Array.from(value, item => copyPayload(item, ancestors)));
    if (isRecord(value)) {
      return Object.freeze(Object.fromEntries(Object.entries(value).map(([key, item]) => [key, copyPayload(item, ancestors)])));
    }
    throw new Error('payload must be JSON data');
  } finally {
    ancestors.delete(value);
  }
}

export function validateFanOutJobs(value: unknown, executionId: string): readonly FlowFanOutJob[] {
  const problem = (detail: string): Error => new Error(`Fan-out '${executionId}': ${detail}`);
  if (!Array.isArray(value)) throw problem('expected an array of jobs');
  const keys = new Set<string>();
  const jobs = Array.from(value, (entry: unknown, index): FlowFanOutJob => {
    if (!isRecord(entry) || !isExecutionSegment(entry.key) || !Object.hasOwn(entry, 'payload') ||
        Object.keys(entry).some(key => !['key', 'payload', 'priority', 'dependsOn'].includes(key))) {
      throw problem(`invalid job descriptor at index ${index}`);
    }
    const { key, priority } = entry;
    if (keys.has(key)) throw problem(`duplicate job key '${key}'`);
    keys.add(key);
    if (priority !== undefined && (typeof priority !== 'number' || !Number.isFinite(priority))) {
      throw problem(`job '${key}' priority must be finite`);
    }
    const dependencies: unknown = Array.isArray(entry.dependsOn) ? Array.from(entry.dependsOn) : entry.dependsOn;
    if (dependencies !== undefined && (!Array.isArray(dependencies) ||
        !dependencies.every(isExecutionSegment) || new Set(dependencies).size !== dependencies.length)) {
      throw problem(`invalid dependencies for job '${key}'`);
    }
    let payload: unknown;
    try {
      payload = copyPayload(entry.payload);
    } catch (error) {
      throw problem(`job '${key}' ${error instanceof Error ? error.message : 'payload must be JSON data'}`);
    }
    return Object.freeze({
      key,
      payload,
      ...(priority !== undefined ? { priority } : {}),
      ...(dependencies !== undefined ? { dependsOn: Object.freeze(dependencies) } : {}),
    });
  });

  const remaining = new Map<string, number>();
  const successors = new Map<string, string[]>();
  const ready: string[] = [];
  for (const { key, dependsOn = [] } of jobs) {
    remaining.set(key, dependsOn.length);
    if (dependsOn.length === 0) ready.push(key);
    for (const dependency of dependsOn) {
      if (!keys.has(dependency)) throw problem(`job '${key}' depends on unknown job '${dependency}'`);
      const downstream = successors.get(dependency) ?? [];
      downstream.push(key);
      successors.set(dependency, downstream);
    }
  }
  for (let i = 0; i < ready.length; i++) {
    for (const key of successors.get(ready[i]) ?? []) {
      const degree = remaining.get(key)! - 1;
      remaining.set(key, degree);
      if (degree === 0) ready.push(key);
    }
  }
  if (ready.length !== jobs.length) throw new FlowCycleError(`Fan-out '${executionId}' contains a dependency cycle`);
  return Object.freeze(jobs);
}

function findFanOut<TContext>(nodes: FlowNode<TContext>[], path: string[], offset: number): number | undefined {
  const node = nodes.find(candidate => candidate.id === path[offset]);
  const branch = path[offset + 1];
  switch (node?.kind) {
    case 'fan-out':
      return offset + 1;
    case 'conditional':
      if (branch === 'then') return findFanOut(node.then, path, offset + 2);
      if (branch === 'else') return findFanOut(node.else ?? [], path, offset + 2);
      break;
    case 'sequence':
      return findFanOut(node.nodes, path, offset + 1);
    case 'loop':
      if (branch && /^iteration-[1-9]\d*$/.test(branch) && Number(branch.slice(10)) <= node.maxIterations) {
        return findFanOut(node.do, path, offset + 2);
      }
      break;
    case 'parallel':
      if (branch && Object.hasOwn(node.branches, branch)) return findFanOut(node.branches[branch], path, offset + 2);
      break;
    case 'catch':
      if (branch === 'finally') return findFanOut(node.finally ?? [], path, offset + 2);
      break;
  }
  return undefined;
}

export function loadFanOuts<TContext>(
  snapshot: FlowCheckpointSnapshot<TContext>,
  nodes: FlowNode<TContext>[],
  checkpointId: string,
): Map<string, readonly FlowFanOutJob[]> {
  const malformed = (detail: string): Error => new Error(`Invalid fan-out checkpoint '${checkpointId}': ${detail}`);
  if (snapshot.flowId !== checkpointId) throw malformed(`wrong flow ID '${snapshot.flowId}'`);
  const relativePath = (id: string): string[] =>
    id.startsWith(`${checkpointId}/`) ? id.slice(checkpointId.length + 1).split('/') : [];
  const manifests = new Map<string, readonly FlowFanOutJob[]>();
  const childIds = new Set<string>();
  if (snapshot.fanOuts !== undefined) {
    if (!isRecord(snapshot.fanOuts)) throw malformed('fanOuts must be an object');
    for (const [id, value] of Object.entries(snapshot.fanOuts)) {
      const path = relativePath(id);
      if (findFanOut(nodes, path, 0) !== path.length) throw malformed(`unknown group '${id}'`);
      const jobs = validateFanOutJobs(value, id);
      manifests.set(id, jobs);
      for (const job of jobs) childIds.add(`${id}/${job.key}`);
    }
  }

  const completed = new Set(snapshot.completedExecutionIds);
  const seen = new Set<string>();
  const validateId = (id: string): boolean => {
    const path = relativePath(id);
    const groupDepth = findFanOut(nodes, path, 0);
    if (groupDepth === undefined) return false;
    const groupId = `${checkpointId}/${path.slice(0, groupDepth).join('/')}`;
    if (!manifests.has(groupId)) throw malformed(`missing manifest for '${groupId}'`);
    if (id !== groupId && !childIds.has(id)) throw malformed(`unknown child '${id}'`);
    return true;
  };
  for (const id of snapshot.completedExecutionIds) {
    validateId(id);
    if ((childIds.has(id) || manifests.has(id)) && seen.has(id)) throw malformed(`duplicate completion '${id}'`);
    seen.add(id);
  }
  for (const id of Object.keys(snapshot.executionOutputs)) {
    if (validateId(id) && !completed.has(id)) throw malformed(`output of unfinished execution '${id}'`);
  }
  for (const [id, jobs] of manifests) {
    for (const job of jobs) {
      const childId = `${id}/${job.key}`;
      if (completed.has(childId)) {
        if (job.dependsOn?.some(key => !completed.has(`${id}/${key}`))) {
          throw malformed(`completed child '${childId}' has unfinished dependencies`);
        }
      } else if (completed.has(id)) {
        throw malformed(`completed group '${id}' has unfinished child '${childId}'`);
      }
    }
    if (completed.has(id)) {
      const output = snapshot.executionOutputs[id];
      if (!isRecord(output) || Object.keys(output).some(key => !childIds.has(`${id}/${key}`))) {
        throw malformed(`invalid join output for '${id}'`);
      }
    }
  }
  return manifests;
}
