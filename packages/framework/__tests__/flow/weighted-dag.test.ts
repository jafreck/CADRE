import { describe, expect, it } from 'vitest';
import { FlowCycleError, planDag } from '@cadre-dev/framework/flow';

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
    expect(plan).not.toHaveProperty('getCriticalPaths');
    expect(plan).not.toHaveProperty('criticalPathWeight');
    expect(plan).not.toHaveProperty('criticalPathLength');
    expect(plan).not.toHaveProperty('totalWeight');
    expect(plan.nodes.get('hub')).toMatchObject({
      criticalPathTail: 14, remainingSerialSteps: 3, downstreamIds: ['end', 'mid'], downstreamCount: 2,
    });
    expect(plan.nodes.get('hub')).not.toHaveProperty('level');
    expect(plan.nodes.get('hub')).not.toHaveProperty('id');
  });

  it('derives structural serial steps separately from weighted path cost without double-counting diamonds', () => {
    const plan = planDag({ nodes: [
      { id: 'root', weight: 2 },
      { id: 'left', dependsOn: ['root'], weight: 8 },
      { id: 'right', dependsOn: ['root'], weight: 3 },
      { id: 'sink', dependsOn: ['left', 'right'], weight: 1 },
    ] });
    expect(plan.nodes.get('root')).toMatchObject({
      criticalPathTail: 11, remainingSerialSteps: 3, downstreamIds: ['left', 'right', 'sink'], downstreamCount: 3,
    });
    expect(plan.nodes.get('left')).toMatchObject({ criticalPathTail: 9, remainingSerialSteps: 2 });
    expect(plan.nodes.get('right')).toMatchObject({ criticalPathTail: 4, remainingSerialSteps: 2 });
    expect(plan.nodes.get('sink')?.criticalPathTail).toBe(1);
  });

  it('derives weighted tails and structural depth from one weight per node', () => {
    const plan = planDag({ nodes: [
      { id: 'heavy', weight: 100 }, { id: 'heavy-end', dependsOn: ['heavy'], weight: 1 },
      { id: 'long', weight: 40 }, { id: 'long-mid', dependsOn: ['long'], weight: 40 },
      { id: 'long-end', dependsOn: ['long-mid'], weight: 1 },
    ] });
    expect(plan.maxDependencyDepth).toBe(3);
    expect(plan.nodes.get('heavy')?.criticalPathTail).toBe(101);
    expect(plan.nodes.get('long')?.criticalPathTail).toBe(81);
    expect(plan.readyOrder[0]).toBe('heavy');

    const tied = planDag({ nodes: [
      { id: 'short', weight: 10 },
      { id: 'root', weight: 5 }, { id: 'middle', dependsOn: ['root'], weight: 0 },
      { id: 'end', dependsOn: ['middle'], weight: 5 },
    ] });
    expect(tied.maxDependencyDepth).toBe(3);
    expect(tied.nodes.get('root')?.criticalPathTail).toBe(10);
    expect(tied.nodes.get('short')?.criticalPathTail).toBe(10);
    expect(tied.readyOrder).toEqual(['root', 'short', 'middle', 'end']);
  });

  it('compares fractional weights exactly in tails and ready ordering', () => {
    const chain = planDag({ nodes: [
      { id: 'a', weight: 0.1 }, { id: 'b', dependsOn: ['a'], weight: 0.1 },
      { id: 'c', dependsOn: ['b'], weight: 0.2 },
    ] });
    expect(chain.nodes.get('a')?.criticalPathTail).toBe(0.4);
    expect(chain.nodes.get('b')?.criticalPathTail).toBe(0.3);

    const tied = planDag({ nodes: [
      { id: 'root', weight: 0.1 },
      { id: 'left', dependsOn: ['root'], weight: 0.2 },
      { id: 'right', dependsOn: ['root'], weight: 0.1 },
      { id: 'right-end', dependsOn: ['right'], weight: 0.1 },
      { id: 'sink', dependsOn: ['left', 'right-end'], weight: 0.1 },
    ] });
    expect(tied.nodes.get('root')?.criticalPathTail).toBe(0.4);
    expect(tied.readyOrder).toEqual(['root', 'right', 'left', 'right-end', 'sink']);

    const distinct = planDag({ nodes: [
      { id: 'lower', weight: 0.3 }, { id: 'higher', weight: 0.30000000000000004 },
    ] });
    expect(distinct.readyOrder).toEqual(['higher', 'lower']);
    expect(planDag({ nodes: [{ id: 'small', weight: 5e-324 }] }).nodes.get('small')?.criticalPathTail).toBe(5e-324);

    const fine = planDag({ nodes: [
      { id: 'fine', weight: 0.1 }, { id: 'tiny', dependsOn: ['fine'], weight: 0.00000000000000000001 },
      { id: 'coarse', weight: 0.1 }, { id: 'zero', dependsOn: ['coarse'], weight: 0 },
    ] });
    expect(fine.nodes.get('fine')?.criticalPathTail).toBe(fine.nodes.get('coarse')?.criticalPathTail);
    expect(fine.readyOrder[0]).toBe('fine');
  });

  it('handles deep DAGs iteratively and keeps downstream IDs lazy', () => {
    const nodes = Array.from({ length: 10_000 }, (_, index) => ({
      id: `n${index}`, ...(index > 0 ? { dependsOn: [`n${index - 1}`] } : {}),
    }));
    const plan = planDag({ nodes });
    expect(plan.maxDependencyDepth).toBe(10_000);
    expect(plan.nodes.get('n0')?.criticalPathTail).toBe(10_000);
    expect(plan.nodes.get('n0')?.remainingSerialSteps).toBe(10_000);
    expect(plan.nodes.get('n0')?.downstreamCount).toBe(9_999);
    expect(plan.nodes.get('n0')?.downstreamIds.at(-1)).toBe('n9999');
    expect(plan.topologicalOrder.at(-1)).toBe('n9999');
    expect(plan.readyOrder.at(-1)).toBe('n9999');
  });

  it('orders tied ready nodes lexically without double-counting a diamond', () => {
    const plan = planDag({ nodes: [
      { id: 'root', weight: 1 },
      { id: 'left', dependsOn: ['root'], weight: 3 },
      { id: 'right', dependsOn: ['root'], weight: 3 },
      { id: 'sink', dependsOn: ['left', 'right'], weight: 1 },
    ] });
    expect(plan.readyOrder).toEqual(['root', 'left', 'right', 'sink']);
    expect(plan.nodes.get('root')).toMatchObject({ criticalPathTail: 5, downstreamCount: 3 });
    expect(plan.nodes.get('left')?.criticalPathTail).toBe(4);
    expect(plan.nodes.get('right')?.criticalPathTail).toBe(4);
  });

  it('reports unweighted levels, width and serialization separately from costs', () => {
    const plan = planDag({ nodes: [
      { id: 'a', weight: 100 }, { id: 'b', weight: 1 },
      { id: 'c', dependsOn: ['a'], weight: 1 }, { id: 'd', dependsOn: ['b'], weight: 1 },
    ] });
    expect(plan).toMatchObject({ maxDependencyDepth: 2, maxConcurrentNodes: 2, effectiveParallelWidth: 2, serializationRatio: 0.333 });
    expect(plan.nodes.get('d')?.remainingSerialSteps).toBe(1);
    expect(planDag({ nodes: [] })).toMatchObject({
      topologicalOrder: [], readyOrder: [], maxDependencyDepth: 0,
      maxConcurrentNodes: 0, effectiveParallelWidth: 0, serializationRatio: 0,
    });
  });

  it('supports completed prerequisites and lexical ties', () => {
    const nodes = [
      { id: 'done', weight: 100 }, { id: 'ready', dependsOn: ['done'], weight: 1 },
      { id: 'other', weight: 2 }, { id: 'tie', weight: 2 },
    ];
    const plan = planDag({ nodes, completed: new Set(['done']) });
    expect(plan.readyOrder).toEqual(['other', 'tie', 'ready']);
    expect(plan.nodes.get('done')?.criticalPathTail).toBe(101);
    expect(planDag({ nodes: [{ id: 'b' }, { id: 'a' }] }).readyOrder).toEqual(['a', 'b']);
  });

  it('validates unknown dependencies, duplicate IDs, cycles and invalid numeric options', () => {
    expect(() => planDag({ nodes: [{ id: 'a', dependsOn: ['missing'] }], label: 'Tasks' }))
      .toThrow('Tasks: node "a" depends on unknown node "missing"');
    expect(() => planDag({ nodes: [{ id: 'a' }, { id: 'a' }] })).toThrow(/duplicate node/);
    expect(() => planDag({ nodes: [{ id: 'a', dependsOn: ['b'] }, { id: 'b', dependsOn: ['a'] }], label: 'Tasks' }))
      .toThrow(FlowCycleError);
    expect(() => planDag({ nodes: [{ id: 'a', weight: -1 }] })).toThrow(/weight/);
    expect(() => planDag({ nodes: [{ id: 'a', weight: Number.NaN }] })).toThrow(/weight/);
    expect(() => planDag({ nodes: [{ id: 'a', weight: Number.MAX_VALUE }, { id: 'b', dependsOn: ['a'], weight: Number.MAX_VALUE }] }))
      .toThrow(/aggregate weight/);
    expect(planDag({ nodes: [{ id: 'a', weight: Number.MAX_VALUE }, { id: 'b', weight: Number.MAX_VALUE }] }).readyOrder)
      .toEqual(['a', 'b']);
  });

  it('keeps zero-weight nodes and their structural depth', () => {
    const plan = planDag({ nodes: [
      { id: 'root', weight: 0 }, { id: 'b', dependsOn: ['root'], weight: 0 },
      { id: 'a', dependsOn: ['root'], weight: 0 },
    ] });
    expect(plan.readyOrder).toEqual(['root', 'a', 'b']);
    expect(plan.maxDependencyDepth).toBe(2);
    expect(plan.nodes.get('root')?.remainingSerialSteps).toBe(2);
    expect(planDag({ nodes: [{ id: 'root', weight: 0 }] }).readyOrder).toEqual(['root']);
  });
});
