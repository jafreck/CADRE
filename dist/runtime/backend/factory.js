import { ensureValidAgentBackendName, } from './contract.js';
import { CopilotBackend, ClaudeBackend } from './backend.js';
const backendFactories = new Map();
function ensureBuiltInBackendsRegistered() {
    if (!backendFactories.has('copilot')) {
        registerAgentBackendFactory('copilot', (config, logger) => new CopilotBackend(config, logger));
    }
    if (!backendFactories.has('claude')) {
        registerAgentBackendFactory('claude', (config, logger) => new ClaudeBackend(config, logger));
    }
}
export function registerAgentBackendFactory(name, factory) {
    const normalized = ensureValidAgentBackendName(name, 'registration name');
    if (typeof factory !== 'function') {
        throw new Error(`Agent backend factory for "${normalized}" must be a function.`);
    }
    backendFactories.set(normalized, factory);
}
export function registerAgentBackends(registrations) {
    for (const registration of registrations) {
        registerAgentBackendFactory(registration.name, registration.factory);
    }
}
export function unregisterAgentBackendFactory(name) {
    backendFactories.delete(ensureValidAgentBackendName(name, 'unregistration name'));
}
export function hasAgentBackendFactory(name) {
    ensureBuiltInBackendsRegistered();
    return backendFactories.has(ensureValidAgentBackendName(name, 'lookup name'));
}
export function listAgentBackendFactories() {
    ensureBuiltInBackendsRegistered();
    return [...backendFactories.keys()].sort();
}
export function resetAgentBackendFactories() {
    backendFactories.clear();
    ensureBuiltInBackendsRegistered();
}
/**
 * Creates and returns the appropriate agent backend based on `config.agent.backend`.
 */
export function createAgentBackend(config, logger) {
    ensureBuiltInBackendsRegistered();
    const backend = ensureValidAgentBackendName(config.agent.backend, 'selection');
    const factory = backendFactories.get(backend);
    if (!factory) {
        const available = listAgentBackendFactories();
        throw new Error(`Unknown agent backend: "${config.agent.backend}". Registered backends: ${available.join(', ') || '(none)'}.`);
    }
    return factory(config, logger);
}
//# sourceMappingURL=factory.js.map