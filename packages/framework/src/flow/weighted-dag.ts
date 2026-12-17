import { FlowCycleError } from './types.js';

export interface DagNode {
  readonly id: string;
  readonly dependsOn?: readonly string[];
  /** Work cost, including the node itself; equivalent to weighting each incoming edge. Defaults to 1. Decimal values are compared exactly. */
  readonly weight?: number;
}

export interface DagNodeMetrics {
  readonly weight: number;
  readonly criticalPathTail: number;
  /** Maximum downstream dependency depth in nodes, including this node. */
  readonly remainingSerialSteps: number;
  readonly downstreamIds: readonly string[];
  readonly downstreamCount: number;
}

export interface DagPlanOptions {
  readonly nodes: readonly DagNode[];
  readonly label?: string;
  /** Completed nodes satisfy dependents but are omitted from readyOrder. */
  readonly completed?: ReadonlySet<string>;
}

export interface DagPlan {
  readonly topologicalOrder: readonly string[];
  readonly readyOrder: readonly string[];
  readonly nodes: ReadonlyMap<string, DagNodeMetrics>;
  /** Maximum structural dependency depth in nodes, independent of weights. */
  readonly maxDependencyDepth: number;
  readonly maxConcurrentNodes: number;
  readonly effectiveParallelWidth: number;
  readonly serializationRatio: number;
}

const compareIds = (a: string, b: string): number => a < b ? -1 : a > b ? 1 : 0;

function validateNumber(value: number, field: string, id: string): void {
  if (!Number.isFinite(value) || value < 0) {
    throw new RangeError(`DAG node "${id}" ${field} must be a finite non-negative number`);
  }
}

function decimalParts(value: number): { coefficient: bigint; places: number } {
  const [mantissa, exponent = '0'] = value.toString().split('e');
  const [whole, fraction = ''] = mantissa.split('.');
  const coefficient = BigInt(`${whole}${fraction}`);
  const places = fraction.length - Number(exponent);
  return places < 0
    ? { coefficient: coefficient * 10n ** BigInt(-places), places: 0 }
    : { coefficient, places };
}

function decimalNumber(value: bigint, places: number): number {
  if (places === 0) {
    const result = Number(value);
    if (!Number.isFinite(result)) throw new RangeError('DAG aggregate weight exceeds the finite Number range');
    return result;
  }
  const digits = value.toString();
  const result = Number(digits.length <= places
    ? `0.${'0'.repeat(places - digits.length)}${digits}`
    : `${digits.slice(0, -places)}.${digits.slice(-places)}`);
  if (!Number.isFinite(result)) throw new RangeError('DAG aggregate weight exceeds the finite Number range');
  return result;
}

function bitCount(value: bigint): number {
  let count = 0;
  while (value > 0n) {
    let chunk = Number(BigInt.asUintN(32, value));
    while (chunk > 0) {
      chunk = (chunk & (chunk - 1)) >>> 0;
      count++;
    }
    value >>= 32n;
  }
  return count;
}

/**
 * Analyze a dependency DAG without executing it. Node weights drive ready
 * priority; structural depth and width are derived from edges.
 */
