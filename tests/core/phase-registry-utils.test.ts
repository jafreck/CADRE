import { describe, expect, it } from 'vitest';
import {
  buildGateMap,
  getPhase,
  getPhaseCount,
  getPhaseSubset,
  isLastPhase,
} from '../../src/core/pipeline/phase-registry.js';
import type { PhaseManifestEntry } from '../../src/core/pipeline/phase-registry.js';
import type { PhaseContext, PhaseExecutor } from '../../src/core/pipeline/phase-executor.js';
import type { GateResult } from '@cadre-dev/framework/runtime';

function makeExecutor(id: number, name: string): PhaseExecutor<PhaseContext> {
  return { id, name, execute: async () => `output-${id}` };
}

function makeManifestEntry(
  id: number,
  name: string,
  gate: { validate: () => Promise<GateResult> } | null = null,
): PhaseManifestEntry<PhaseContext> {
  return {
    id,
    name,
    executorFactory: () => makeExecutor(id, name),
    gate,
    critical: true,
    includeInReviewResponse: false,
  };
}

const phases = [
  { id: 1, name: 'Analysis', critical: true },
  { id: 2, name: 'Planning', critical: true },
  { id: 3, name: 'Implementation', critical: true },
  { id: 4, name: 'Integration', critical: false },
  { id: 5, name: 'PR Composition', critical: false },
];

describe('phase registry utilities', () => {
  describe('getPhase', () => {
    it('returns phase by id', () => {
      expect(getPhase(3, phases)).toEqual({ id: 3, name: 'Implementation', critical: true });
    });

    it('returns undefined for non-existent id', () => {
      expect(getPhase(99, phases)).toBeUndefined();
    });
  });

  describe('getPhaseCount', () => {
    it('returns the number of phases', () => {
      expect(getPhaseCount(phases)).toBe(5);
    });
  });

  describe('getPhaseSubset', () => {
    it('filters phases by id', () => {
      const subset = getPhaseSubset([1, 3, 5], phases);
      expect(subset.map((p) => p.id)).toEqual([1, 3, 5]);
    });

    it('returns empty for no matches', () => {
      expect(getPhaseSubset([99], phases)).toEqual([]);
    });
  });

  describe('isLastPhase', () => {
    it('returns true for the last phase', () => {
      expect(isLastPhase(5, phases)).toBe(true);
    });

    it('returns false for non-last phases', () => {
      expect(isLastPhase(3, phases)).toBe(false);
    });
  });
});

describe('buildGateMap', () => {
  it('creates gate map from manifest entries, omitting null gates', () => {
    const gate1 = { validate: async () => ({ status: 'pass' as const, errors: [], warnings: [] }) };
    const manifest = [
      makeManifestEntry(1, 'Phase 1', gate1),
      makeManifestEntry(2, 'Phase 2', null),
    ];
    const map = buildGateMap(manifest);
    expect(map[1]).toBe(gate1);
    expect(map[2]).toBeUndefined();
  });
});
