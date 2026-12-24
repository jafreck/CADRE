import { z } from 'zod';
import { execShell } from './exec.js';
import { extractFailures } from './parse-failures.js';
import type { CommandExecutor } from '../types.js';

export const baselineResultsSchema = z.object({
  buildExitCode: z.number(),
  testExitCode: z.number(),
  buildFailures: z.array(z.string()),
  testFailures: z.array(z.string()),
});

export type BaselineResults = z.infer<typeof baselineResultsSchema>;

export interface CaptureBaselineConfig {
  cwd: string;
  buildCommand?: string;
  testCommand?: string;
  timeout?: number;
  /** Optional executor (e.g. an offline-verify SandboxSession or DockerSession). Defaults to host shell execution. */
  executor?: CommandExecutor;
}

async function runShell(
  command: string,
  cwd: string,
  timeout: number,
  executor?: CommandExecutor,
): Promise<{ exitCode: number | null; stdout: string; stderr: string }> {
  if (executor) {
    return executor.run({ command, shell: true, cwd, timeoutMs: timeout });
  }
  return execShell(command, { cwd, timeout });
}

/**
 * Run build and test commands and collect baseline results.
 * Pure command-running logic — no file I/O.
 */
export async function captureBaseline(config: CaptureBaselineConfig): Promise<BaselineResults> {
  const { cwd, buildCommand, testCommand, timeout = 300_000, executor } = config;

  let buildExitCode = 0;
  let testExitCode = 0;
  let buildFailures: string[] = [];
  let testFailures: string[] = [];

  if (buildCommand) {
    const result = await runShell(buildCommand, cwd, timeout, executor);
    buildExitCode = result.exitCode ?? 1;
    if (buildExitCode !== 0) {
      buildFailures = extractFailures(result.stderr + result.stdout);
    }
  }

  if (testCommand) {
    const result = await runShell(testCommand, cwd, timeout, executor);
    testExitCode = result.exitCode ?? 1;
    if (testExitCode !== 0) {
      testFailures = extractFailures(result.stderr + result.stdout);
    }
  }

  return { buildExitCode, testExitCode, buildFailures, testFailures };
}
