import { describe, expect, it } from 'vitest';
import { FlowCycleError, compareDagPriority, planDag } from '@cadre-dev/framework/flow';

describe('weighted DAG planning', () => {
  it('orders ready work by weighted tail, serial steps, reach and own cost', () => {
    const plan = planDag({ nodes: [
      { id: 'leaf', weight: 10 },
      { id: 'hub', weight: 2 },
      { id: 'mid', dependsOn: ['hub'], weight: 4 },
      { id: 'end', dependsOn: ['mid'], weight: 8 },
    ] });
    expect(plan.topologicalOrder).toEqual(['hub', 'leaf', 'mid', 'end']);
    expect(plan.readyOrder).toEqual(['hub', 'mid', 'leaf', 'end']);
    expect(plan.criticalPathWeight).toBe(14);
    expect(plan.totalWeight).toBe(24);
    expect(plan.nodes.get('hub')).toMatchObject({
      criticalPathTail: 14, remainingSerialSteps: 3, downstreamIds: ['end', 'mid'], downstreamCount: 2,
    });
    expect(compareDagPriority(plan.nodes.get('hub')!, plan.nodes.get('leaf')!)).toBeLessThan(0);
  });

  it('tracks independent weight and serial-step paths without double-counting diamonds', () => {
    const plan = planDag({ nodes: [
      { id: 'root', weight: 2, steps: 2 },
      { id: 'left', dependsOn: ['root'], weight: 8, steps: 1 },
      { id: 'right', dependsOn: ['root'], weight: 3, steps: 5 },
      { id: 'sink', dependsOn: ['left', 'right'], weight: 1, steps: 1 },
    ] });
    expect(plan.nodes.get('root')).toMatchObject({
      criticalPathTail: 11, remainingSerialSteps: 8, downstreamIds: ['left', 'right', 'sink'], downstreamCount: 3,
    });
    expect(plan.nodes.get('left')).toMatchObject({ criticalPathTail: 9, remainingSerialSteps: 2 });
    expect(plan.nodes.get('right')).toMatchObject({ criticalPathTail: 4, remainingSerialSteps: 6 });
    expect(plan.criticalPathWeight).toBe(11);
  });

  it('counts tied paths exactly and reports only nodes on every longest path', () => {
    const plan = planDag({ nodes: [
      { id: 'root', weight: 1 },
      { id: 'left', dependsOn: ['root'], weight: 3 },
      { id: 'right', dependsOn: ['root'], weight: 3 },
      { id: 'sink', dependsOn: ['left', 'right'], weight: 1 },
    ] });
    expect(plan.criticalPaths).toEqual([['root', 'left', 'sink'], ['root', 'right', 'sink']]);
    expect(plan.nodesOnAllCriticalPaths).toEqual(['root', 'sink']);
    expect(plan.nodes.get('left')?.onAllCriticalPaths).toBe(false);
    const capped = planDag({ nodes: [
      { id: 'root' }, { id: 'left', dependsOn: ['root'] }, { id: 'right', dependsOn: ['root'] },
      { id: 'sink', dependsOn: ['left', 'right'] },
    ], maxCriticalPaths: 1 });
    expect(capped.criticalPaths).toHaveLength(1);
    expect(capped.nodesOnAllCriticalPaths).toEqual(['root', 'sink']);
  });

  it('reports unweighted levels, width and serialization separately from costs', () => {
    const plan = planDag({ nodes: [
      { id: 'a', weight: 100 }, { id: 'b', weight: 1 },
      { id: 'c', dependsOn: ['a'], weight: 1 }, { id: 'd', dependsOn: ['b'], weight: 1 },
    ] });
    expect(plan).toMatchObject({ criticalPathLength: 2, maxConcurrentNodes: 2, effectiveParallelWidth: 2, serializationRatio: 0.333 });
    expect(plan.nodes.get('d')?.level).toBe(1);
    expect(planDag({ nodes: [] })).toMatchObject({
      topologicalOrder: [], readyOrder: [], criticalPathWeight: 0, criticalPathLength: 0,
      maxConcurrentNodes: 0, effectiveParallelWidth: 0, serializationRatio: 0,
    });
  });

  it('supports completed prerequisites, custom ready ordering and lexical ties', () => {
    const nodes = [
      { id: 'done', weight: 100 }, { id: 'ready', dependsOn: ['done'], weight: 1 },
      { id: 'other', weight: 2 }, { id: 'tie', weight: 2 },
    ];
    const plan = planDag({ nodes, completed: new Set(['done']) });
    expect(plan.readyOrder).toEqual(['other', 'tie', 'ready']);
    expect(plan.nodes.get('done')?.criticalPathTail).toBe(101);
    expect(planDag({ nodes, compare: (a, b) => b.id.localeCompare(a.id) }).readyOrder[0]).toBe('tie');
  });

  it('validates unknown dependencies, duplicate IDs, cycles and invalid numeric options', () => {
    expect(() => planDag({ nodes: [{ id: 'a', dependsOn: ['missing'] }], label: 'Tasks' }))
      .toThrow('Tasks: node "a" depends on unknown node "missing"');
    expect(() => planDag({ nodes: [{ id: 'a' }, { id: 'a' }] })).toThrow(/duplicate node/);
    expect(() => planDag({ nodes: [{ id: 'a', dependsOn: ['b'] }, { id: 'b', dependsOn: ['a'] }], label: 'Tasks' }))
      .toThrow(FlowCycleError);
    expect(() => planDag({ nodes: [{ id: 'a', weight: -1 }] })).toThrow(/weight/);
    expect(() => planDag({ nodes: [{ id: 'a', steps: Number.NaN }] })).toThrow(/steps/);
    expect(() => planDag({ nodes: [], maxCriticalPaths: -1 })).toThrow(/maxCriticalPaths/);
  });

  it('keeps zero-weight nodes in tied paths and preserves lexical path sampling', () => {
    const plan = planDag({ nodes: [
      { id: 'root', weight: 0 }, { id: 'b', dependsOn: ['root'], weight: 0 },
      { id: 'a', dependsOn: ['root'], weight: 0 },
    ] });
    expect(plan.criticalPaths).toEqual([['root', 'a'], ['root', 'b']]);
    expect(plan.nodesOnAllCriticalPaths).toEqual(['root']);
    expect(planDag({ nodes: [{ id: 'root', weight: 0 }], maxCriticalPaths: 0 }).nodesOnAllCriticalPaths).toEqual(['root']);
  });
});
