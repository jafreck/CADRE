import type { AgentInvocation } from '../context/types.js';

export interface EffectiveToolRestrictions {
  denyShell: boolean;
  denyWrite: boolean;
  denyDelegate: boolean;
}

function normalizedSet(values: readonly string[] | undefined): Set<string> | undefined {
  if (!values) return undefined;
  return new Set(values.map((value) => value.trim().toLowerCase()).filter(Boolean));
}

function hasAny(values: ReadonlySet<string> | undefined, candidates: readonly string[]): boolean {
  if (!values) return false;
  return candidates.some((candidate) => values.has(candidate));
}

export function resolveToolRestrictions(invocation: AgentInvocation): EffectiveToolRestrictions {
  const denied = normalizedSet(invocation.denyTools);
  const disallowed = normalizedSet(invocation.disallowedTools);
  const excluded = normalizedSet(invocation.excludedTools);
  const builtIn = invocation.builtInTools && invocation.builtInTools.length > 0
    ? normalizedSet(invocation.builtInTools)
    : undefined;
  const available = invocation.copilot?.availableTools && invocation.copilot.availableTools.length > 0
    ? normalizedSet(invocation.copilot.availableTools)
    : undefined;

  const denyShell = hasAny(denied, ['shell', 'bash'])
    || hasAny(disallowed, ['shell', 'bash'])
    || (builtIn !== undefined && !hasAny(builtIn, ['shell', 'bash']))
    || (available !== undefined && !hasAny(available, ['shell', 'bash']));

  const denyWrite = hasAny(denied, ['write', 'edit'])
    || hasAny(disallowed, ['write', 'edit'])
    || (builtIn !== undefined && !hasAny(builtIn, ['write', 'edit']));

  const denyDelegate = hasAny(excluded, ['task', 'delegate'])
    || hasAny(disallowed, ['task', 'agent', 'delegate']);

  return { denyShell, denyWrite, denyDelegate };
}
