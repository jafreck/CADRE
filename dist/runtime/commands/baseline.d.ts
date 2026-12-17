import { z } from 'zod';
export declare const baselineResultsSchema: z.ZodObject<{
    buildExitCode: z.ZodNumber;
    testExitCode: z.ZodNumber;
    buildFailures: z.ZodArray<z.ZodString>;
    testFailures: z.ZodArray<z.ZodString>;
}, z.core.$strip>;
export type BaselineResults = z.infer<typeof baselineResultsSchema>;
export interface CaptureBaselineConfig {
    cwd: string;
    buildCommand?: string;
    testCommand?: string;
    timeout?: number;
}
/**
 * Run build and test commands and collect baseline results.
 * Pure command-running logic — no file I/O.
 */
export declare function captureBaseline(config: CaptureBaselineConfig): Promise<BaselineResults>;
//# sourceMappingURL=baseline.d.ts.map