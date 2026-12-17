import type { IsolationSession, ExecOptions, ExecResult } from '../../types.js';
export declare class HostSession implements IsolationSession {
    readonly sessionId: string;
    constructor(sessionId: string);
    exec(command: string, args: string[], options?: ExecOptions): Promise<ExecResult>;
    destroy(): Promise<void>;
}
//# sourceMappingURL=host-session.d.ts.map