/**
 * Host-owned OS confinement and subprocess execution service (`SandboxService`).
 *
 * Implements `SandboxExecutor`, enforcing macOS Seatbelt (`sandbox-exec`) or
 * Linux bubblewrap (`bwrap`) isolation with separate `online-agent` and
 * `offline-verify` profiles, preserving TLS root / `xcrun` / `SecurityServer`
 * read rules, three-axis monotonic timeouts, and detached process-group cleanup.
 *
 * @module runtime/sandbox/sandbox-service
 */
import { type ConfinementCheckResult, type LinuxBwrapArgsInput, type MacSeatbeltProfileInput, type SandboxExecRequest, type SandboxExecResult, type SandboxExecutor, type SandboxServiceOptions } from './types.js';
/** Reset the cached `gh auth token` lookup (intended for tests). */
export declare function _resetGhTokenCache(): void;
/**
 * Build a macOS Seatbelt (SBPL) profile enforcing strict filesystem write
 * boundaries and profile-scoped networking (`online-agent` vs `offline-verify`).
 */
export declare function buildMacSeatbeltProfile(input: MacSeatbeltProfileInput): string;
/**
 * Build Linux bubblewrap (`bwrap`) command arguments for `online-agent` or
 * `offline-verify` confinement.
 */
export declare function buildLinuxBwrapArgs(input: LinuxBwrapArgsInput): string[];
/**
 * Resolve the platform shell executable and arguments for direct (`confinementEnabled: false`)
 * shell execution.
 */
export declare function resolveDirectShellCommand(command: string, platform?: NodeJS.Platform, comSpec?: string | undefined): {
    readonly command: string;
    readonly args: readonly string[];
};
export declare class SandboxService implements SandboxExecutor {
    readonly confined: boolean;
    private readonly deniedWriteRoots;
    private readonly readOnlyRoots;
    private readonly defaultDenyParentRoots;
    private readonly namedRoots;
    private readonly scratchBaseDir;
    private readonly allowedLoopbackPorts;
    private readonly extraReadRoots;
    private readonly extraPath;
    private readonly authEnvKeys;
    constructor(options: SandboxServiceOptions);
    /** Dynamically register a loopback TCP port (e.g. local HTTP MCP server) for `online-agent`. */
    addAllowedLoopbackPort(port: number): void;
    /** Dynamically register a strictly read-only root (auto-readable, non-writable). */
    addReadOnlyRoot(dir: string): void;
    /** Dynamically register a strictly non-writable root (not auto-readable). */
    addDeniedWriteRoot(dir: string): void;
    /** Dynamically register a default-deny parent container root. */
    addDefaultDenyParentRoot(dir: string): void;
    /**
     * Verify the host OS confinement mechanism actually enforces filesystem and
     * network isolation. Throws `SandboxUnavailableError` if confinement is
     * enabled but broken or missing on this host.
     */
    verifyConfinement(): Promise<ConfinementCheckResult>;
    /**
     * Non-throwing health check wrapper around {@link verifyConfinement}.
     * Returns `{ ok: false, reason }` instead of throwing if confinement fails.
     */
    checkConfinementHealth(): Promise<ConfinementCheckResult>;
    exec(request: SandboxExecRequest): Promise<SandboxExecResult>;
    private collectStrictProtectedEntries;
    private verifyBinaryAvailable;
    private assertWritableRootsSafe;
    private expandCanonicalDirs;
    private buildConfinedEnv;
    private spawnDirect;
    private spawnProcess;
}
//# sourceMappingURL=sandbox-service.d.ts.map