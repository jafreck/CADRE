import { spawnProcess } from '../../commands/exec.js';
export class HostSession {
    sessionId;
    constructor(sessionId) {
        this.sessionId = sessionId;
    }
    async exec(command, args, options) {
        const { promise } = spawnProcess(command, args, {
            env: options?.env,
            cwd: options?.cwd,
            timeout: options?.timeoutMs,
        });
        const result = await promise;
        return {
            exitCode: result.exitCode ?? 1,
            stdout: result.stdout,
            stderr: result.stderr,
            timedOut: result.timedOut,
        };
    }
    async destroy() {
        // No-op: no container or external resource to clean up for host sessions.
    }
}
//# sourceMappingURL=host-session.js.map