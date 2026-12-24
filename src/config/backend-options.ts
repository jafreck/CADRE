import type { CadreConfig } from './schema.js';

type AgentConfiguration = NonNullable<CadreConfig['agent']>;

export function normalizeBackendName(name: string): string {
  return name.trim().toLowerCase();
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
  if (normalized === 'claude') return agent.claude?.agentDir ?? agent.copilot.agentDir;
  if (isDeepSeekHarnessBackend(normalized)) return agent.deepseek?.agentDir ?? agent.copilot.agentDir;
  if (isAntigravityBackend(normalized)) return agent.antigravity?.agentDir ?? agent.copilot.agentDir;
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
  if (normalized === 'claude') return agent.claude?.cliCommand || 'claude';
  if (isDeepSeekHarnessBackend(normalized)) return agent.deepseek?.cliCommand || 'dsh';
  if (isAntigravityBackend(normalized)) return agent.antigravity?.cliCommand || 'agy';
  return agent.copilot?.cliCommand || 'copilot';
}
