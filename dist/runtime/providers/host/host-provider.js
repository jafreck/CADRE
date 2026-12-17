import { randomUUID } from 'node:crypto';
import { HostSession } from './host-session.js';
export class HostProvider {
    name = 'host';
    capabilities() {
        return {
            mounts: false,
            networkModes: ['full'],
            envAllowlist: false,
            secrets: false,
            resources: false,
        };
    }
    async createSession(_policy) {
        return new HostSession(randomUUID());
    }
}
//# sourceMappingURL=host-provider.js.map