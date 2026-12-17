import { FlowCycleError } from './types.js';
const compareIds = (a, b) => a < b ? -1 : a > b ? 1 : 0;
function validateNumber(value, field, id) {
    if (!Number.isFinite(value) || value < 0) {
        throw new RangeError(`DAG node "${id}" ${field} must be a finite non-negative number`);
    }
}
/** Default ready priority: weighted critical tail, structural depth, reach, own weight, then ID. */
export function compareDagPriority(a, b) {
    return b.criticalPathTail - a.criticalPathTail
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
export function planDag(options) {
    const { nodes, label = 'DAG', completed = new Set(), compare = compareDagPriority } = options;
    const byId = new Map();
    for (const node of nodes) {
        if (byId.has(node.id))
            throw new Error(`${label}: duplicate node "${node.id}"`);
        validateNumber(node.weight ?? 1, 'weight', node.id);
        byId.set(node.id, node);
    }
    const ids = [...byId.keys()];
    const dependencies = new Map();
    const children = new Map(ids.map((id) => [id, []]));
    for (const node of nodes) {
        const deps = [...new Set(node.dependsOn ?? [])].sort(compareIds);
        for (const dep of deps) {
            if (!byId.has(dep))
                throw new Error(`${label}: node "${node.id}" depends on unknown node "${dep}"`);
            children.get(dep).push(node.id);
        }
        dependencies.set(node.id, deps);
    }
    for (const childIds of children.values())
        childIds.sort(compareIds);
    const topologicalOrder = (ignored) => {
        const degrees = new Map(ids.filter((id) => !ignored.has(id)).map((id) => [
            id, (dependencies.get(id) ?? []).filter((dep) => !ignored.has(dep)).length,
        ]));
        const ready = [...degrees.keys()].filter((id) => degrees.get(id) === 0).sort(compareIds);
        const order = [];
        while (ready.length > 0) {
            const id = ready.shift();
            order.push(id);
            for (const child of children.get(id) ?? []) {
                if (!degrees.has(child))
                    continue;
                const next = degrees.get(child) - 1;
                degrees.set(child, next);
                if (next === 0) {
                    ready.push(child);
                    ready.sort(compareIds);
                }
            }
        }
        if (order.length !== degrees.size) {
            const cycle = [...degrees.keys()].filter((id) => degrees.get(id) > 0).sort(compareIds);
            throw new FlowCycleError(`${label} contains a dependency cycle involving: ${cycle.join(', ')}`);
        }
        return order;
    };
    const topo = topologicalOrder(new Set());
    const readyTopo = topologicalOrder(completed);
    const weight = (id) => byId.get(id).weight ?? 1;
    const levels = new Map();
    const levelCounts = new Map();
    const dIn = new Map();
    const dInLength = new Map();
    let criticalPathWeight = 0;
    let criticalPathLength = 0;
    for (const id of topo) {
        let level = 0;
        let best = 0;
        let bestLength = 0;
        for (const dep of dependencies.get(id) ?? []) {
            level = Math.max(level, (levels.get(dep) ?? 0) + 1);
            const depWeight = dIn.get(dep);
            const depLength = dInLength.get(dep);
            if (depWeight > best || (depWeight === best && depLength > bestLength)) {
                best = depWeight;
                bestLength = depLength;
            }
        }
        levels.set(id, level);
        levelCounts.set(level, (levelCounts.get(level) ?? 0) + 1);
        // A task cost can be viewed as the weight of each edge entering that task.
        const value = best + weight(id);
        dIn.set(id, value);
        const length = bestLength + 1;
        dInLength.set(id, length);
        if (value > criticalPathWeight) {
            criticalPathWeight = value;
            criticalPathLength = length;
        }
        else if (value === criticalPathWeight) {
            criticalPathLength = Math.max(criticalPathLength, length);
        }
    }
    const tails = new Map();
    const serialSteps = new Map();
    const descendants = new Map();
    for (let i = topo.length - 1; i >= 0; i--) {
        const id = topo[i];
        let tail = 0;
        let serial = 0;
        const reach = new Set();
        for (const child of children.get(id) ?? []) {
            tail = Math.max(tail, tails.get(child));
            serial = Math.max(serial, serialSteps.get(child));
            reach.add(child);
            for (const desc of descendants.get(child))
                reach.add(desc);
        }
        tails.set(id, weight(id) + tail);
        serialSteps.set(id, 1 + serial);
        descendants.set(id, reach);
    }
    const tight = new Set();
    for (const id of topo) {
        if (dIn.get(id) + tails.get(id) - weight(id) === criticalPathWeight)
            tight.add(id);
    }
    const tightChildren = new Map(ids.map((id) => [id, []]));
    const tightParents = new Map(ids.map((id) => [id, []]));
    for (const id of topo) {
        if (!tight.has(id))
            continue;
        for (const dep of dependencies.get(id) ?? []) {
            if (tight.has(dep) && dIn.get(dep) + tails.get(id) === criticalPathWeight) {
                tightChildren.get(dep).push(id);
                tightParents.get(id).push(dep);
            }
        }
    }
    const waysFromRoot = new Map();
    for (const id of topo) {
        if (!tight.has(id)) {
            waysFromRoot.set(id, 0n);
            continue;
        }
        if ((dependencies.get(id)?.length ?? 0) === 0) {
            waysFromRoot.set(id, 1n);
            continue;
        }
        waysFromRoot.set(id, (tightParents.get(id) ?? []).reduce((sum, dep) => sum + waysFromRoot.get(dep), 0n));
    }
    const waysToLeaf = new Map();
    for (let i = topo.length - 1; i >= 0; i--) {
        const id = topo[i];
        if (!tight.has(id)) {
            waysToLeaf.set(id, 0n);
            continue;
        }
        if ((children.get(id)?.length ?? 0) === 0) {
            waysToLeaf.set(id, 1n);
            continue;
        }
        waysToLeaf.set(id, (tightChildren.get(id) ?? []).reduce((sum, child) => sum + waysToLeaf.get(child), 0n));
    }
    const roots = topo.filter((id) => (dependencies.get(id)?.length ?? 0) === 0 && tight.has(id));
    const totalPaths = roots.reduce((sum, id) => sum + waysToLeaf.get(id), 0n);
    const onAll = topo.filter((id) => tight.has(id) && totalPaths > 0n && waysFromRoot.get(id) * waysToLeaf.get(id) === totalPaths).sort(compareIds);
    const onAllSet = new Set(onAll);
    const getCriticalPaths = (limit = 16) => {
        if (!Number.isInteger(limit) || limit < 0) {
            throw new RangeError('DAG critical path limit must be a non-negative integer');
        }
        if (limit === 0 || totalPaths === 0n)
            return [];
        const paths = [];
        const path = [];
        const visit = (id) => {
            if (paths.length >= limit)
                return;
            path.push(id);
            const nexts = tightChildren.get(id) ?? [];
            if ((children.get(id)?.length ?? 0) === 0)
                paths.push([...path]);
            else
                for (const next of nexts) {
                    visit(next);
                    if (paths.length >= limit)
                        break;
                }
            path.pop();
        };
        for (const root of roots) {
            if (paths.length >= limit)
                break;
            visit(root);
        }
        return paths;
    };
    const metrics = new Map();
    for (const id of topo) {
        const downstreamIds = [...descendants.get(id)].sort(compareIds);
        metrics.set(id, {
            id, weight: weight(id), level: levels.get(id),
            criticalPathTail: tails.get(id), remainingSerialSteps: serialSteps.get(id),
            downstreamIds, downstreamCount: downstreamIds.length, onAllCriticalPaths: onAllSet.has(id),
        });
    }
    const readyDegrees = new Map(readyTopo.map((id) => [
        id, (dependencies.get(id) ?? []).filter((dep) => !completed.has(dep)).length,
    ]));
    const ready = readyTopo.filter((id) => readyDegrees.get(id) === 0);
    const comparator = (a, b) => compare(metrics.get(a), metrics.get(b)) || compareIds(a, b);
    ready.sort(comparator);
    const readyOrder = [];
    while (ready.length > 0) {
        const id = ready.shift();
        readyOrder.push(id);
        for (const child of children.get(id) ?? []) {
            if (!readyDegrees.has(child))
                continue;
            const next = readyDegrees.get(child) - 1;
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
        totalWeight: ids.reduce((sum, id) => sum + weight(id), 0),
        criticalPathWeight, criticalPathLength, maxDependencyDepth, maxConcurrentNodes,
        effectiveParallelWidth: Math.round(rawWidth * 1000) / 1000,
        serializationRatio: Math.min(1, Math.max(0, Math.round(rawSerialization * 1000) / 1000)),
        nodesOnAllCriticalPaths: onAll, getCriticalPaths,
    };
}
//# sourceMappingURL=weighted-dag.js.map