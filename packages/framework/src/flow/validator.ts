import { isExecutionSegment } from './fan-out.js';
import { FlowCycleError, type FlowDefinition, type FlowNode } from './types.js';

export function validateNodeIds<TContext>(nodes: FlowNode<TContext>[], scope: string): void {
  const seen = new Set<string>();
  for (const node of nodes) {
    if (seen.has(node.id)) {
      throw new Error(`Duplicate node id '${node.id}' in scope ${scope}`);
    }
    if (node.priority !== undefined && !Number.isFinite(node.priority)) {
      throw new Error(`Node '${node.id}' priority must be finite in scope ${scope}`);
    }
    seen.add(node.id);
  }
}

/**
 * Validate a flow definition's node IDs, fan-out constraints, and `dependsOn`
 * references. Returns `true` if the flow contains at least one `fan-out` node.
 */
export function validateFlowDefinition<TContext>(
  flow: FlowDefinition<TContext>,
  root: string[],
  concurrentNodes: boolean,
): boolean {
  const allNodeIds = new Set<string>();
  const danglingRefs: Array<{ nodeId: string; missingDep: string }> = [];
  const scopes: Array<{ items: FlowNode<TContext>[]; path: string[] }> = [];
  let hasFanOut = false;

  const collectIds = (items: FlowNode<TContext>[], path: string[], inCatchTry = false): void => {
    scopes.push({ items, path });
    for (const node of items) {
      allNodeIds.add(node.id);
      const nodePath = [...path, node.id];
      switch (node.kind) {
        case 'fan-out':
          hasFanOut = true;
          if (!concurrentNodes || inCatchTry) {
            throw new Error(
              `Fan-out '${nodePath.join('/')}' requires concurrentNodes and cannot run in a catchError try scope`,
            );
          }
          if ((node.dependsOn ?? []).some((id) => !items.some((candidate) => candidate.id === id))) {
            throw new FlowCycleError(`Fan-out '${nodePath.join('/')}' dependsOn must name sibling nodes`);
          }
          break;
        case 'conditional':
          collectIds(node.then, [...nodePath, 'then'], inCatchTry);
          if (node.else) collectIds(node.else, [...nodePath, 'else'], inCatchTry);
          break;
        case 'loop':
          collectIds(node.do, [...nodePath, 'iteration-1'], inCatchTry);
          break;
        case 'sequence':
          collectIds(node.nodes, nodePath, inCatchTry);
          break;
        case 'parallel':
          for (const [key, branch] of Object.entries(node.branches)) {
            collectIds(branch, [...nodePath, key], inCatchTry);
          }
          break;
        case 'catch':
          collectIds(node.try, [...nodePath, 'try'], true);
          if (node.finally) collectIds(node.finally, [...nodePath, 'finally'], inCatchTry);
          break;
      }
      // subflow nodes are opaque — child node IDs are not in parent scope
    }
  };
  collectIds(flow.nodes, root);

  for (const { items, path } of scopes) {
    if (hasFanOut) {
      validateNodeIds(items, path.join('/'));
      for (const segment of [...path, ...items.map((node) => node.id)]) {
        if (!isExecutionSegment(segment)) {
          throw new Error(`Invalid execution path segment '${segment}' in flow '${flow.id}' with fan-out`);
        }
      }
    }
    for (const node of items) {
      for (const dep of node.dependsOn ?? []) {
        if (!allNodeIds.has(dep)) {
          danglingRefs.push({ nodeId: node.id, missingDep: dep });
        }
      }
    }
  }

  if (danglingRefs.length > 0) {
    const details = danglingRefs
      .map((r) => `node '${r.nodeId}' depends on non-existent '${r.missingDep}'`)
      .join('; ');
    throw new FlowCycleError(`Invalid dependsOn references in flow '${flow.id}': ${details}`);
  }
  return hasFanOut;
}
