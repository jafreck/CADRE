export interface CopilotUsageReceipt {
    readonly path: string;
    readonly writableRoot: string;
    /**
     * Collect once after the sandbox exits. An empty, absent or unsafe entry
     * contributes no usage evidence; the adapter can still use stdout. Host I/O
     * and permission errors are surfaced, not misreported as a missing receipt.
     */
    read(): Promise<string | undefined>;
}
/** Grant only writableRoot to this one child; never grant its parent or baseDir. */
export declare function withCopilotUsageReceipt<T>(run: (file: CopilotUsageReceipt) => Promise<T>, baseDir?: string): Promise<T>;
//# sourceMappingURL=usage-receipt.d.ts.map