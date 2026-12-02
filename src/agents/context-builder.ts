import { join } from 'node:path';
import { atomicWriteJSON, ensureDir, exists } from '../util/fs.js';
import type { CadreConfig } from '../config/schema.js';
import type {
  AgentName,
  AgentContext,
  ContextBuildArgs,
  DescriptorHelpers,
} from './types.js';
import { AGENT_REGISTRY } from './registry.js';
import type { IssueDetail, ReviewThread } from '../platform/provider.js';
import { Logger } from '@cadre-dev/framework/core';

/**
 * Builds per-agent context files.
 * Context files are JSON that tell each agent what inputs to read and where to write outputs.
 */
export class ContextBuilder {
  constructor(
    private readonly config: CadreConfig,
    private readonly logger: Logger,
  ) {}

  /**
   * Build a context file for any agent using the unified AGENT_REGISTRY.
   */
  async build(agent: AgentName, args: ContextBuildArgs): Promise<string> {
    const spec = AGENT_REGISTRY[agent];
    if (!spec) {
      throw new Error(`No context descriptor registered for agent: ${agent}`);
    }
    const descriptor = spec.context;

    const phase = typeof descriptor.phase === 'function'
      ? descriptor.phase(args)
      : descriptor.phase;

    const sessionId = descriptor.sessionId?.(args);
    const outputPath = descriptor.outputFile(args);
    const inputFiles = await descriptor.inputFiles(args, exists);

    const helpers: DescriptorHelpers = {
      baseBranch: this.config.baseBranch,
      commands: this.config.commands,
      detectTestFramework: () => this.detectTestFramework(),
    };

    const payload = descriptor.payload
      ? await descriptor.payload(args, helpers)
      : undefined;

    const context: AgentContext = {
      agent,
      workItemId: String(args.issueNumber),
      projectName: this.config.projectName,
      repository: this.config.repository,
      worktreePath: args.worktreePath,
      phase,
      ...(sessionId !== undefined ? { sessionId } : {}),
      config: { commands: this.config.commands },
      inputFiles,
      outputPath,
      ...(payload !== undefined ? { payload } : {}),
      ...(descriptor.outputSchema !== undefined ? { outputSchema: descriptor.outputSchema } : {}),
    };

    return this.writeContext(args.progressDir, agent, args.issueNumber, context);
  }

  /**
   * Build a Markdown prompt section summarising unresolved, non-outdated review threads.
   */
  buildForReviewResponse(issue: IssueDetail, reviewThreads: ReviewThread[]): string {
    const active = reviewThreads.filter((t) => !t.isResolved && !t.isOutdated);

    const lines: string[] = [
      `## Review Comments`,
      ``,
      `Issue: #${issue.number} – ${issue.title}`,
      ``,
    ];

    if (active.length === 0) {
      lines.push('_No unresolved review comments._');
    } else {
      for (const thread of active) {
        for (const comment of thread.comments) {
          lines.push(`### ${comment.path}`);
          lines.push(`**Author:** ${comment.author}`);
          lines.push(``);
          lines.push(comment.body);
          lines.push(``);
        }
      }
    }

    return lines.join('\n');
  }

  /**
   * Write a context JSON file and return the path.
   */
  private async writeContext(
    progressDir: string,
    agent: AgentName,
    issueNumber: number,
    context: AgentContext,
  ): Promise<string> {
    const contextsDir = join(progressDir, 'contexts');
    await ensureDir(contextsDir);

    const timestamp = Date.now();
    const sessionSuffix = context.sessionId ? `-${context.sessionId}` : '';
    const filename = `${agent}${sessionSuffix}-${timestamp}.json`;
    const contextPath = join(contextsDir, filename);

    await atomicWriteJSON(contextPath, context);

    this.logger.debug(`Built context for ${agent}`, {
      workItemId: String(issueNumber),
      data: { contextPath, outputPath: context.outputPath },
    });

    return contextPath;
  }

  /**
   * Detect the test framework from the commands config.
   */
  private detectTestFramework(): string {
    const testCmd = this.config.commands.test ?? '';
    if (testCmd.includes('vitest')) return 'vitest';
    if (testCmd.includes('jest')) return 'jest';
    if (testCmd.includes('mocha')) return 'mocha';
    if (testCmd.includes('pytest')) return 'pytest';
    return 'unknown';
  }
}
