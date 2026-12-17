import { type BackendFactory, type BackendRuntimeConfig, type LoggerLike, type AgentBackend } from './contract.js';
export type { BackendFactory, BackendRuntimeConfig, BackendLoggerLike, LoggerLike, AgentBackend } from './contract.js';
export interface AgentBackendRegistration {
    name: string;
    factory: BackendFactory;
}
export declare function registerAgentBackendFactory(name: string, factory: BackendFactory): void;
export declare function registerAgentBackends(registrations: readonly AgentBackendRegistration[]): void;
export declare function unregisterAgentBackendFactory(name: string): void;
export declare function hasAgentBackendFactory(name: string): boolean;
export declare function listAgentBackendFactories(): string[];
export declare function resetAgentBackendFactories(): void;
/**
 * Creates and returns the appropriate agent backend based on `config.agent.backend`.
 */
export declare function createAgentBackend(config: BackendRuntimeConfig, logger: LoggerLike): AgentBackend;
//# sourceMappingURL=factory.d.ts.map