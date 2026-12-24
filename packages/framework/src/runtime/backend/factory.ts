import {
  ensureValidAgentBackendName,
  type AgentBackend,
  type AgentBackendDescriptor,
  type BackendFactory,
  type BackendLoggerLike,
  type BackendRuntimeConfig,
  type LoggerLike,
} from './contract.js';
import { CopilotBackend, copilotBackendDescriptor } from './copilot-backend.js';
import { ClaudeBackend, claudeBackendDescriptor } from './claude-backend.js';
import { DeepSeekHarnessBackend, deepseekBackendDescriptor } from './deepseek-backend.js';
import { AntigravityBackend, antigravityBackendDescriptor } from './antigravity-backend.js';

export type {
  AgentBackend,
  AgentBackendDescriptor,
  BackendFactory,
  BackendLoggerLike,
  BackendRuntimeConfig,
  LoggerLike,
} from './contract.js';

export interface AgentBackendRegistration {
  name: string;
  factory: BackendFactory;
  descriptor?: AgentBackendDescriptor;
}

const BUILTIN_BACKENDS: readonly AgentBackendRegistration[] = [
  {
    name: copilotBackendDescriptor.name,
    factory: (config, logger) => new CopilotBackend(config, logger),
    descriptor: copilotBackendDescriptor,
  },
  {
    name: claudeBackendDescriptor.name,
    factory: (config, logger) => new ClaudeBackend(config, logger),
    descriptor: claudeBackendDescriptor,
  },
  {
    name: deepseekBackendDescriptor.name,
    factory: (config, logger) => new DeepSeekHarnessBackend(config, logger),
    descriptor: deepseekBackendDescriptor,
  },
  {
    name: antigravityBackendDescriptor.name,
    factory: (config, logger) => new AntigravityBackend(config, logger),
    descriptor: antigravityBackendDescriptor,
  },
];

const backendFactories = new Map<string, BackendFactory>();
const backendDescriptors = new Map<string, AgentBackendDescriptor>();

function ensureBuiltInBackendsRegistered(): void {
  for (const builtin of BUILTIN_BACKENDS) {
    if (!backendFactories.has(builtin.name)) {
      registerAgentBackendFactory(builtin.name, builtin.factory, builtin.descriptor);
    } else if (builtin.descriptor && !backendDescriptors.has(builtin.name)) {
      backendDescriptors.set(builtin.name, builtin.descriptor);
    }
  }
}

export function registerAgentBackendFactory(
  name: string,
  factory: BackendFactory,
  descriptor?: AgentBackendDescriptor,
): void {
  const normalized = ensureValidAgentBackendName(name, 'registration name');
  if (typeof factory !== 'function') {
    throw new Error(`Agent backend factory for "${normalized}" must be a function.`);
  }
  backendFactories.set(normalized, factory);
  if (descriptor !== undefined) {
    backendDescriptors.set(normalized, descriptor);
  }
}

export function registerAgentBackends(registrations: readonly AgentBackendRegistration[]): void {
  for (const registration of registrations) {
    registerAgentBackendFactory(registration.name, registration.factory, registration.descriptor);
  }
}

export function unregisterAgentBackendFactory(name: string): void {
  const normalized = ensureValidAgentBackendName(name, 'unregistration name');
  backendFactories.delete(normalized);
  backendDescriptors.delete(normalized);
}

export function hasAgentBackendFactory(name: string): boolean {
  ensureBuiltInBackendsRegistered();
  return backendFactories.has(ensureValidAgentBackendName(name, 'lookup name'));
}

export function listAgentBackendFactories(): string[] {
  ensureBuiltInBackendsRegistered();
  return [...backendFactories.keys()].sort();
}

export function getAgentBackendDescriptor(name: string): AgentBackendDescriptor | undefined {
  ensureBuiltInBackendsRegistered();
  return backendDescriptors.get(ensureValidAgentBackendName(name, 'lookup name'));
}

export function listAgentBackendDescriptors(): AgentBackendDescriptor[] {
  ensureBuiltInBackendsRegistered();
  return [...backendDescriptors.values()].sort((a, b) => a.name.localeCompare(b.name));
}

export function resetAgentBackendFactories(): void {
  backendFactories.clear();
  backendDescriptors.clear();
  ensureBuiltInBackendsRegistered();
}

/**
 * Creates and returns the appropriate agent backend based on `config.agent.backend`.
 */
export function createAgentBackend(config: BackendRuntimeConfig, logger: LoggerLike): AgentBackend {
  ensureBuiltInBackendsRegistered();

  const backend = ensureValidAgentBackendName(config.agent.backend, 'selection');
  const factory = backendFactories.get(backend);
  if (!factory) {
    const available = listAgentBackendFactories();
    throw new Error(
      `Unknown agent backend: "${config.agent.backend}". Registered backends: ${available.join(', ') || '(none)'}.`,
    );
  }
  return factory(config, logger);
}
