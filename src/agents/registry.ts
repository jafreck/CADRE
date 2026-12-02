import { join } from 'node:path';
import { z } from 'zod';
import type { AgentDefinition, AgentName, AgentSpec } from './types.js';
import {
  analysisSchema,
  scoutReportSchema,
  implementationPlanSchema,
  reviewSchema,
  integrationReportSchema,
  prContentSchema,
} from './schemas.js';

const dependencyMapSchema: Record<string, unknown> = {
  type: 'object',
  additionalProperties: {
    type: 'array',
    items: { type: 'number' },
  },
};

/**
 * Single compile-time typed registry of all CADRE agents.
 * TypeScript enforces that every AgentName has both metadata and a context descriptor.
 */
export const AGENT_REGISTRY: Readonly<Record<AgentName, AgentSpec>> = {
  'issue-analyst': {
    name: 'issue-analyst',
    phase: 1,
    phaseName: 'Analysis & Scouting',
    description: 'Analyzes a GitHub issue to extract requirements, classify change type, estimate scope, and identify affected areas.',
    hasStructuredOutput: true,
    templateFile: 'issue-analyst.md',
    context: {
      phase: 1,
      outputFile: (args) => join(args.progressDir, 'analysis.md'),
      inputFiles: async (args) => [args.issueJsonPath!],
      outputSchema: z.toJSONSchema(analysisSchema) as Record<string, unknown>,
    },
  },
  'codebase-scout': {
    name: 'codebase-scout',
    phase: 1,
    phaseName: 'Analysis & Scouting',
    description: 'Scans the repository to locate relevant files, map dependencies, and identify related tests.',
    hasStructuredOutput: true,
    templateFile: 'codebase-scout.md',
    context: {
      phase: 1,
      outputFile: (args) => join(args.progressDir, 'scout-report.md'),
      inputFiles: async (args) => [args.analysisPath!, args.fileTreePath!],
      outputSchema: z.toJSONSchema(scoutReportSchema) as Record<string, unknown>,
    },
  },
  'dependency-analyst': {
    name: 'dependency-analyst',
    phase: 1,
    phaseName: 'Analysis & Scouting',
    description: 'Analyzes a list of issues and infers their dependency relationships, producing a DAG with no cycles.',
    hasStructuredOutput: true,
    templateFile: 'dependency-analyst.md',
    context: {
      phase: 1,
      outputFile: (args) => join(args.progressDir, 'dep-map.md'),
      inputFiles: async () => [],
      payload: (args) => ({
        issues: args.dependencyIssues ?? [],
        ...(args.dependencyHint !== undefined ? { hint: args.dependencyHint } : {}),
      }),
      outputSchema: dependencyMapSchema,
    },
  },
  'dep-conflict-resolver': {
    name: 'dep-conflict-resolver',
    phase: 0,
    phaseName: 'Orchestration',
    description: 'Resolves merge conflicts while composing DAG dependency branches before issue implementation starts.',
    hasStructuredOutput: false,
    templateFile: 'dep-conflict-resolver.md',
    context: {
      phase: 0,
      outputFile: (args) => join(args.progressDir, 'dep-conflict-resolution-report.md'),
      inputFiles: async (args) => args.conflictedFiles!.map((f) => join(args.worktreePath, f)),
      payload: (args, helpers) => ({
        conflictedFiles: args.conflictedFiles!,
        conflictingBranch: args.conflictingBranch!,
        depsBranch: args.depsBranch!,
        baseBranch: helpers.baseBranch,
      }),
    },
  },
  'implementation-planner': {
    name: 'implementation-planner',
    phase: 2,
    phaseName: 'Planning',
    description: 'Breaks a GitHub issue into discrete implementation tasks with dependencies, ordering, and acceptance criteria.',
    hasStructuredOutput: true,
    templateFile: 'implementation-planner.md',
    context: {
      phase: 2,
      outputFile: (args) => join(args.progressDir, 'implementation-plan.md'),
      inputFiles: async (args, fileExists) => {
        const files = [args.analysisPath!];
        if (args.scoutReportPath && await fileExists(args.scoutReportPath)) {
          files.push(args.scoutReportPath);
        } else if (args.fileTreePath && await fileExists(args.fileTreePath)) {
          files.push(args.fileTreePath);
        }
        return files;
      },
      payload: (args) => ({
        scoutAvailable: args.scoutAvailable ?? false,
        scoutRequired: args.scoutRequired ?? true,
      }),
      outputSchema: z.toJSONSchema(implementationPlanSchema) as Record<string, unknown>,
    },
  },
  'adjudicator': {
    name: 'adjudicator',
    phase: 2,
    phaseName: 'Planning',
    description: 'Evaluates competing implementation plans or design decisions and selects the best option.',
    hasStructuredOutput: true,
    templateFile: 'adjudicator.md',
    context: {
      phase: 2,
      outputFile: (args) => join(args.progressDir, 'adjudication.md'),
      inputFiles: async (args) => [...args.planPaths!],
      payload: () => ({ decisionType: 'implementation-strategy' }),
      outputSchema: z.toJSONSchema(implementationPlanSchema) as Record<string, unknown>,
    },
  },
  'code-writer': {
    name: 'code-writer',
    phase: 3,
    phaseName: 'Implementation',
    description: 'Implements a single task from the implementation plan by modifying or creating source files.',
    hasStructuredOutput: false,
    templateFile: 'code-writer.md',
    context: {
      phase: 3,
      sessionId: (args) => args.session?.id ?? args.sessionId,
      outputFile: (args) => join(args.worktreePath, '.cadre', 'tasks'),
      inputFiles: async (args, fileExists) => {
        const files = [args.sessionPlanPath!, ...(args.relevantFiles ?? [])];
        if (await fileExists(join(args.progressDir, 'analysis.md'))) {
          files.push(join(args.progressDir, 'analysis.md'));
        }
        if (await fileExists(join(args.progressDir, 'scout-report.md'))) {
          files.push(join(args.progressDir, 'scout-report.md'));
        }
        return files;
      },
      payload: (args) => {
        const payload: Record<string, unknown> = {
          sessionId: args.session!.id,
          steps: args.session!.steps,
        };
        if (args.siblingFiles && args.siblingFiles.length > 0) {
          payload.siblingFiles = args.siblingFiles;
        }
        return payload;
      },
    },
  },
  'test-writer': {
    name: 'test-writer',
    phase: 3,
    phaseName: 'Implementation',
    description: 'Writes unit and integration tests for changes made by the code-writer.',
    hasStructuredOutput: false,
    templateFile: 'test-writer.md',
    context: {
      phase: 3,
      sessionId: (args) => args.session?.id ?? args.sessionId,
      outputFile: (args) => join(args.worktreePath, '.cadre', 'tasks'),
      inputFiles: async (args) => [...(args.changedFiles ?? []), args.sessionPlanPath!],
      payload: (args, helpers) => ({
        sessionId: args.session!.id,
        testFramework: helpers.detectTestFramework(),
      }),
    },
  },
  'code-reviewer': {
    name: 'code-reviewer',
    phase: 3,
    phaseName: 'Implementation',
    description: 'Reviews code changes for correctness, style, and potential issues with a pass/fail verdict.',
    hasStructuredOutput: true,
    templateFile: 'code-reviewer.md',
    context: {
      phase: 3,
      sessionId: (args) => args.session?.id ?? args.sessionId,
      outputFile: (args) => join(args.progressDir, `review-${args.session!.id}.md`),
      inputFiles: async (args, fileExists) => {
        const files = [args.diffPath!, args.sessionPlanPath!];
        if (await fileExists(join(args.progressDir, 'analysis.md'))) {
          files.push(join(args.progressDir, 'analysis.md'));
        }
        if (await fileExists(join(args.progressDir, 'scout-report.md'))) {
          files.push(join(args.progressDir, 'scout-report.md'));
        }
        return files;
      },
      payload: (args) => ({
        sessionId: args.session!.id,
        acceptanceCriteria: args.session!.steps.flatMap((s) => s.acceptanceCriteria),
        ...(args.issueBody ? { issueBody: args.issueBody } : {}),
      }),
      outputSchema: z.toJSONSchema(reviewSchema) as Record<string, unknown>,
    },
  },
  'fix-surgeon': {
    name: 'fix-surgeon',
    phase: 3,
    phaseName: 'Implementation',
    description: 'Applies targeted, minimal fixes to resolve issues identified by code review or failing tests.',
    hasStructuredOutput: false,
    templateFile: 'fix-surgeon.md',
    context: {
      phase: (args) => args.phase ?? 3,
      sessionId: (args) => args.sessionId,
      outputFile: (args) => join(args.worktreePath, '.cadre', 'tasks'),
      inputFiles: async (args, fileExists) => {
        const files: string[] = [];
        if (args.feedbackPath) {
          files.push(args.feedbackPath);
        }
        if (args.changedFiles) {
          files.push(...args.changedFiles);
        }
        const phase = args.phase ?? 3;
        const planFile = phase === 3
          ? join(args.progressDir, `session-${args.sessionId}.md`)
          : join(args.progressDir, 'implementation-plan.md');
        if (await fileExists(planFile)) {
          files.push(planFile);
        }
        if (await fileExists(join(args.progressDir, 'analysis.md'))) {
          files.push(join(args.progressDir, 'analysis.md'));
        }
        if (await fileExists(join(args.progressDir, 'scout-report.md'))) {
          files.push(join(args.progressDir, 'scout-report.md'));
        }
        return files;
      },
      payload: (args, helpers) => ({
        ...(args.sessionId ? { sessionId: args.sessionId } : {}),
        issueType: args.issueType!,
        ...(args.errorOutput ? { errorOutput: args.errorOutput } : {}),
        commands: {
          ...(helpers.commands.build ? { build: helpers.commands.build } : {}),
          ...(helpers.commands.lint ? { lint: helpers.commands.lint } : {}),
          ...(helpers.commands.test ? { test: helpers.commands.test } : {}),
        },
      }),
    },
  },
  'integration-checker': {
    name: 'integration-checker',
    phase: 4,
    phaseName: 'Integration Verification',
    description: 'Verifies all changes integrate correctly by running build, test, and lint commands.',
    hasStructuredOutput: true,
    templateFile: 'integration-checker.md',
    context: {
      phase: 4,
      outputFile: (args) => join(args.progressDir, 'integration-report.md'),
      inputFiles: async (args, fileExists) => {
        const files = [args.worktreePath];
        const baselinePath = join(args.worktreePath, '.cadre', 'baseline-results.json');
        if (await fileExists(baselinePath)) {
          files.push(baselinePath);
        }
        return files;
      },
      payload: (_args, helpers) => ({
        commands: {
          build: helpers.commands.build,
          test: helpers.commands.test,
          lint: helpers.commands.lint,
        },
      }),
      outputSchema: z.toJSONSchema(integrationReportSchema) as Record<string, unknown>,
    },
  },
  'pr-composer': {
    name: 'pr-composer',
    phase: 5,
    phaseName: 'PR Composition',
    description: 'Writes a clear, informative pull request title and body summarizing all changes made.',
    hasStructuredOutput: true,
    templateFile: 'pr-composer.md',
    context: {
      phase: 5,
      outputFile: (args) => join(args.progressDir, 'pr-content.md'),
      inputFiles: async (args) => [args.analysisPath!, args.planPath!, args.integrationReportPath!, args.diffPath!],
      payload: (args) => ({
        issueTitle: args.issue!.title,
        issueBody: args.issue!.body,
        ...(args.previousParseError ? { previousParseError: args.previousParseError } : {}),
      }),
      outputSchema: z.toJSONSchema(prContentSchema) as Record<string, unknown>,
    },
  },
  'conflict-resolver': {
    name: 'conflict-resolver',
    phase: 0,
    phaseName: 'Orchestration',
    description: 'Resolves merge conflict markers in files left by a paused git rebase, producing valid compilable code.',
    hasStructuredOutput: false,
    templateFile: 'conflict-resolver.md',
    context: {
      phase: 0,
      outputFile: (args) => join(args.progressDir, 'conflict-resolution-report.md'),
      inputFiles: async (args) => args.conflictedFiles!.map((f) => join(args.worktreePath, f)),
      payload: (args, helpers) => ({
        conflictedFiles: args.conflictedFiles!,
        baseBranch: helpers.baseBranch,
      }),
    },
  },
  'whole-pr-reviewer': {
    name: 'whole-pr-reviewer',
    phase: 3,
    phaseName: 'Implementation',
    description: 'Reviews the full PR diff against main after all implementation sessions complete, catching cross-session bugs.',
    hasStructuredOutput: true,
    templateFile: 'whole-pr-reviewer.md',
    context: {
      phase: 3,
      outputFile: (args) => join(args.progressDir, 'whole-pr-review.md'),
      inputFiles: async (args, fileExists) => {
        const files = [...(args.sessionPlanPaths ?? [])];
        if (await fileExists(join(args.progressDir, 'analysis.md'))) {
          files.push(join(args.progressDir, 'analysis.md'));
        }
        if (await fileExists(join(args.progressDir, 'scout-report.md'))) {
          files.push(join(args.progressDir, 'scout-report.md'));
        }
        if (await fileExists(join(args.progressDir, 'implementation-plan.md'))) {
          files.push(join(args.progressDir, 'implementation-plan.md'));
        }
        return files;
      },
      payload: (args, helpers) => ({
        scope: 'whole-pr',
        baseBranch: helpers.baseBranch,
        fullDiffPath: args.diffPath!,
        sessionSummaries: args.sessionSummaries ?? [],
        ...(args.issueBody ? { issueBody: args.issueBody } : {}),
      }),
      outputSchema: z.toJSONSchema(reviewSchema) as Record<string, unknown>,
    },
  },
};

/** Ordered list of all CADRE agent definitions, derived from AGENT_REGISTRY. */
export const AGENT_DEFINITIONS: readonly AgentDefinition[] = Object.values(AGENT_REGISTRY);
