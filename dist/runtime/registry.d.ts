import type { IsolationCapabilities, IsolationProvider, IsolationProviderHealthCheckResult } from './types.js';
/** Lazy provider factory — called only when the provider is first resolved. */
export type ProviderFactory = () => IsolationProvider;
export interface ProviderRegistration {
    name: string;
    provider?: IsolationProvider;
    factory?: ProviderFactory;
}
export interface ProviderDescriptor {
    name: string;
    registeredAs: 'instance' | 'factory';
    capabilities?: IsolationCapabilities;
}
export declare class ProviderRegistry {
    private readonly providers;
    private readonly factories;
    /** Register a ready-to-use provider instance. */
    register(provider: IsolationProvider): void;
    /** Register a lazy factory that creates a provider on first resolve. */
    registerFactory(name: string, factory: ProviderFactory): void;
    /** Ergonomic registration helper for instance/factory records. */
    registerProvider(registration: ProviderRegistration): void;
    /** Batch register provider instances and/or factories. */
    registerProviders(registrations: readonly ProviderRegistration[]): void;
    /** Check if a provider is registered (either directly or via factory). */
    has(name: string): boolean;
    /** Return all registered provider names. */
    list(): string[];
    /** Return descriptor objects for discovery and diagnostics. */
    describe(): ProviderDescriptor[];
    /** Remove a provider by name. */
    unregister(name: string): void;
    clear(): void;
    /** Returns capabilities for a provider if already registered/resolvable. */
    getCapabilities(name: string): IsolationCapabilities | undefined;
    /** Runs optional provider health checks. Providers without a hook are treated as healthy. */
    healthCheck(name: string): Promise<IsolationProviderHealthCheckResult>;
    /**
     * Resolves the active provider using precedence: CLI override > config > default ('host').
     * Lazy factories are instantiated on first resolve.
     */
    resolve(cliOverride?: string, configProvider?: string): IsolationProvider;
}
//# sourceMappingURL=registry.d.ts.map