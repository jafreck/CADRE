import type { IsolationProvider, IsolationCapabilities, IsolationPolicy } from '../../types.js';
import { HostSession } from './host-session.js';
export declare class HostProvider implements IsolationProvider {
    readonly name = "host";
    capabilities(): IsolationCapabilities;
    createSession(_policy: IsolationPolicy): Promise<HostSession>;
}
//# sourceMappingURL=host-provider.d.ts.map