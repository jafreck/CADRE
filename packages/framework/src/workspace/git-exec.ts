/**
 * Shared internal Git execution helpers for `@cadre-dev/framework/workspace`.
 *
 * @module workspace/git-exec
 */

import * as childProcess from 'node:child_process';
import { realpath } from 'node:fs/promises';
import { devNull } from 'node:os';
import { resolve } from 'node:path';
import { promisify } from 'node:util';
import { GitWorktreeError } from './types.js';

export const GIT_MAX_BUFFER_BYTES = 64 * 1024 * 1024;

function execFileAsync(
  file: string,
  args: readonly string[],
  options: childProcess.ExecFileOptionsWithStringEncoding,
): Promise<{ stdout: string; stderr: string }> {
  return promisify(childProcess.execFile)(file, args, options);
}

export function createIsolatedGitEnv(extra?: Record<string, string>): NodeJS.ProcessEnv {
  return {
    ...process.env,
    GIT_CONFIG_GLOBAL: process.platform === 'win32' ? 'NUL' : devNull,
    GIT_CONFIG_NOSYSTEM: '1',
    GIT_OPTIONAL_LOCKS: '0',
    GIT_TERMINAL_PROMPT: '0',
    ...extra,
  };
}

export interface GitCommandResult {
  readonly stdout: string;
  readonly stderr: string;
}

export function toGitWorktreeError(command: string, err: unknown): GitWorktreeError {
  if (err instanceof GitWorktreeError) {
    return err;
  }
  const execErr = err as {
    code?: number | string;
    stderr?: string;
    message?: string;
  };
  const exitCode = typeof execErr.code === 'number' ? execErr.code : null;
  const stderr = typeof execErr.stderr === 'string' ? execErr.stderr.trim() : '';
  const detail = stderr || execErr.message || 'Unknown git failure';
  return new GitWorktreeError(`Git command failed (${command}): ${detail}`, command, exitCode, stderr);
}

export async function runGitInCwd(
  cwd: string,
  args: readonly string[],
  extraEnv?: Record<string, string>,
): Promise<GitCommandResult> {
  const command = `git -C ${cwd} ${args.join(' ')}`;
  try {
    const result = await execFileAsync('git', ['-C', cwd, ...args], {
      maxBuffer: GIT_MAX_BUFFER_BYTES,
      encoding: 'utf8',
      env: createIsolatedGitEnv(extraEnv),
    });
    return {
      stdout: result.stdout,
      stderr: result.stderr,
    };
  } catch (err: unknown) {
    throw toGitWorktreeError(command, err);
  }
}

export async function runGitWithGitDir(
  gitDir: string,
  args: readonly string[],
  extraEnv?: Record<string, string>,
): Promise<GitCommandResult> {
  const command = `git --git-dir=${gitDir} ${args.join(' ')}`;
  try {
    const result = await execFileAsync('git', [`--git-dir=${gitDir}`, ...args], {
      maxBuffer: GIT_MAX_BUFFER_BYTES,
      encoding: 'utf8',
      env: createIsolatedGitEnv(extraEnv),
    });
    return {
      stdout: result.stdout,
      stderr: result.stderr,
    };
  } catch (err: unknown) {
    throw toGitWorktreeError(command, err);
  }
}

export async function runGitStatusCode(cwd: string, args: readonly string[]): Promise<number> {
  try {
    await execFileAsync('git', ['-C', cwd, ...args], {
      maxBuffer: GIT_MAX_BUFFER_BYTES,
      encoding: 'utf8',
      env: createIsolatedGitEnv(),
    });
    return 0;
  } catch (err: unknown) {
    const execErr = err as { code?: number | string };
    return typeof execErr.code === 'number' ? execErr.code : 1;
  }
}

export async function canonicalPath(targetPath: string): Promise<string> {
  try {
    return await realpath(targetPath);
  } catch {
    return resolve(targetPath);
  }
}
