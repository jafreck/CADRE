import {
  getAgentBackendDescriptor,
  listAgentBackendDescriptors,
  normalizeAgentBackendName,
  type AgentBackendWorkspaceSpec,
} from '@cadre-dev/framework/runtime';
import type { CadreConfig } from './schema.js';

type AgentConfiguration = NonNullable<CadreConfig['agent']>;

export function normalizeBackendName(name: string): string {
  return normalizeAgentBackendName(name);
}

export function isDeepSeekHarnessBackend(name: string): boolean {
  return normalizeBackendName(name) === 'deepseek';
}

export function isAntigravityBackend(name: string): boolean {
  return normalizeBackendName(name) === 'antigravity';
}

function genericOption(agent: AgentConfiguration, backend: string, key: string): string | undefined {
  const options = agent.backends?.[normalizeBackendName(backend)];
  if (options === null || options === undefined || Array.isArray(options) || typeof options !== 'object') {
    return undefined;
  }
  const value = (options as Record<string, unknown>)[key];
  return typeof value === 'string' && value.trim().length > 0 ? value : undefined;
}

/**
 * Resolve the configured agent instruction directory for a backend.
 * Unknown custom backends fall back to the Copilot directory for backward
 * compatibility unless they provide `agent.backends.<name>.agentDir`.
 */
export function resolveBackendAgentDir(
  agent: AgentConfiguration,
  backend: string = agent.backend,
): string {
  const normalized = normalizeBackendName(backend);
  const generic = genericOption(agent, normalized, 'agentDir');
  if (generic !== undefined) return generic;
  const descriptor = getAgentBackendDescriptor(normalized);
  if (descriptor?.resolveAgentDir) {
    const resolved = descriptor.resolveAgentDir({ agent, environment: { extraPath: [] } });
    if (resolved !== undefined && resolved.trim().length > 0) return resolved;
  }
  return agent.copilot.agentDir;
}

/**
 * Resolve the CLI executable configured for a backend.
 */
export function resolveBackendCliCommand(
  agent: AgentConfiguration,
  backend: string = agent.backend,
): string {
  const normalized = normalizeBackendName(backend);
  const generic = genericOption(agent, normalized, 'cliCommand');
  if (generic !== undefined) return generic;
  const descriptor = getAgentBackendDescriptor(normalized);
  if (descriptor?.resolveCliCommand) {
    const resolved = descriptor.resolveCliCommand({ agent, environment: { extraPath: [] } });
    if (resolved !== undefined && resolved.trim().length > 0) return resolved;
  }
  return descriptor?.defaultCliCommand || agent.copilot?.cliCommand || 'copilot';
}

/**
 * Resolve the worktree filesystem conventions (exclusions, agent-file sync,
 * and MCP config path) for a backend.
 *
 * Unknown backends without a registered descriptor fall back to the default
 * Copilot workspace layout for backward compatibility.
 */
export function getBackendWorkspaceSpec(backend: string): AgentBackendWorkspaceSpec {
  const descriptor = getAgentBackendDescriptor(normalizeBackendName(backend));
  if (descriptor?.workspace) {
    return descriptor.workspace;
  }
  const fallback = getAgentBackendDescriptor('copilot')?.workspace;
  if (fallback) {
    return fallback;
  }
  return { excludeDirs: [] };
}

/**
 * Return all worktree artifact path patterns across `.cadre/`, `task-`, and
 * every registered backend's `workspace.excludeDirs`.
 */
export function getCadreArtifactPatterns(): string[] {
  const patterns = new Set<string>(['.cadre/', 'task-']);
  for (const descriptor of listAgentBackendDescriptors()) {
    for (const dir of descriptor.workspace?.excludeDirs ?? []) {
      patterns.add(dir);
    }
  }
  return [...patterns];
}