export function planDag(options: DagPlanOptions): DagPlan {
  const { nodes, label = 'DAG', completed = new Set<string>() } = options;

  const byId = new Map<string, DagNode>();
  const parts = new Map<string, ReturnType<typeof decimalParts>>();
  let decimalPlaces = 0;
  for (const node of nodes) {
    if (byId.has(node.id)) throw new Error(`${label}: duplicate node "${node.id}"`);
    validateNumber(node.weight ?? 1, 'weight', node.id);
    const part = decimalParts(node.weight ?? 1);
    parts.set(node.id, part);
    decimalPlaces = Math.max(decimalPlaces, part.places);
    byId.set(node.id, node);
  }
  const ids = [...byId.keys()];
  const exactWeights = new Map<string, bigint>();
  for (const [id, part] of parts) {
    exactWeights.set(id, part.coefficient * 10n ** BigInt(decimalPlaces - part.places));
  }
  const dependencies = new Map<string, string[]>();
  const children = new Map<string, string[]>(ids.map((id) => [id, []]));
  for (const node of nodes) {
    const deps = [...new Set(node.dependsOn ?? [])].sort(compareIds);
    for (const dep of deps) {
      if (!byId.has(dep)) throw new Error(`${label}: node "${node.id}" depends on unknown node "${dep}"`);
      children.get(dep)!.push(node.id);
    }
    dependencies.set(node.id, deps);
  }
  for (const childIds of children.values()) childIds.sort(compareIds);

  const topologicalOrder = (ignored: ReadonlySet<string>): string[] => {
    const degrees = new Map(ids.filter((id) => !ignored.has(id)).map((id) => [
      id, (dependencies.get(id) ?? []).filter((dep) => !ignored.has(dep)).length,
    ]));
    const ready = [...degrees.keys()].filter((id) => degrees.get(id) === 0).sort(compareIds);
    const order: string[] = [];
    while (ready.length > 0) {
      const id = ready.shift()!;
      order.push(id);
      for (const child of children.get(id) ?? []) {
        if (!degrees.has(child)) continue;
        const next = degrees.get(child)! - 1;
        degrees.set(child, next);
        if (next === 0) {
          ready.push(child);
          ready.sort(compareIds);
        }
      }
    }
    if (order.length !== degrees.size) {
      const cycle = [...degrees.keys()].filter((id) => degrees.get(id)! > 0).sort(compareIds);
      throw new FlowCycleError(`${label} contains a dependency cycle involving: ${cycle.join(', ')}`);
    }
    return order;
  };
  const topo = topologicalOrder(new Set());
  const readyTopo = topologicalOrder(completed);

  const weight = (id: string): number => byId.get(id)!.weight ?? 1;
  const exactWeight = (id: string): bigint => exactWeights.get(id)!;
  const indexById = new Map(topo.map((id, index) => [id, index]));
  const levels = new Map<string, number>();
  const levelCounts = new Map<number, number>();
  let maxDependencyDepth = 0;
  let maxConcurrentNodes = 0;
  for (const id of topo) {
    let level = 0;
    for (const dep of dependencies.get(id) ?? []) {
      level = Math.max(level, (levels.get(dep) ?? 0) + 1);
    }
    levels.set(id, level);
    const count = (levelCounts.get(level) ?? 0) + 1;
    levelCounts.set(level, count);
    maxDependencyDepth = Math.max(maxDependencyDepth, level + 1);
    maxConcurrentNodes = Math.max(maxConcurrentNodes, count);
  }

  const tails = new Map<string, bigint>();
  const serialSteps = new Map<string, number>();
  const descendants = new Map<string, bigint>();
  for (let i = topo.length - 1; i >= 0; i--) {
    const id = topo[i]!;
    let tail = 0n;
    let serial = 0;
    let reach = 0n;
    for (const child of children.get(id) ?? []) {
      if (tails.get(child)! > tail) tail = tails.get(child)!;
      serial = Math.max(serial, serialSteps.get(child)!);
      reach |= (1n << BigInt(indexById.get(child)!)) | descendants.get(child)!;
    }
    tails.set(id, exactWeight(id) + tail);
    serialSteps.set(id, 1 + serial);
    descendants.set(id, reach);
  }

  const metrics = new Map<string, DagNodeMetrics>();
  for (const id of topo) {
    let downstreamIds: readonly string[] | undefined;
    const node: DagNodeMetrics = {
      weight: weight(id),
      criticalPathTail: decimalNumber(tails.get(id)!, decimalPlaces), remainingSerialSteps: serialSteps.get(id)!,
      get downstreamIds() {
        if (!downstreamIds) {
          const found = new Set<string>();
          const pending = [...(children.get(id) ?? [])];
          while (pending.length > 0) {
            const child = pending.pop()!;
            if (found.has(child)) continue;
            found.add(child);
            for (const next of children.get(child) ?? []) pending.push(next);
          }
          downstreamIds = [...found].sort(compareIds);
        }
        return downstreamIds;
      },
      downstreamCount: bitCount(descendants.get(id)!),
    };
    metrics.set(id, node);
  }
  const readyDegrees = new Map(readyTopo.map((id) => [
    id, (dependencies.get(id) ?? []).filter((dep) => !completed.has(dep)).length,
  ]));
  const ready = readyTopo.filter((id) => readyDegrees.get(id) === 0);
  const comparator = (a: string, b: string): number => {
    const aTail = tails.get(a)!;
    const bTail = tails.get(b)!;
    const aWeight = exactWeight(a);
    const bWeight = exactWeight(b);
    return (aTail === bTail ? 0 : aTail < bTail ? 1 : -1)
      || metrics.get(b)!.remainingSerialSteps - metrics.get(a)!.remainingSerialSteps
      || metrics.get(b)!.downstreamCount - metrics.get(a)!.downstreamCount
      || (aWeight === bWeight ? 0 : aWeight < bWeight ? 1 : -1)
      || compareIds(a, b);
  };
  ready.sort(comparator);
  const readyOrder: string[] = [];
  while (ready.length > 0) {
    const id = ready.shift()!;
    readyOrder.push(id);
    for (const child of children.get(id) ?? []) {
      if (!readyDegrees.has(child)) continue;
      const next = readyDegrees.get(child)! - 1;
      readyDegrees.set(child, next);
      if (next === 0) {
        ready.push(child);
        ready.sort(comparator);
      }
    }
  }

  const rawWidth = maxDependencyDepth > 0 ? ids.length / maxDependencyDepth : 0;
  const rawSerialization = ids.length > 1 ? (maxDependencyDepth - 1) / (ids.length - 1) : 0;
  return {
    topologicalOrder: topo, readyOrder, nodes: metrics,
    maxDependencyDepth, maxConcurrentNodes,
    effectiveParallelWidth: Math.round(rawWidth * 1000) / 1000,
    serializationRatio: Math.min(1, Math.max(0, Math.round(rawSerialization * 1000) / 1000)),
  };
}
