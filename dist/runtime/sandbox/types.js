/**
 * Generic OS-confinement and subprocess execution contracts for `SandboxService`.
 *
 * @module runtime/sandbox/types
 */
import { z } from 'zod';
export const SandboxProfileSchema = z.enum(['online-agent', 'offline-verify']);
export class SandboxUnavailableError extends Error {
    constructor(message) {
        super(message);
        this.name = 'SandboxUnavailableError';
    }
}
export class SandboxPolicyError extends Error {
    constructor(message) {
        super(message);
        this.name = 'SandboxPolicyError';
    }
}
//# sourceMappingURL=types.js.map