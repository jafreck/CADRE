/**
 * Shared type definitions for the pipeline engine.
 */

// Re-export shared generic runtime types from agent-runtime
export type {
  GateResult,
  PhaseResult,
} from '../runtime/context/types.js';
export type { TokenRecord } from '../runtime/budget/token-tracker.js';

/** Comment on a work item. */
export interface WorkItemComment {
  author: string;
  body: string;
  createdAt: string;
}

/**
 * Normalized representation of a schedulable work item.
 *
 * Framework packages should depend on this generic shape rather than
 * CADRE-specific issue provider types.
 */
export interface WorkItem {
  number: number;
  title: string;
  body: string;
  labels: string[];
  assignees: string[];
  milestone?: string;
  comments: WorkItemComment[];
  state: 'open' | 'closed';
  createdAt: string;
  updatedAt: string;
  linkedPRs: number[];
}

export type { LoggerLike } from '../core/logger.js';

/** Error thrown when the issue dependency graph contains a cycle. */
export class CyclicDependencyError extends Error {
  issueNumbers: number[];

  constructor(message: string, issueNumbers: number[]) {
    super(message);
    this.name = 'CyclicDependencyError';
    this.issueNumbers = issueNumbers;
  }
}
