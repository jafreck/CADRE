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
    expect(plan).not.toHaveProperty('criticalPaths');
    expect(plan.getCriticalPaths).toEqual(expect.any(Function));
    expect(plan.nodes.get('hub')).toMatchObject({
      criticalPathTail: 14, remainingSerialSteps: 3, downstreamIds: ['end', 'mid'], downstreamCount: 2,
    });
    expect(compareDagPriority(plan.nodes.get('hub')!, plan.nodes.get('leaf')!)).toBeLessThan(0);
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
    expect(plan.criticalPathWeight).toBe(11);
  });

  it('derives weighted path length and structural depth from one weight per node', () => {
    const plan = planDag({ nodes: [
      { id: 'heavy', weight: 100 }, { id: 'heavy-end', dependsOn: ['heavy'], weight: 1 },
      { id: 'long', weight: 40 }, { id: 'long-mid', dependsOn: ['long'], weight: 40 },
      { id: 'long-end', dependsOn: ['long-mid'], weight: 1 },
    ] });
    expect(plan).toMatchObject({ criticalPathWeight: 101, criticalPathLength: 2, maxDependencyDepth: 3 });
    expect(plan.getCriticalPaths()).toEqual([['heavy', 'heavy-end']]);

    const tied = planDag({ nodes: [
      { id: 'short', weight: 10 },
      { id: 'root', weight: 5 }, { id: 'middle', dependsOn: ['root'], weight: 0 },
      { id: 'end', dependsOn: ['middle'], weight: 5 },
    ] });
    expect(tied).toMatchObject({ criticalPathWeight: 10, criticalPathLength: 3, maxDependencyDepth: 3 });
    expect(tied.getCriticalPaths()).toEqual([['root', 'middle', 'end'], ['short']]);
  });

  it('compares fractional weights exactly across forward and backward paths', () => {
    const chain = planDag({ nodes: [
      { id: 'a', weight: 0.1 }, { id: 'b', dependsOn: ['a'], weight: 0.1 },
      { id: 'c', dependsOn: ['b'], weight: 0.2 },
    ] });
    expect(chain.criticalPathWeight).toBe(0.4);
    expect(chain.totalWeight).toBe(0.4);
    expect(chain.nodesOnAllCriticalPaths).toEqual(['a', 'b', 'c']);
    expect(chain.getCriticalPaths()).toEqual([['a', 'b', 'c']]);

    const tied = planDag({ nodes: [
      { id: 'root', weight: 0.1 },
      { id: 'left', dependsOn: ['root'], weight: 0.2 },
      { id: 'right', dependsOn: ['root'], weight: 0.1 },
      { id: 'right-end', dependsOn: ['right'], weight: 0.1 },
      { id: 'sink', dependsOn: ['left', 'right-end'], weight: 0.1 },
    ] });
    expect(tied.criticalPathWeight).toBe(0.4);
    expect(tied.nodesOnAllCriticalPaths).toEqual(['root', 'sink']);
    expect(tied.getCriticalPaths()).toEqual([['root', 'left', 'sink'], ['root', 'right', 'right-end', 'sink']]);

    const distinct = planDag({ nodes: [
      { id: 'lower', weight: 0.3 }, { id: 'higher', weight: 0.30000000000000004 },
    ] });
    expect(distinct.nodesOnAllCriticalPaths).toEqual(['higher']);
    expect(distinct.getCriticalPaths()).toEqual([['higher']]);
    expect(planDag({ nodes: [{ id: 'small', weight: 5e-324 }] }).criticalPathWeight).toBe(5e-324);

    const fine = planDag({ nodes: [{ id: 'fine', weight: 0.1 }, { id: 'tiny', weight: 0.00000000000000000001 }] });
    const coarse = planDag({ nodes: [{ id: 'coarse', weight: 0.2 }] });
    expect(compareDagPriority(fine.nodes.get('fine')!, coarse.nodes.get('coarse')!)).toBeGreaterThan(0);
  });

  it('enumerates deep paths iteratively and keeps downstream IDs lazy', () => {
    const nodes = Array.from({ length: 10_000 }, (_, index) => ({
      id: `n${index}`, ...(index > 0 ? { dependsOn: [`n${index - 1}`] } : {}),
    }));
    const plan = planDag({ nodes });
    expect(plan.criticalPathWeight).toBe(10_000);
    expect(plan.nodes.get('n0')?.downstreamCount).toBe(9_999);
    const paths = plan.getCriticalPaths(1);
    expect(paths).toHaveLength(1);
    expect(paths[0]).toHaveLength(10_000);
    expect(paths[0]?.[0]).toBe('n0');
    expect(paths[0]?.at(-1)).toBe('n9999');
  });

  it('counts tied paths exactly and reports only nodes on every longest path', () => {
    const plan = planDag({ nodes: [
      { id: 'root', weight: 1 },
      { id: 'left', dependsOn: ['root'], weight: 3 },
      { id: 'right', dependsOn: ['root'], weight: 3 },
      { id: 'sink', dependsOn: ['left', 'right'], weight: 1 },
    ] });
    expect(plan.getCriticalPaths()).toEqual([['root', 'left', 'sink'], ['root', 'right', 'sink']]);
    expect(plan.nodesOnAllCriticalPaths).toEqual(['root', 'sink']);
    expect(plan.nodes.get('left')?.onAllCriticalPaths).toBe(false);
    const capped = planDag({ nodes: [
      { id: 'root' }, { id: 'left', dependsOn: ['root'] }, { id: 'right', dependsOn: ['root'] },
      { id: 'sink', dependsOn: ['left', 'right'] },
    ] });
    expect(capped.getCriticalPaths(1)).toHaveLength(1);
    expect(capped.nodesOnAllCriticalPaths).toEqual(['root', 'sink']);
    expect(capped.getCriticalPaths(0)).toEqual([]);
    expect(capped.getCriticalPaths()).toHaveLength(2);
  });

  it('reports unweighted levels, width and serialization separately from costs', () => {
    const plan = planDag({ nodes: [
      { id: 'a', weight: 100 }, { id: 'b', weight: 1 },
      { id: 'c', dependsOn: ['a'], weight: 1 }, { id: 'd', dependsOn: ['b'], weight: 1 },
    ] });
    expect(plan).toMatchObject({ criticalPathLength: 2, maxDependencyDepth: 2, maxConcurrentNodes: 2, effectiveParallelWidth: 2, serializationRatio: 0.333 });
    expect(plan.nodes.get('d')?.level).toBe(1);
    expect(planDag({ nodes: [] })).toMatchObject({
      topologicalOrder: [], readyOrder: [], criticalPathWeight: 0, criticalPathLength: 0, maxDependencyDepth: 0,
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
    expect(() => planDag({ nodes: [{ id: 'a', weight: Number.NaN }] })).toThrow(/weight/);
    expect(() => planDag({ nodes: [] }).getCriticalPaths(-1)).toThrow(/limit/);
    expect(() => planDag({ nodes: [] }).getCriticalPaths(1.5)).toThrow(/limit/);
    expect(() => planDag({ nodes: [{ id: 'a', weight: Number.MAX_VALUE }, { id: 'b', weight: Number.MAX_VALUE }] }))
      .toThrow(/aggregate weight/);
  });

  it('keeps zero-weight nodes in tied paths and preserves lexical path sampling', () => {
    const plan = planDag({ nodes: [
      { id: 'root', weight: 0 }, { id: 'b', dependsOn: ['root'], weight: 0 },
      { id: 'a', dependsOn: ['root'], weight: 0 },
    ] });
    expect(plan.getCriticalPaths()).toEqual([['root', 'a'], ['root', 'b']]);
    expect(plan.nodesOnAllCriticalPaths).toEqual(['root']);
    expect(planDag({ nodes: [{ id: 'root', weight: 0 }] }).nodesOnAllCriticalPaths).toEqual(['root']);
  });
});
