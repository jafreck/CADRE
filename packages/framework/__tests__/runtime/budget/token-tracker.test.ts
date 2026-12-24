import { describe, it, expect } from 'vitest';
import { TokenTracker } from '../../../src/runtime/budget/token-tracker.js';
import type { TokenRecord, TokenSummary } from '../../../src/runtime/budget/token-tracker.js';

describe('TokenTracker (agent-runtime)', () => {
  function setupTracker(): TokenTracker {
    const tracker = new TokenTracker();
    tracker.record({ workItemId: '1', agent: 'alpha', phase: 1, tokens: 100 });
    tracker.record({ workItemId: '1', agent: 'beta', phase: 2, tokens: 200 });
    tracker.record({ workItemId: '2', agent: 'alpha', phase: 1, tokens: 300, input: 100, output: 200 });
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
    it('should return tokens for a known work item', () => {
      const tracker = setupTracker();
      expect(tracker.getWorkItemTotal('1')).toBe(300);
      expect(tracker.getWorkItemTotal('2')).toBe(300);
    });

    it('should return 0 for an unknown work item', () => {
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
    it('should aggregate tokens by work item ID', () => {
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

  describe('checkBudget (overall)', () => {
    it('should return ok when no budget is set or budget is 0', () => {
      expect(setupTracker().checkBudget()).toBe('ok');
      expect(setupTracker().checkBudget(undefined)).toBe('ok');
      expect(setupTracker().checkBudget(0)).toBe('ok');
    });

    it('should return ok when usage is under 80%', () => {
      expect(setupTracker().checkBudget(10000)).toBe('ok');
    });

    it('should return warning when usage is between 80% and 100%', () => {
      expect(setupTracker().checkBudget(750)).toBe('warning');
    });

    it('supports custom warnRatio', () => {
      expect(setupTracker().checkBudget(1000, { warnRatio: 0.5 })).toBe('warning');
      expect(setupTracker().checkBudget(1000, { warnRatio: 0.9 })).toBe('ok');
    });

    it('warns at the inclusive limit and agrees with isWithinBudget', () => {
      const tracker = setupTracker();
      expect(tracker.checkBudget(600)).toBe('warning');
      expect(tracker.isWithinBudget(600)).toBe(true);
    });

    it('should return exceeded when usage exceeds the budget', () => {
      expect(setupTracker().checkBudget(500)).toBe('exceeded');
      expect(setupTracker().isWithinBudget(500)).toBe(false);
    });
  });

  describe('checkBudget (per work item)', () => {
    it('should return ok when no budget is set', () => {
      expect(setupTracker().checkBudget(undefined, { workItemId: '1' })).toBe('ok');
    });

    it('should return ok when under 80%', () => {
      expect(setupTracker().checkBudget(10000, { workItemId: '1' })).toBe('ok');
    });

    it('should return warning at 80% threshold', () => {
      expect(setupTracker().checkBudget(375, { workItemId: '1' })).toBe('warning');
    });

    it('warns at budget and reports exceeded only above it', () => {
      expect(setupTracker().checkBudget(300, { workItemId: '1' })).toBe('warning');
      expect(setupTracker().checkBudget(299, { workItemId: '1' })).toBe('exceeded');
      expect(setupTracker().isWithinBudget(300, { workItemId: '1' })).toBe(true);
      expect(setupTracker().isWithinBudget(299, { workItemId: '1' })).toBe(false);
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

      tracker.record({ workItemId: '1', agent: 'gamma', phase: 3, tokens: 500 });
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

  describe('timestamp', () => {
    it('should include an ISO timestamp on each record', () => {
      const tracker = new TokenTracker();
      tracker.record({ workItemId: '1', agent: 'test', phase: 1, tokens: 100 });
      const records = tracker.exportRecords();
      expect(records[0].timestamp).toBeTruthy();
      expect(new Date(records[0].timestamp).toISOString()).toBe(records[0].timestamp);
    });
  });

  describe('loadFromAggregates', () => {
    it('should restore totals and breakdowns from aggregates', () => {
      const tracker = new TokenTracker();
      tracker.loadFromAggregates({
        total: 5000,
        byAgent: { alpha: 3000, beta: 2000 },
        byPhase: { 1: 3000, 2: 2000 },
      });
      expect(tracker.getTotal()).toBe(5000);
      expect(tracker.getByAgent()).toEqual({ alpha: 3000, beta: 2000 });
      expect(tracker.getByPhase()).toEqual({ 1: 3000, 2: 2000 });
    });

    it('should combine with subsequent record() calls and multiple loadFromAggregates calls', () => {
      const tracker = new TokenTracker();
      tracker.loadFromAggregates({ total: 1000, byAgent: { alpha: 1000 } });
      tracker.loadFromAggregates({ total: 2000, byAgent: { alpha: 500, beta: 1500 } });
      tracker.record({ workItemId: '1', agent: 'alpha', phase: 1, tokens: 500 });
      expect(tracker.getTotal()).toBe(3500);
      expect(tracker.getByAgent()['alpha']).toBe(2000);
      expect(tracker.getByAgent()['beta']).toBe(1500);
    });

    it('should round-trip cachedInput, byWorkItem, and byTask via toCheckpointData / loadFromAggregates', () => {
      const tracker = new TokenTracker();
      tracker.record({
        workItemId: 'task-1',
        taskId: 't-a',
        agent: 'migrator',
        phase: 4,
        tokens: 1200,
        input: 800,
        output: 400,
        cachedInput: 300,
      });
      tracker.record({
        workItemId: 'task-2',
        taskId: 't-b',
        agent: 'verifier',
        phase: 4,
        tokens: 800,
        input: 600,
        output: 200,
        cachedInput: 150,
      });

      const snapshot = tracker.toCheckpointData();
      expect(snapshot.total).toBe(2000);
      expect(snapshot.cachedInput).toBe(450);
      expect(snapshot.byWorkItem).toEqual({ 'task-1': 1200, 'task-2': 800 });
      expect(snapshot.byTask).toEqual({ 't-a': 1200, 't-b': 800 });
      expect(tracker.getByTask()).toEqual({ 't-a': 1200, 't-b': 800 });
      expect(tracker.checkBudget(3000)).toBe('ok');
      expect(tracker.checkBudget(2400)).toBe('warning');
      expect(tracker.checkBudget(2000)).toBe('warning');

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
      expect(() => tracker.record({ workItemId: '1', agent: 'alpha', phase: 1, tokens: -10 })).toThrow(RangeError);
      expect(() => tracker.record({ workItemId: '1', agent: 'alpha', phase: 1, tokens: Number.NaN })).toThrow(RangeError);
      expect(() =>
        tracker.record({
          workItemId: '1',
          agent: 'alpha',
          phase: 1,
          tokens: 100,
          input: 50,
          output: 50,
          cachedInput: -1,
        }),
      ).toThrow(RangeError);
      expect(() => tracker.checkBudget(-100)).toThrow(RangeError);
      expect(() => tracker.checkBudget(Number.POSITIVE_INFINITY, { workItemId: '1' })).toThrow(RangeError);
    });
  });

  describe('retainRecords: false', () => {
    it('tracks aggregates and recordCount without retaining individual records', () => {
      const tracker = new TokenTracker({ retainRecords: false });
      tracker.record({ workItemId: '1', agent: 'alpha', phase: 1, tokens: 150, cachedInput: 30 });
      tracker.record({ workItemId: '1', agent: 'beta', phase: 2, tokens: 250 });

      expect(tracker.getTotal()).toBe(400);
      expect(tracker.getCachedInput()).toBe(30);
      expect(tracker.getByAgent()).toEqual({ alpha: 150, beta: 250 });
      expect(tracker.getSummary().recordCount).toBe(2);
      expect(tracker.exportRecords()).toEqual([]);
    });
  });
});
