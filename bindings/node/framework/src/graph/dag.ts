import { native } from '@cadre-dev/native';
import { rethrowGraphError } from './errors.js';
import type { DagNodeMetrics, DagPlan, DagPlanOptions } from './types.js';

/** Pure static exact-decimal weighted DAG planner backed by Rust `cadre-graph`. */
export function planDag(options: DagPlanOptions): DagPlan {
  try {
    const raw = native.planDag({
      nodes: options.nodes.map((n) => ({
        id: n.id,
        ...(n.dependsOn !== undefined ? { dependsOn: [...n.dependsOn] } : {}),
        ...(n.weight !== undefined ? { weight: n.weight } : {}),
      })),
      ...(options.label !== undefined ? { label: options.label } : {}),
      ...(options.completed !== undefined ? { completed: [...options.completed] } : {}),
    });

    const nodeMetrics = new Map<string, DagNodeMetrics>();
    for (const [id, metrics] of Object.entries(raw.nodes)) {
      nodeMetrics.set(id, metrics);
    }

    return {
      topologicalOrder: raw.topologicalOrder,
      readyOrder: raw.readyOrder,
      nodes: nodeMetrics,
      maxDependencyDepth: raw.maxDependencyDepth,
      maxConcurrentNodes: raw.maxConcurrentNodes,
      effectiveParallelWidth: raw.effectiveParallelWidth,
      serializationRatio: raw.serializationRatio,
    };
  } catch (err) {
    rethrowGraphError(err);
  }
}
