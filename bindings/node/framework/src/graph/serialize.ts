import { GraphError } from './errors.js';
import { serializeRetryPolicy } from './retry.js';
import type { GraphDefinition, GraphNode, NodeDependency } from './types.js';

function resolveDepId(dep: NodeDependency): string {
  return typeof dep === 'string' ? dep : dep.id;
}

export function serializeNodeDef<TContext>(node: GraphNode<TContext>): Record<string, unknown> {
  const weight = node.weight ?? 1;
  if (!Number.isFinite(weight) || weight < 0) {
    throw new GraphError(`Node '${node.id}' weight must be a finite non-negative number`, {
      code: 'GRAPH_NON_FINITE_VALUE',
      nodeId: node.id,
    });
  }

  const base: Record<string, unknown> = {
    kind: node.kind,
    id: node.id,
    dependsOn: (node.dependsOn ?? []).map(resolveDepId),
    weight,
    runWhen: typeof node.runWhen === 'string' ? node.runWhen : 'all-succeeded',
    hasRunWhenPredicate: typeof node.runWhen === 'function',
    hasCatch: typeof node.catch === 'function',
  };

  switch (node.kind) {
    case 'task': {
      const slots = node.slots ?? 1;
      if (!Number.isInteger(slots) || slots < 1) {
        throw new GraphError(
          `Task '${node.id}' slots must be an integer >= 1 (received ${slots})`,
          { code: 'GRAPH_INVALID_SLOTS', nodeId: node.id },
        );
      }
      return {
        ...base,
        lane: node.lane ?? 'default',
        slots,
        ...(node.timeoutMs !== undefined ? { timeoutMs: node.timeoutMs } : {}),
        ...(node.retry !== undefined ? { retry: serializeRetryPolicy(node.retry) } : {}),
      };
    }
    case 'branch': {
      const cases: Record<string, Record<string, unknown>[]> = {};
      for (const [k, nodes] of Object.entries(node.cases)) {
        cases[k] = nodes.map((n) => serializeNodeDef(n));
      }
      return {
        ...base,
        ...(node.onFailure !== undefined ? { onFailure: node.onFailure } : {}),
        cases,
      };
    }
    case 'loop': {
      if (!Number.isInteger(node.maxIterations) || node.maxIterations < 0) {
        throw new GraphError(
          `Loop '${node.id}' maxIterations must be an integer >= 0 (received ${node.maxIterations})`,
          { code: 'GRAPH_INVALID_DEFINITION', nodeId: node.id },
        );
      }
      return {
        ...base,
        ...(node.onFailure !== undefined ? { onFailure: node.onFailure } : {}),
        maxIterations: node.maxIterations,
        hasWhile: typeof node.while === 'function',
        hasUntil: typeof node.until === 'function',
        requireConvergence: Boolean(node.requireConvergence),
        body:
          typeof node.body === 'function'
            ? { mode: 'dynamic' }
            : { mode: 'static', nodes: node.body.map((n) => serializeNodeDef(n)) },
      };
    }
    case 'expand': {
      return {
        ...base,
        ...(node.onFailure !== undefined ? { onFailure: node.onFailure } : {}),
        hasDiscover: typeof node.discover === 'function',
      };
    }
  }
}

export function serializeGraphDefinition<TContext>(
  def: GraphDefinition<TContext>,
): Record<string, unknown> {
  return {
    id: def.id,
    ...(def.description !== undefined ? { description: def.description } : {}),
    nodes: def.nodes.map((n) => serializeNodeDef(n)),
  };
}
