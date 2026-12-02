import { z } from 'zod';

export { baselineResultsSchema } from '@cadre-dev/framework/runtime';
export type { BaselineResults } from '@cadre-dev/framework/runtime';

export const analysisSchema = z.object({
  requirements: z.array(z.string()),
  changeType: z.enum(['bug-fix', 'feature', 'refactor', 'docs', 'chore']),
  scope: z.enum(['small', 'medium', 'large']),
  scoutPolicy: z.enum(['required', 'optional', 'skip']).default('required'),
  affectedAreas: z.array(z.string()),
  ambiguities: z.array(z.string()),
});

export type AnalysisResult = z.infer<typeof analysisSchema>;

export const scoutReportSchema = z.object({
  relevantFiles: z.array(
    z.object({
      path: z.string(),
      reason: z.string(),
    }),
  ),
  dependencyMap: z.record(z.string(), z.array(z.string())),
  testFiles: z.array(z.string()),
  estimatedChanges: z.array(
    z.object({
      path: z.string(),
      linesEstimate: z.number(),
    }),
  ),
});

export type ScoutReport = z.infer<typeof scoutReportSchema>;

export const agentStepSchema = z.object({
  id: z.string(),
  name: z.string(),
  description: z.string(),
  files: z.array(z.string()),
  complexity: z.enum(['simple', 'moderate', 'complex']),
  acceptanceCriteria: z.array(z.string()),
});

export const agentSessionSchema = z.object({
  id: z.string(),
  name: z.string(),
  rationale: z.string(),
  dependencies: z.array(z.string()),
  steps: z.array(agentStepSchema),
  testable: z.boolean().optional().default(true),
});

export const implementationPlanSchema = z.array(agentSessionSchema);

export type AgentStep = z.infer<typeof agentStepSchema>;
export type AgentSession = z.infer<typeof agentSessionSchema>;
export type ImplementationPlan = z.infer<typeof implementationPlanSchema>;

export const reviewIssueSchema = z.object({
  file: z.string(),
  line: z.number().optional(),
  severity: z.enum(['error', 'warning', 'suggestion']),
  description: z.string(),
});

export const reviewSchema = z.object({
  verdict: z.enum(['pass', 'needs-fixes']),
  issues: z.array(reviewIssueSchema),
  summary: z.string(),
});

export type ReviewIssue = z.infer<typeof reviewIssueSchema>;
export type ReviewResult = z.infer<typeof reviewSchema>;

export const commandResultSchema = z.object({
  command: z.string(),
  exitCode: z.number().nullable(),
  signal: z.string().nullable().optional(),
  output: z.string(),
  pass: z.boolean(),
});

export const integrationReportSchema = z.object({
  buildResult: commandResultSchema,
  testResult: commandResultSchema,
  lintResult: commandResultSchema.optional(),
  overallPass: z.boolean(),
  baselineFailures: z.array(z.string()).optional(),
  regressionFailures: z.array(z.string()).optional(),
});

export type CommandResult = z.infer<typeof commandResultSchema>;
export type IntegrationReport = z.infer<typeof integrationReportSchema>;

export const prContentSchema = z.object({
  title: z.string(),
  body: z.string(),
  labels: z.array(z.string()),
});

export type PRContent = z.infer<typeof prContentSchema>;

export const sessionReviewSummarySchema = z.object({
  sessionId: z.string(),
  verdict: z.enum(['pass', 'needs-fixes']),
  summary: z.string(),
  keyFindings: z.array(z.string()),
});

export type SessionReviewSummary = z.infer<typeof sessionReviewSummarySchema>;
