export function normalizeAgentBackendName(name) {
    return name.trim().toLowerCase();
}
export function ensureValidAgentBackendName(name, context) {
    const normalized = normalizeAgentBackendName(name);
    if (!normalized) {
        throw new Error(`Agent backend ${context} must be a non-empty string.`);
    }
    return normalized;
}
function assertBackendOptionsShape(backendName, source, options) {
    if (options === undefined) {
        return;
    }
    if (options === null || Array.isArray(options) || typeof options !== 'object') {
        throw new Error(`Agent backend "${backendName}" ${source} options must be an object when provided.`);
    }
}
export function getAgentBackendOptions(config, backendName) {
    const normalizedName = ensureValidAgentBackendName(backendName, 'name');
    const explicit = config.agent.backends?.[normalizedName];
    const builtin = normalizedName === 'copilot'
        ? config.agent.copilot
        : normalizedName === 'claude'
            ? config.agent.claude
            : undefined;
    assertBackendOptionsShape(normalizedName, 'generic', explicit);
    assertBackendOptionsShape(normalizedName, 'built-in', builtin);
    if (explicit && builtin) {
        return { ...builtin, ...explicit };
    }
    return (explicit ?? builtin);
}
//# sourceMappingURL=contract.js.map