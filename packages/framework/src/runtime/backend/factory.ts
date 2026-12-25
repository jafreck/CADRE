import { Registry } from '../../core/registry.js';
import {
  ensureValidAgentBackendName,
  type AgentBackend,
  type AgentBackendDescriptor,
  type BackendFactory,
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

/**
 * Instance-scoped registry for agent backend factories and static descriptors.
 * Use a dedicated instance for isolated testing or multi-tenant runtimes, or
 * use the default module-level helpers backed by the built-in registry.
 */
export class BackendRegistry {
  private readonly factories = new Registry<AgentBackend, [BackendRuntimeConfig, LoggerLike]>({
    label: 'agent backend',
    cacheInstances: false,
  });
  private readonly descriptors = new Map<string, AgentBackendDescriptor>();
  private builtinsSeeded = false;

  constructor(private readonly includeBuiltins = true) {}

  private ensureBuiltins(): void {
    if (!this.includeBuiltins || this.builtinsSeeded) return;
    this.builtinsSeeded = true;
    for (const builtin of BUILTIN_BACKENDS) {
      if (!this.factories.has(builtin.name)) {
        this.factories.registerFactory(builtin.name, builtin.factory);
      }
      if (builtin.descriptor && !this.descriptors.has(builtin.name)) {
        this.descriptors.set(builtin.name, builtin.descriptor);
      }
    }
  }

  register(name: string, factory: BackendFactory, descriptor?: AgentBackendDescriptor): void {
    this.ensureBuiltins();
    const normalized = ensureValidAgentBackendName(name, 'registration name');
    if (typeof factory !== 'function') {
      throw new Error(`Agent backend factory for "${normalized}" must be a function.`);
    }
    this.factories.registerFactory(normalized, factory);
    if (descriptor !== undefined) {
      this.descriptors.set(normalized, descriptor);
    }
  }

  registerAll(registrations: readonly AgentBackendRegistration[]): void {
    for (const registration of registrations) {
      this.register(registration.name, registration.factory, registration.descriptor);
    }
  }

  unregister(name: string): void {
    this.ensureBuiltins();
    const normalized = ensureValidAgentBackendName(name, 'unregistration name');
    this.factories.unregister(normalized);
    this.descriptors.delete(normalized);
  }

  has(name: string): boolean {
    this.ensureBuiltins();
    return this.factories.has(ensureValidAgentBackendName(name, 'lookup name'));
  }

  list(): string[] {
    this.ensureBuiltins();
    return this.factories.list();
  }

  getDescriptor(name: string): AgentBackendDescriptor | undefined {
    this.ensureBuiltins();
    return this.descriptors.get(ensureValidAgentBackendName(name, 'lookup name'));
  }

  listDescriptors(): AgentBackendDescriptor[] {
    this.ensureBuiltins();
    return [...this.descriptors.values()].sort((a, b) => a.name.localeCompare(b.name));
  }

  reset(): void {
    this.factories.clear();
    this.descriptors.clear();
    this.builtinsSeeded = false;
    this.ensureBuiltins();
  }

  create(config: BackendRuntimeConfig, logger: LoggerLike): AgentBackend {
    this.ensureBuiltins();
    const backend = ensureValidAgentBackendName(config.agent.backend, 'selection');
    if (!this.factories.has(backend)) {
      const available = this.factories.list();
      throw new Error(
        `Unknown agent backend: "${config.agent.backend}". Registered backends: ${available.join(', ') || '(none)'}.`,
      );
    }
    return this.factories.resolve(backend, config, logger);
  }
}

const defaultBackendRegistry = new BackendRegistry(true);

export function registerAgentBackendFactory(
  name: string,
  factory: BackendFactory,
  descriptor?: AgentBackendDescriptor,
): void {
  defaultBackendRegistry.register(name, factory, descriptor);
}

export function registerAgentBackends(registrations: readonly AgentBackendRegistration[]): void {
  defaultBackendRegistry.registerAll(registrations);
}

export function unregisterAgentBackendFactory(name: string): void {
  defaultBackendRegistry.unregister(name);
}

export function hasAgentBackendFactory(name: string): boolean {
  return defaultBackendRegistry.has(name);
}

export function listAgentBackendFactories(): string[] {
  return defaultBackendRegistry.list();
}

export function getAgentBackendDescriptor(name: string): AgentBackendDescriptor | undefined {
  return defaultBackendRegistry.getDescriptor(name);
}

export function listAgentBackendDescriptors(): AgentBackendDescriptor[] {
  return defaultBackendRegistry.listDescriptors();
}

export function resetAgentBackendFactories(): void {
  defaultBackendRegistry.reset();
}

/**
 * Creates and returns the appropriate agent backend based on `config.agent.backend`.
 */
export function createAgentBackend(config: BackendRuntimeConfig, logger: LoggerLike): AgentBackend {
  return defaultBackendRegistry.create(config, logger);
}
