import { describe, it, expect } from 'vitest';
import { TokenTracker } from '../../../src/runtime/budget/token-tracker.js';
import type { TokenRecord, TokenSummary } from '../../../src/runtime/budget/token-tracker.js';

describe('TokenTracker (agent-runtime)', () => {
  function setupTracker(): TokenTracker {
    const tracker = new TokenTracker();
    tracker.record('1', 'alpha', 1, 100);
    tracker.record('1', 'beta', 2, 200);
    tracker.record('2', 'alpha', 1, 300, 100, 200);
    return tracker;
  }

  describe('record and getTotal', () => {
    it('should return 0 for a fresh tracker', () => {
      expect(new TokenTracker().getTotal()).toBe(0);
    });

    it('should sum all recorded tokens', () => {
      expect(setupTracker().getTotal()).toBe(600);
    });
  });

  describe('getWorkItemTotal', () => {
    it('should return tokens for a known issue', () => {
      const tracker = setupTracker();
      expect(tracker.getWorkItemTotal('1')).toBe(300);
      expect(tracker.getWorkItemTotal('2')).toBe(300);
    });

    it('should return 0 for an unknown issue', () => {
      expect(setupTracker().getWorkItemTotal('999')).toBe(0);
    });
  });

  describe('getByAgent', () => {
    it('should aggregate tokens by agent name', () => {
      const byAgent = setupTracker().getByAgent();
      expect(byAgent['alpha']).toBe(400);
      expect(byAgent['beta']).toBe(200);
    });
  });

  describe('getByWorkItem', () => {
    it('should aggregate tokens by issue number', () => {
      const byWorkItem = setupTracker().getByWorkItem();
      expect(byWorkItem['1']).toBe(300);
      expect(byWorkItem['2']).toBe(300);
    });
  });

  describe('getByPhase', () => {
    it('should aggregate tokens by phase', () => {
      const byPhase = setupTracker().getByPhase();
      expect(byPhase[1]).toBe(400);
      expect(byPhase[2]).toBe(200);
    });
  });

  describe('checkFleetBudget', () => {
    it('should return ok when no budget is set', () => {
      expect(setupTracker().checkFleetBudget()).toBe('ok');
    });

    it('should return ok when budget is undefined', () => {
      expect(setupTracker().checkFleetBudget(undefined)).toBe('ok');
    });

    it('should return ok when usage is under 80%', () => {
      expect(setupTracker().checkFleetBudget(10000)).toBe('ok');
    });

    it('should return warning when usage is between 80% and 100%', () => {
      // 600 is 80% of 750
      expect(setupTracker().checkFleetBudget(750)).toBe('warning');
    });

    it('warns at the inclusive limit and agrees with isWithinBudget', () => {
      const tracker = setupTracker();
      expect(tracker.checkFleetBudget(600)).toBe('warning');
      expect(tracker.isWithinBudget(600)).toBe(true);
    });

    it('should return exceeded when usage exceeds the budget', () => {
      expect(setupTracker().checkFleetBudget(500)).toBe('exceeded');
    });

    it('should return ok when budget is 0 (falsy)', () => {
      expect(setupTracker().checkFleetBudget(0)).toBe('ok');
    });
  });

  describe('checkWorkItemBudget', () => {
    it('should return ok when no budget is set', () => {
      expect(setupTracker().checkWorkItemBudget('1')).toBe('ok');
    });

    it('should return ok when under 80%', () => {
      expect(setupTracker().checkWorkItemBudget('1', 10000)).toBe('ok');
    });

    it('should return warning at 80% threshold', () => {
      // issue 1 has 300; 300 / 375 = 0.8
      expect(setupTracker().checkWorkItemBudget('1', 375)).toBe('warning');
    });

    it('warns at budget and reports exceeded only above it', () => {
      expect(setupTracker().checkWorkItemBudget('1', 300)).toBe('warning');
      expect(setupTracker().checkWorkItemBudget('1', 299)).toBe('exceeded');
    });
  });

  describe('getSummary', () => {
    it('should return a complete summary object', () => {
      const summary: TokenSummary = setupTracker().getSummary();
      expect(summary.total).toBe(600);
      expect(summary.recordCount).toBe(3);
      expect(Object.keys(summary.byAgent)).toHaveLength(2);
      expect(Object.keys(summary.byWorkItem)).toHaveLength(2);
      expect(Object.keys(summary.byPhase)).toHaveLength(2);
    });
  });

  describe('exportRecords / importRecords', () => {
    it('should round-trip records between tracker instances', () => {
      const tracker = setupTracker();
      const exported: TokenRecord[] = tracker.exportRecords();

      const tracker2 = new TokenTracker();
      tracker2.importRecords(exported);

      expect(tracker2.getTotal()).toBe(600);
      expect(tracker2.getWorkItemTotal('1')).toBe(300);
    });

    it('should produce independent copies of the records array', () => {
      const tracker = setupTracker();
      const exported = tracker.exportRecords();
      const tracker2 = new TokenTracker();
      tracker2.importRecords(exported);

      tracker.record('1', 'gamma', 3, 500);
      expect(tracker2.getTotal()).toBe(600);
    });

    it('should export records with input/output fields when provided', () => {
      const records = setupTracker().exportRecords();
      const withIO = records.find((r) => r.input !== undefined);
      expect(withIO).toBeDefined();
      expect(withIO!.input).toBe(100);
      expect(withIO!.output).toBe(200);
    });

    it('should export records with undefined input/output when not provided', () => {
      const records = setupTracker().exportRecords();
      const withoutIO = records.find((r) => r.agent === 'alpha' && r.workItemId === '1');
      expect(withoutIO!.input).toBeUndefined();
      expect(withoutIO!.output).toBeUndefined();
    });
  });

  describe('record with input/output tokens', () => {
    it('should store input and output on the record', () => {
      const tracker = new TokenTracker();
      tracker.record('10', 'agent', 1, 500, 200, 300);
      const records = tracker.exportRecords();
      expect(records[0].input).toBe(200);
      expect(records[0].output).toBe(300);
      expect(records[0].tokens).toBe(500);
    });
  });

  describe('timestamp', () => {
    it('should include an ISO timestamp on each record', () => {
      const tracker = new TokenTracker();
      tracker.record('1', 'test', 1, 100);
      const records = tracker.exportRecords();
      expect(records[0].timestamp).toBeTruthy();
      // Validate ISO 8601 format
      expect(new Date(records[0].timestamp).toISOString()).toBe(records[0].timestamp);
    });
  });

  describe('loadFromAggregates', () => {
    it('should restore total from aggregates', () => {
      const tracker = new TokenTracker();
      tracker.loadFromAggregates({ total: 5000 });
      expect(tracker.getTotal()).toBe(5000);
    });

    it('should restore byAgent from aggregates', () => {
      const tracker = new TokenTracker();
      tracker.loadFromAggregates({
        total: 5000,
        byAgent: { alpha: 3000, beta: 2000 },
      });
      expect(tracker.getTotal()).toBe(5000);
      const byAgent = tracker.getByAgent();
      expect(byAgent['alpha']).toBe(3000);
      expect(byAgent['beta']).toBe(2000);
    });

    it('should restore byPhase from aggregates', () => {
      const tracker = new TokenTracker();
      tracker.loadFromAggregates({
        total: 5000,
        byPhase: { 1: 3000, 2: 2000 },
      });
      expect(tracker.getTotal()).toBe(5000);
      const byPhase = tracker.getByPhase();
      expect(byPhase[1]).toBe(3000);
      expect(byPhase[2]).toBe(2000);
    });

    it('should combine with subsequent record() calls', () => {
      const tracker = new TokenTracker();
      tracker.loadFromAggregates({ total: 1000, byAgent: { alpha: 1000 } });
      tracker.record('1', 'alpha', 1, 500);
      expect(tracker.getTotal()).toBe(1500);
      expect(tracker.getByAgent()['alpha']).toBe(1500);
    });

    it('should accumulate across multiple loadFromAggregates calls', () => {
      const tracker = new TokenTracker();
      tracker.loadFromAggregates({ total: 1000, byAgent: { alpha: 1000 } });
      tracker.loadFromAggregates({ total: 2000, byAgent: { alpha: 500, beta: 1500 } });
      expect(tracker.getTotal()).toBe(3000);
      expect(tracker.getByAgent()['alpha']).toBe(1500);
      expect(tracker.getByAgent()['beta']).toBe(1500);
    });

    it('should not affect workItem tracking (aggregates have no workItemId)', () => {
      const tracker = new TokenTracker();
      tracker.loadFromAggregates({ total: 5000 });
      expect(tracker.getByWorkItem()).toEqual({});
      expect(tracker.getWorkItemTotal('1')).toBe(0);
    });

    it('should affect budget checks', () => {
      const tracker = new TokenTracker();
      tracker.loadFromAggregates({ total: 900 });
      expect(tracker.checkFleetBudget(1000)).toBe('warning');
    });

    it('should round-trip cachedInput, byWorkItem, and byTask via toCheckpointData / loadFromAggregates', () => {
      const tracker = new TokenTracker();
      tracker.record('task-1', 'migrator', 4, 1200, 800, 400, 300, 't-a');
      tracker.record('task-2', 'verifier', 4, 800, 600, 200, 150, 't-b');

      const snapshot = tracker.toCheckpointData();
      expect(snapshot.total).toBe(2000);
      expect(snapshot.cachedInput).toBe(450);
      expect(snapshot.byWorkItem).toEqual({ 'task-1': 1200, 'task-2': 800 });
      expect(snapshot.byTask).toEqual({ 't-a': 1200, 't-b': 800 });
      expect(tracker.getByTask()).toEqual({ 't-a': 1200, 't-b': 800 });
      expect(tracker.checkThreshold(3000)).toBe('ok');
      expect(tracker.checkThreshold(2400)).toBe('warning');
      expect(tracker.checkThreshold(2000)).toBe('warning');

      const restored = new TokenTracker();
      restored.loadFromAggregates(snapshot);
      expect(restored.getTotal()).toBe(2000);
      expect(restored.getCachedInput()).toBe(450);
      expect(restored.getWorkItemTotal('task-1')).toBe(1200);
      expect(restored.getByWorkItem()).toEqual({ 'task-1': 1200, 'task-2': 800 });
      expect(restored.getByTask()).toEqual({ 't-a': 1200, 't-b': 800 });
      expect(restored.isWithinBudget(2000)).toBe(true);
      expect(restored.isWithinBudget(1999)).toBe(false);
    });
  });

  describe('input validation', () => {
    it('should reject negative or non-finite token counts and budgets', () => {
      const tracker = new TokenTracker();
      expect(() => tracker.record('1', 'alpha', 1, -10)).toThrow(RangeError);
      expect(() => tracker.record('1', 'alpha', 1, Number.NaN)).toThrow(RangeError);
      expect(() => tracker.record('1', 'alpha', 1, 100, 50, 50, -1)).toThrow(RangeError);
      expect(() => tracker.checkFleetBudget(-100)).toThrow(RangeError);
      expect(() => tracker.checkWorkItemBudget('1', Number.POSITIVE_INFINITY)).toThrow(RangeError);
    });
  });
});
