import { describe, it, expect } from 'vitest';
import { TokenTracker } from '../../../src/runtime/budget/token-tracker.js';

describe('TokenTracker multi-work-item scenarios', () => {
  function setupTracker(): TokenTracker {
    const tracker = new TokenTracker();
    tracker.record({ workItemId: '42', agent: 'issue-analyst', phase: 1, tokens: 3000 });
    tracker.record({ workItemId: '42', agent: 'codebase-scout', phase: 1, tokens: 4000 });
    tracker.record({ workItemId: '42', agent: 'implementation-planner', phase: 2, tokens: 5000 });
    tracker.record({ workItemId: '57', agent: 'issue-analyst', phase: 1, tokens: 2000 });
    tracker.record({ workItemId: '57', agent: 'codebase-scout', phase: 1, tokens: 3000 });
    return tracker;
  }

  it('tracks totals and breakdowns across work items, agents, and phases', () => {
    const tracker = setupTracker();
    expect(tracker.getTotal()).toBe(17000);
    expect(tracker.getWorkItemTotal('42')).toBe(12000);
    expect(tracker.getWorkItemTotal('57')).toBe(5000);
    expect(tracker.getByAgent()).toEqual({
      'issue-analyst': 5000,
      'codebase-scout': 7000,
      'implementation-planner': 5000,
    });
    expect(tracker.getByPhase()).toEqual({ 1: 12000, 2: 5000 });
  });

  it('checks fleet and per-work-item budgets with unified checkBudget', () => {
    const tracker = setupTracker();
    expect(tracker.checkBudget(100000)).toBe('ok');
    expect(tracker.checkBudget(20000)).toBe('warning');
    expect(tracker.checkBudget(17000)).toBe('warning');
    expect(tracker.checkBudget(15000)).toBe('exceeded');

    expect(tracker.checkBudget(50000, { workItemId: '42' })).toBe('ok');
    expect(tracker.checkBudget(14000, { workItemId: '42' })).toBe('warning');
    expect(tracker.checkBudget(12000, { workItemId: '42' })).toBe('warning');
    expect(tracker.checkBudget(11999, { workItemId: '42' })).toBe('exceeded');
  });

  it('round-trips records independently', () => {
    const tracker = setupTracker();
    const exported = tracker.exportRecords();

    const tracker2 = new TokenTracker();
    tracker2.importRecords(exported);

    tracker.record({ workItemId: '42', agent: 'code-writer', phase: 3, tokens: 1000 });
    expect(tracker2.getTotal()).toBe(17000);
    expect(tracker2.getWorkItemTotal('42')).toBe(12000);
  });
});
