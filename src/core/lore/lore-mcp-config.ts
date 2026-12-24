import { dirname, join } from 'node:path';
import { readFile, writeFile } from 'node:fs/promises';
import type { Logger } from '@cadre-dev/framework/core';
import { ensureDir, exists } from '../../util/fs.js';
import { type LoreConfig, LORE_DB_REL_PATH } from './lore-index-builder.js';
import { getBackendWorkspaceSpec } from '../../config/backend-options.js';

/**
 * Writes MCP server configuration for the Lore knowledge-base tool into
 * agent worktrees using the active backend's declared `workspace.mcpConfig`
 * path so each backend CLI discovers and starts the Lore MCP server (or reads
 * it into a per-invocation patch).
 *
 * The config files point at the worktree-specific Lore index so each issue
 * pipeline queries its own snapshot of the codebase.
 */
export class LoreMcpConfigWriter {
  constructor(
    private readonly loreConfig: LoreConfig,
    private readonly backend: string,
    private readonly logger: Logger,
  ) {}

  /**
   * Write or merge the Lore MCP server entry into the worktree's
   * backend-specific MCP configuration file.
   *
   * Non-destructive: if a config file already exists, the lore entry is merged
   * into the existing `mcpServers` map without overwriting other servers.
   *
   * @param worktreePath  Absolute path to the worktree root.
   * @param issueNumber   Issue number for structured logging.
   */
  async writeMcpConfig(worktreePath: string, issueNumber: number): Promise<void> {
    if (!this.loreConfig.enabled) return;

    const mcpConfig = getBackendWorkspaceSpec(this.backend).mcpConfig;
    if (!mcpConfig) return;

    const configPath = join(worktreePath, mcpConfig.relPath);
    await ensureDir(dirname(configPath));

    const dbPath = join(worktreePath, LORE_DB_REL_PATH);
    const loreMcpEntry = {
      command: this.loreConfig.command,
      args: [...this.loreConfig.serveArgs, '--db', dbPath],
    };

    let config: Record<string, unknown> = {};
    if (await exists(configPath)) {
      try {
        const raw = await readFile(configPath, 'utf-8');
        config = JSON.parse(raw) as Record<string, unknown>;
      } catch {
        // Malformed JSON — start fresh.
      }
    }

    const mcpServers = (config['mcpServers'] ?? {}) as Record<string, unknown>;
    mcpServers['lore'] = loreMcpEntry;
    config['mcpServers'] = mcpServers;

    await writeFile(configPath, JSON.stringify(config, null, 2) + '\n', 'utf-8');

    this.logger.debug(`Wrote Lore MCP config for ${this.backend} backend`, {
      workItemId: String(issueNumber),
      data: { configPath },
    });
  }
}
