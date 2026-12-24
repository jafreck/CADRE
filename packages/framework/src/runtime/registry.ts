import { Registry } from '../core/registry.js';
import type {
  IsolationCapabilities,
  IsolationProvider,
  IsolationProviderHealthCheckResult,
} from './types.js';

/** Lazy provider factory — called only when the provider is first resolved. */
export type ProviderFactory = () => IsolationProvider;

export type ProviderRegistration =
  | { readonly name: string; readonly provider: IsolationProvider }
  | { readonly name: string; readonly factory: ProviderFactory };

export interface ProviderDescriptor {
  name: string;
  registeredAs: 'instance' | 'factory';
  capabilities?: IsolationCapabilities;
}

export class ProviderRegistry {
  private readonly registry = new Registry<IsolationProvider>({
    label: 'isolation provider',
    cacheInstances: true,
  });

  /** Register a ready-to-use provider instance. */
  register(provider: IsolationProvider): void {
    this.registry.register(provider.name, provider);
  }

  /** Register a lazy factory that creates a provider on first resolve. */
  registerFactory(name: string, factory: ProviderFactory): void {
    this.registry.registerFactory(name, factory);
  }

  /** Register a discriminated instance or factory record. */
  registerProvider(registration: ProviderRegistration): void {
    if ('provider' in registration) {
      this.registry.register(registration.name, registration.provider);
    } else {
      this.registry.registerFactory(registration.name, registration.factory);
    }
  }

  /** Batch register provider instances and/or factories. */
  registerProviders(registrations: readonly ProviderRegistration[]): void {
    for (const registration of registrations) {
      this.registerProvider(registration);
    }
  }

  /** Check if a provider is registered (either directly or via factory). */
  has(name: string): boolean {
    return this.registry.has(name);
  }

  /** Return all registered provider names in sorted order. */
  list(): string[] {
    return this.registry.list();
  }

  /** Return descriptor objects for discovery and diagnostics. */
  describe(): ProviderDescriptor[] {
    return this.registry.list().map((name) => {
      const provider = this.registry.getInstance(name);
      return {
        name,
        registeredAs: provider ? 'instance' : 'factory',
        capabilities: provider?.capabilities(),
      };
    });
  }

  /** Remove a provider by name. */
  unregister(name: string): void {
    this.registry.unregister(name);
  }

  clear(): void {
    this.registry.clear();
  }

  /** Returns capabilities for a provider if already registered/resolvable. */
  getCapabilities(name: string): IsolationCapabilities | undefined {
    if (!this.has(name)) {
      return undefined;
    }
    return this.resolve(name).capabilities();
  }

  /** Runs optional provider health checks. Providers without a hook are treated as healthy. */
  async healthCheck(name: string): Promise<IsolationProviderHealthCheckResult> {
    const provider = this.resolve(name);
    if (!provider.healthCheck) {
      return { healthy: true, message: `Provider "${name}" does not define healthCheck()` };
    }
    return provider.healthCheck();
  }

  /**
   * Resolve a provider by name (defaults to `'host'`).
   * Lazy factories are instantiated and cached on first resolve.
   */
  resolve(name = 'host'): IsolationProvider {
    return this.registry.resolve(name);
  }
}
