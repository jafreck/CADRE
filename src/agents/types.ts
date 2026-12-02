/**
 * Agent type definitions for CADRE.
 */

// Re-export generic agent runtime types from @cadre-dev/framework/runtime
export type {
  AgentInvocation as _AgentInvocationBase,
  AgentResult as _AgentResultBase,
  AgentStep,
  AgentSession,
  TokenUsageDetail,
  GateResult,
  PhaseResult,
  AgentContext as _AgentContextBase,
} from '@cadre-dev/framework/runtime';

import type {
  AgentInvocation as _AgentInvocationBase,
  AgentResult as _AgentResultBase,
  AgentContext as _AgentContextBase,
  AgentSession,
} from '@cadre-dev/framework/runtime';
import type {
  AnalysisResult,
  ScoutReport,
  ReviewResult,
  ReviewIssue,
  IntegrationReport,
  CommandResult,
  PRContent,
  SessionReviewSummary,
} from './schemas.js';

export type {
  AnalysisResult,
  ScoutReport,
  ReviewResult,
  ReviewIssue,
  IntegrationReport,
  CommandResult,
  PRContent,
  SessionReviewSummary,
};

export { AGENT_REGISTRY, AGENT_DEFINITIONS } from './registry.js';

/** All known agent names. */
export type AgentName =
  | 'issue-analyst'
  | 'codebase-scout'
  | 'dependency-analyst'
  | 'dep-conflict-resolver'
  | 'implementation-planner'
  | 'adjudicator'
  | 'code-writer'
  | 'test-writer'
  | 'code-reviewer'
  | 'fix-surgeon'
  | 'integration-checker'
  | 'pr-composer'
  | 'conflict-resolver'
  | 'whole-pr-reviewer';

/** Metadata describing a single CADRE agent. */
export interface AgentDefinition {
  name: AgentName;
  phase: number;
  phaseName: string;
  description: string;
  hasStructuredOutput: boolean;
  templateFile: string;
}

/** Complete static specification for a CADRE agent (metadata + context descriptor). */
export interface AgentSpec extends AgentDefinition {
  context: AgentContextDescriptor;
}

/** An invocation request for a CADRE agent (narrows agent to AgentName). */
export interface AgentInvocation extends Omit<_AgentInvocationBase, 'agent'> {
  agent: AgentName;
}

/** Result of a CADRE agent invocation (narrows agent to AgentName). */
export interface AgentResult extends Omit<_AgentResultBase, 'agent'> {
  agent: AgentName;
}

/** Arguments passed to the unified build() method for context construction. */
export interface ContextBuildArgs {
  issueNumber: number;
  worktreePath: string;
  progressDir: string;
  dependencyIssues?: Array<Record<string, unknown>>;
  dependencyHint?: string;
  issueBody?: string;
  issueJsonPath?: string;
  analysisPath?: string;
  fileTreePath?: string;
  scoutReportPath?: string;
  scoutAvailable?: boolean;
  scoutRequired?: boolean;
  session?: AgentSession;
  sessionId?: string;
  sessionPlanPath?: string;
  relevantFiles?: string[];
  siblingFiles?: string[];
  changedFiles?: string[];
  diffPath?: string;
  planPaths?: string[];
  sessionPlanPaths?: string[];
  sessionSummaries?: SessionReviewSummary[];
  feedbackPath?: string;
  issueType?: 'review' | 'test-failure' | 'build' | 'lint';
  /** Raw error output to pass directly to the agent (alternative to feedbackPath). */
  errorOutput?: string;
  phase?: number;
  planPath?: string;
  integrationReportPath?: string;
  issue?: { title: string; body: string };
  previousParseError?: string;
  conflictedFiles?: string[];
  conflictingBranch?: string;
  depsBranch?: string;
}

/** Helpers available to descriptor functions during context building. */
export interface DescriptorHelpers {
  baseBranch: string;
  commands: { install?: string; build?: string; test?: string; lint?: string };
  detectTestFramework: () => string;
}

/** Declarative descriptor for building an agent's context. */
export interface AgentContextDescriptor {
  phase: number | ((args: ContextBuildArgs) => number);
  outputFile: (args: ContextBuildArgs) => string;
  inputFiles: (args: ContextBuildArgs, exists: (path: string) => Promise<boolean>) => Promise<string[]>;
  sessionId?: (args: ContextBuildArgs) => string | undefined;
  payload?: (args: ContextBuildArgs, helpers: DescriptorHelpers) => Record<string, unknown> | Promise<Record<string, unknown>>;
  outputSchema?: Record<string, unknown>;
}

/** Agent context file structure for CADRE agents (narrows agent to AgentName). */
export interface AgentContext extends Omit<_AgentContextBase, 'agent'> {
  agent: AgentName;
}
