import { describe, it, expect, vi } from 'vitest';
import {
  PHASE_MANIFEST,
  getPhase,
  getPhaseCount,
  getPhaseSubset,
  isLastPhase,
  buildGateMap,
} from '../src/core/pipeline/phase-registry.js';

describe('PHASE_MANIFEST & phase lookup helpers', () => {
  describe('PHASE_MANIFEST', () => {
    it('should have 5 phases', () => {
      expect(PHASE_MANIFEST).toHaveLength(5);
    });

    it('should have IDs from 1 to 5 in order', () => {
      const ids = PHASE_MANIFEST.map((p) => p.id);
      expect(ids).toEqual([1, 2, 3, 4, 5]);
    });

    it('should mark all phases as critical', () => {
      for (const entry of PHASE_MANIFEST) {
        expect(entry.critical).toBe(true);
      }
    });

    it('should have expected phase names', () => {
      expect(PHASE_MANIFEST[0].name).toBe('Analysis & Scouting');
      expect(PHASE_MANIFEST[1].name).toBe('Planning');
      expect(PHASE_MANIFEST[2].name).toBe('Implementation');
      expect(PHASE_MANIFEST[3].name).toBe('Integration Verification');
      expect(PHASE_MANIFEST[4].name).toBe('PR Composition');
    });

    it('should include gates for phases 1–4 and null for phase 5', () => {
      expect(PHASE_MANIFEST[0].gate).not.toBeNull();
      expect(PHASE_MANIFEST[1].gate).not.toBeNull();
      expect(PHASE_MANIFEST[2].gate).not.toBeNull();
      expect(PHASE_MANIFEST[3].gate).not.toBeNull();
      expect(PHASE_MANIFEST[4].gate).toBeNull();
    });

    it('should mark phases 3, 4, 5 as includeInReviewResponse and phases 1, 2 as not', () => {
      expect(PHASE_MANIFEST[0].includeInReviewResponse).toBe(false);
      expect(PHASE_MANIFEST[1].includeInReviewResponse).toBe(false);
      expect(PHASE_MANIFEST[2].includeInReviewResponse).toBe(true);
      expect(PHASE_MANIFEST[3].includeInReviewResponse).toBe(true);
      expect(PHASE_MANIFEST[4].includeInReviewResponse).toBe(true);
    });

    it('should have executorFactory functions for each entry', () => {
      for (const entry of PHASE_MANIFEST) {
        expect(typeof entry.executorFactory).toBe('function');
      }
    });
  });

  describe('getPhase', () => {
    it('should return the correct phase for a valid ID', () => {
      const phase = getPhase(1);
      expect(phase).toBeDefined();
      expect(phase!.name).toBe('Analysis & Scouting');
    });

    it('should return undefined for invalid ID', () => {
      expect(getPhase(0)).toBeUndefined();
      expect(getPhase(6)).toBeUndefined();
    });
  });

  describe('getPhaseCount', () => {
    it('should return 5', () => {
      expect(getPhaseCount()).toBe(5);
    });
  });

  describe('isLastPhase', () => {
    it('should return true for phase 5', () => {
      expect(isLastPhase(5)).toBe(true);
    });

    it('should return false for other phases', () => {
      expect(isLastPhase(1)).toBe(false);
      expect(isLastPhase(3)).toBe(false);
    });
  });

  describe('getPhaseSubset', () => {
    it('should return phases matching the given IDs in phase-ID order', () => {
      const subset = getPhaseSubset([3, 4, 5]);
      expect(subset).toHaveLength(3);
      expect(subset.map((p) => p.id)).toEqual([3, 4, 5]);
    });

    it('should return phases in phase-ID order regardless of input order', () => {
      const subset = getPhaseSubset([5, 3]);
      expect(subset.map((p) => p.id)).toEqual([3, 5]);
    });

    it('should return an empty array for unknown IDs', () => {
      expect(getPhaseSubset([99, 100])).toEqual([]);
    });

    it('should return only matching phases when given a mixed list', () => {
      const subset = getPhaseSubset([2, 99]);
      expect(subset).toHaveLength(1);
      expect(subset[0].id).toBe(2);
    });

    it('should return PhaseDefinition objects with correct names', () => {
      const subset = getPhaseSubset([3, 5]);
      expect(subset[0].name).toBe('Implementation');
      expect(subset[1].name).toBe('PR Composition');
    });
  });
});

describe('buildGateMap', () => {
  it('should return a record with keys 1, 2, 3, 4', () => {
    const gateMap = buildGateMap();
    const keys = Object.keys(gateMap).map(Number).sort((a, b) => a - b);
    expect(keys).toEqual([1, 2, 3, 4]);
  });

  it('should not include phase 5 (no gate)', () => {
    const gateMap = buildGateMap();
    expect(gateMap[5]).toBeUndefined();
  });

  it('should return gate objects with a validate function for each phase', () => {
    const gateMap = buildGateMap();
    for (const key of [1, 2, 3, 4]) {
      expect(typeof gateMap[key].validate).toBe('function');
    }
  });

  it('should return independent gate maps on each call', () => {
    const m1 = buildGateMap();
    const m2 = buildGateMap();
    expect(m1).not.toBe(m2);
  });

  it('should accept a custom manifest', async () => {
    const customGate = {
      validate: vi.fn().mockResolvedValue({ status: 'pass', errors: [], warnings: [] }),
    };
    const gateMap = buildGateMap([
      {
        id: 1,
        name: 'Custom',
        executorFactory: () => ({ id: 1, name: 'Custom', execute: vi.fn() }),
        gate: customGate,
        critical: true,
        includeInReviewResponse: false,
      },
    ]);
    await gateMap[1].validate({ artifactsDir: '.', workspacePath: '.' });
    expect(customGate.validate).toHaveBeenCalledOnce();
  });
});
