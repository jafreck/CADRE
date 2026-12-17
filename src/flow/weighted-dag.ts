import { FlowCycleError } from './types.js';

export interface DagNode {
  readonly id: string;
  readonly dependsOn?: readonly string[];
  /** Work cost, including the node itself; equivalent to weighting each incoming edge. Defaults to 1. Decimal values are compared exactly. */
  readonly weight?: number;
}

export interface DagNodeMetrics {
  readonly id: string;
  readonly weight: number;
  readonly level: number;
  readonly criticalPathTail: number;
  /** Maximum downstream dependency depth in nodes, including this node. */
  readonly remainingSerialSteps: number;
  readonly downstreamIds: readonly string[];
  readonly downstreamCount: number;
  readonly onAllCriticalPaths: boolean;
}

export interface DagPlanOptions {
  readonly nodes: readonly DagNode[];
  readonly label?: string;
  /** Completed nodes satisfy dependents but are omitted from readyOrder. */
  readonly completed?: ReadonlySet<string>;
  /** Optional override for ready ordering; ties retain lexical ID order. */
  readonly compare?: (a: DagNodeMetrics, b: DagNodeMetrics) => number;
}

export interface DagPlan {
  readonly topologicalOrder: readonly string[];
  readonly readyOrder: readonly string[];
  readonly nodes: ReadonlyMap<string, DagNodeMetrics>;
  readonly totalWeight: number;
  readonly criticalPathWeight: number;
  /** Maximum node count among paths tied for criticalPathWeight (including endpoints). */
  readonly criticalPathLength: number;
  /** Maximum structural dependency depth in nodes, independent of weights. */
  readonly maxDependencyDepth: number;
  readonly maxConcurrentNodes: number;
  readonly effectiveParallelWidth: number;
  readonly serializationRatio: number;
  readonly nodesOnAllCriticalPaths: readonly string[];
  /** Opt-in diagnostic sampling; defaults to 16 paths, with lexical ordering. */
  getCriticalPaths(limit?: number): readonly (readonly string[])[];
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

// Preserve exact ordering even when metrics come from plans with different decimal scales.
const exactTails = new WeakMap<DagNodeMetrics, { value: bigint; places: number }>();

/** Default ready priority: weighted critical tail, structural depth, reach, own weight, then ID. */
export function compareDagPriority(a: DagNodeMetrics, b: DagNodeMetrics): number {
  const aExact = exactTails.get(a);
  const bExact = exactTails.get(b);
  let weightOrder = b.criticalPathTail - a.criticalPathTail;
  if (aExact && bExact) {
    const places = Math.max(aExact.places, bExact.places);
    const aValue = aExact.value * 10n ** BigInt(places - aExact.places);
    const bValue = bExact.value * 10n ** BigInt(places - bExact.places);
    weightOrder = aValue === bValue ? 0 : aValue < bValue ? 1 : -1;
  }
  return weightOrder
    || b.remainingSerialSteps - a.remainingSerialSteps
    || b.downstreamCount - a.downstreamCount
    || b.weight - a.weight
    || compareIds(a.id, b.id);
}

/**
 * Analyze a dependency DAG without executing it. Node weights drive critical
 * paths; structural depth is derived from edges. Exact intersection is
 * available without enumerating paths; diagnostics are opt-in.
 */
export function planDag(options: DagPlanOptions): DagPlan {
  const { nodes, label = 'DAG', completed = new Set<string>(), compare = compareDagPriority } = options;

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
  const dIn = new Map<string, bigint>();
  const dInLength = new Map<string, number>();
  let criticalPathWeight = 0n;
  let criticalPathLength = 0;
  for (const id of topo) {
    let level = 0;
    let best = 0n;
    let bestLength = 0;
    for (const dep of dependencies.get(id) ?? []) {
      level = Math.max(level, (levels.get(dep) ?? 0) + 1);
      const depWeight = dIn.get(dep)!;
      const depLength = dInLength.get(dep)!;
      if (depWeight > best || (depWeight === best && depLength > bestLength)) {
        best = depWeight;
        bestLength = depLength;
      }
    }
    levels.set(id, level);
    levelCounts.set(level, (levelCounts.get(level) ?? 0) + 1);
    // A task cost can be viewed as the weight of each edge entering that task.
    const value = best + exactWeight(id);
    dIn.set(id, value);
    const length = bestLength + 1;
    dInLength.set(id, length);
    if (value > criticalPathWeight) {
      criticalPathWeight = value;
      criticalPathLength = length;
    } else if (value === criticalPathWeight) {
      criticalPathLength = Math.max(criticalPathLength, length);
    }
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

  const tight = new Set<string>();
  for (const id of topo) {
    if (dIn.get(id)! + tails.get(id)! - exactWeight(id) === criticalPathWeight) tight.add(id);
  }
  const tightChildren = new Map<string, string[]>(ids.map((id) => [id, []]));
  const tightParents = new Map<string, string[]>(ids.map((id) => [id, []]));
  for (const id of topo) {
    if (!tight.has(id)) continue;
    for (const dep of dependencies.get(id) ?? []) {
      if (tight.has(dep) && dIn.get(dep)! + tails.get(id)! === criticalPathWeight) {
        tightChildren.get(dep)!.push(id);
        tightParents.get(id)!.push(dep);
      }
    }
  }
  for (const childIds of tightChildren.values()) childIds.sort(compareIds);
  const waysFromRoot = new Map<string, bigint>();
  for (const id of topo) {
    if (!tight.has(id)) { waysFromRoot.set(id, 0n); continue; }
    if ((dependencies.get(id)?.length ?? 0) === 0) { waysFromRoot.set(id, 1n); continue; }
    waysFromRoot.set(id, (tightParents.get(id) ?? []).reduce((sum, dep) => sum + waysFromRoot.get(dep)!, 0n));
  }
  const waysToLeaf = new Map<string, bigint>();
  for (let i = topo.length - 1; i >= 0; i--) {
    const id = topo[i]!;
    if (!tight.has(id)) { waysToLeaf.set(id, 0n); continue; }
    if ((children.get(id)?.length ?? 0) === 0) { waysToLeaf.set(id, 1n); continue; }
    waysToLeaf.set(id, (tightChildren.get(id) ?? []).reduce((sum, child) => sum + waysToLeaf.get(child)!, 0n));
  }
  const roots = topo.filter((id) => (dependencies.get(id)?.length ?? 0) === 0 && tight.has(id));
  const totalPaths = roots.reduce((sum, id) => sum + waysToLeaf.get(id)!, 0n);
  const onAll = topo.filter((id) =>
    tight.has(id) && totalPaths > 0n && waysFromRoot.get(id)! * waysToLeaf.get(id)! === totalPaths,
  ).sort(compareIds);
  const onAllSet = new Set(onAll);

  const getCriticalPaths = (limit = 16): readonly (readonly string[])[] => {
    if (!Number.isInteger(limit) || limit < 0) {
      throw new RangeError('DAG critical path limit must be a non-negative integer');
    }
    if (limit === 0 || totalPaths === 0n) return [];
    const paths: string[][] = [];
    const path: string[] = [];
    const stack: Array<{ id: string; next: number }> = [];
    for (const root of roots) {
      if (paths.length >= limit) break;
      stack.push({ id: root, next: 0 });
      path.push(root);
      while (stack.length > 0 && paths.length < limit) {
        const frame = stack[stack.length - 1]!;
        const nexts = tightChildren.get(frame.id) ?? [];
        if ((children.get(frame.id)?.length ?? 0) === 0) {
          paths.push([...path]);
          stack.pop();
          path.pop();
        } else if (frame.next >= nexts.length) {
          stack.pop();
          path.pop();
        } else {
          const next = nexts[frame.next++]!;
          stack.push({ id: next, next: 0 });
          path.push(next);
        }
      }
    }
    return paths;
  };

  const metrics = new Map<string, DagNodeMetrics>();
  for (const id of topo) {
    let downstreamIds: readonly string[] | undefined;
    const node: DagNodeMetrics = {
      id, weight: weight(id), level: levels.get(id)!,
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
      downstreamCount: bitCount(descendants.get(id)!), onAllCriticalPaths: onAllSet.has(id),
    };
    exactTails.set(node, { value: tails.get(id)!, places: decimalPlaces });
    metrics.set(id, node);
  }
  const readyDegrees = new Map(readyTopo.map((id) => [
    id, (dependencies.get(id) ?? []).filter((dep) => !completed.has(dep)).length,
  ]));
  const ready = readyTopo.filter((id) => readyDegrees.get(id) === 0);
  const comparator = (a: string, b: string): number => compare(metrics.get(a)!, metrics.get(b)!) || compareIds(a, b);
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

  const maxDependencyDepth = ids.length > 0 ? Math.max(...levels.values()) + 1 : 0;
  const maxConcurrentNodes = ids.length > 0 ? Math.max(...levelCounts.values()) : 0;
  const rawWidth = maxDependencyDepth > 0 ? ids.length / maxDependencyDepth : 0;
  const rawSerialization = ids.length > 1 ? (maxDependencyDepth - 1) / (ids.length - 1) : 0;
  return {
    topologicalOrder: topo, readyOrder, nodes: metrics,
    totalWeight: decimalNumber(ids.reduce((sum, id) => sum + exactWeight(id), 0n), decimalPlaces),
    criticalPathWeight: decimalNumber(criticalPathWeight, decimalPlaces), criticalPathLength, maxDependencyDepth, maxConcurrentNodes,
    effectiveParallelWidth: Math.round(rawWidth * 1000) / 1000,
    serializationRatio: Math.min(1, Math.max(0, Math.round(rawSerialization * 1000) / 1000)),
    nodesOnAllCriticalPaths: onAll, getCriticalPaths,
  };
}
