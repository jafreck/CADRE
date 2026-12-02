import { join } from 'node:path';
import type { RuntimeConfig } from '../config/loader.js';
import type { AgentInvocation, AgentResult } from '../agents/types.js';
import { AGENT_DEFINITIONS } from '../agents/types.js';
import { Logger } from '@cadre-dev/framework/core';
import {
  AgentLauncher as FrameworkAgentLauncher,
  writeAgentLog,
  type AgentInvocationOptions,
  type AgentLauncherOptions,
} from '@cadre-dev/framework/runtime';
import { createAgentBackend } from '@cadre-dev/framework/runtime';

/**
 * CADRE-specific AgentLauncher wrapping the framework's AgentLauncher with
 * CADRE's agent definitions and per-work-item log file persistence.
 */
export class AgentLauncher {
  private readonly inner: FrameworkAgentLauncher;

  constructor(
    config: RuntimeConfig,
    logger: Logger,
    options?: Omit<AgentLauncherOptions, 'onLog'>,
  ) {
    this.inner = new FrameworkAgentLauncher(config, logger, {
      backendFactory: createAgentBackend,
      ...options,
      onLog: async (invocation, result) => {
        const logDir = join(config.logsDir, invocation.workItemId, 'logs');
        await writeAgentLog(logDir, invocation, result);
      },
    });
  }

  /**
   * Validate that all agent instruction files exist and are non-empty.
   * Returns an array of error strings for any missing or empty files.
   * Copilot backend expects `{name}.agent.md`; Claude expects `{name}.md`.
   */
  static async validateAgentFiles(agentDir: string): Promise<string[]> {
    return FrameworkAgentLauncher.validateAgentFiles(agentDir, AGENT_DEFINITIONS);
  }

  /**
   * Validate that the backend is ready (e.g., CLI available).
   */
  async init(): Promise<void> {
    await this.inner.init();
  }

  /**
   * Launch an agent in the context of a specific worktree.
   */
  async launchAgent(
    invocation: AgentInvocation,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult> {
    return (options !== undefined
      ? await this.inner.launchAgent(invocation, worktreePath, options)
      : await this.inner.launchAgent(invocation, worktreePath)) as AgentResult;
  }
}
