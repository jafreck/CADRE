import { readFile } from 'node:fs/promises';
import { resolve, isAbsolute, join, dirname } from 'node:path';
import { homedir } from 'node:os';
import { listAgentBackendDescriptors } from '@cadre-dev/framework/runtime';
import { CadreConfigSchema, type CadreConfig } from './schema.js';
import { exists } from '../util/fs.js';

/**
 * Config as consumed by the runtime: all fields that loadConfig always
 * resolves are narrowed to required. Everything else is inherited as-is.
 */
export interface RuntimeConfig extends Omit<CadreConfig, 'stateDir' | 'worktreeRoot' | 'agent'> {
  /** Always an absolute path — resolved by loadConfig. */
  readonly stateDir: string;
  /** Always an absolute path — resolved by loadConfig. */
  readonly worktreeRoot: string;
  /** Always present (CadreConfigSchema defaults this object). */
  readonly agent: NonNullable<CadreConfig['agent']>;
  /** Directory for agent invocation logs. */
  readonly logsDir: string;
}

/**
 * Return the unified per-issue state directory under `<stateDir>/issues/<issueNumber>`.
 */
export function issueStateDir(stateDir: string, issueNumber: number | string): string {
  return join(stateDir, 'issues', String(issueNumber));
}

export class ConfigLoadError extends Error {
  constructor(
    message: string,
    public readonly details?: unknown,
  ) {
    super(message);
    this.name = 'ConfigLoadError';
  }
}

/**
 * Load, parse, and validate a cadre.config.json file.
 * Resolves relative paths to absolute and validates the repo is a git repository.
 */
export async function loadConfig(configPath: string): Promise<RuntimeConfig> {
  const absPath = isAbsolute(configPath) ? configPath : resolve(process.cwd(), configPath);
  const configDir = dirname(absPath);

  // Check file exists
  if (!(await exists(absPath))) {
    throw new ConfigLoadError(`Config file not found: ${absPath}`);
  }

  // Read and parse JSON
  let raw: unknown;
  try {
    const content = await readFile(absPath, 'utf-8');
    raw = JSON.parse(content);
  } catch (err) {
    throw new ConfigLoadError(`Failed to parse config file: ${absPath}`, err);
  }

  // Validate with Zod
  const result = CadreConfigSchema.safeParse(raw);
  if (!result.success) {
    const issues = result.error.issues
      .map((i) => `  - ${i.path.join('.')}: ${i.message}`)
      .join('\n');
    throw new ConfigLoadError(`Invalid config:\n${issues}`, result.error);
  }

  const config = result.data;

  // Resolve relative paths to absolute
  const resolvedRepoPath = isAbsolute(config.repoPath)
    ? config.repoPath
    : resolve(configDir, config.repoPath);

  // stateDir: all cadre state lives outside the target repo so it never pollutes git.
  // When no stateDir is specified, default to ~/.cadre/{projectName} so each
  // project gets its own checkpoint, logs, and worktree directories — preventing
  // concurrent runs from clobbering each other's state.
  const resolvedStateDir = config.stateDir
    ? isAbsolute(config.stateDir)
      ? config.stateDir
      : resolve(configDir, config.stateDir)
    : join(homedir(), '.cadre', config.projectName);

  const resolvedWorktreeRoot = config.worktreeRoot
    ? isAbsolute(config.worktreeRoot)
      ? config.worktreeRoot
      : resolve(resolvedStateDir, config.worktreeRoot)
    : join(resolvedStateDir, 'worktrees');

  /**
   * Resolve an agent directory path.
   *
   * - Absolute paths are returned unchanged.
    * - Paths starting with `.cadre/` or `.claude/` are treated as state-root-relative; the prefix
    *   is stripped and the remainder is resolved under `stateDir`.
   * - Simple bare names (e.g. `agents`, the new default) resolve under `stateDir`.
   * - Any other relative path (e.g. `.github/agents`) is assumed to be repo-relative and resolves
   *   against `repoPath`, since directories like `.github/` are tracked by git.
   */
  function resolveAgentDir(agentDir: string): string {
    if (isAbsolute(agentDir)) return agentDir;
    if (agentDir.startsWith('.cadre/')) {
      return join(resolvedStateDir, agentDir.slice('.cadre/'.length));
    }
    if (agentDir.startsWith('.claude/')) {
      return join(resolvedStateDir, agentDir.slice('.claude/'.length));
    }
    // Bare name with no path separator → stateDir (e.g. the default "agents")
    if (!agentDir.includes('/')) {
      return join(resolvedStateDir, agentDir);
    }
    // Everything else (e.g. `.github/agents`) is repo-relative
    return join(resolvedRepoPath, agentDir);
  }

  // Normalize backend-specific agent directories to avoid cwd-dependent
  // relative path behavior.
  const resolvedBackends = config.agent.backends
    ? Object.fromEntries(
        Object.entries(config.agent.backends).map(([name, options]) => {
          if (
            options !== null
            && options !== undefined
            && !Array.isArray(options)
            && typeof options === 'object'
            && typeof (options as Record<string, unknown>).agentDir === 'string'
          ) {
            return [
              name,
              {
                ...options,
                agentDir: resolveAgentDir((options as Record<string, unknown>).agentDir as string),
              },
            ];
          }
          return [name, options];
        }),
      )
    : undefined;
  const resolvedBuiltinOptions = Object.fromEntries(
    listAgentBackendDescriptors()
      .map((descriptor) => descriptor.name)
      .filter((name) => name in config.agent)
      .map((name) => {
        const current = (config.agent as Record<string, unknown>)[name];
        if (
          current !== null
          && current !== undefined
          && !Array.isArray(current)
          && typeof current === 'object'
          && typeof (current as Record<string, unknown>).agentDir === 'string'
        ) {
          return [
            name,
            {
              ...(current as Record<string, unknown>),
              agentDir: resolveAgentDir((current as Record<string, unknown>).agentDir as string),
            },
          ];
        }
        return [name, current];
      }),
  );
  const agent = {
    ...config.agent,
    ...(resolvedBackends !== undefined ? { backends: resolvedBackends } : {}),
    ...resolvedBuiltinOptions,
  } as typeof config.agent;

  // Validate repoPath is a git repository
  const gitDir = resolve(resolvedRepoPath, '.git');
  if (!(await exists(gitDir))) {
    throw new ConfigLoadError(
      `repoPath is not a git repository: ${resolvedRepoPath} (no .git directory found)`,
    );
  }

  const frozen: RuntimeConfig = {
    ...config,
    repoPath: resolvedRepoPath,
    stateDir: resolvedStateDir,
    worktreeRoot: resolvedWorktreeRoot,
    logsDir: join(resolvedStateDir, 'issues'),
    agent,
  };

  return Object.freeze(frozen);
}

/**
 * Apply CLI overrides to a loaded config.
 */
export function applyOverrides(
  config: RuntimeConfig,
  overrides: {
    resume?: boolean;
    dryRun?: boolean;
    issue?: number;
    maxParallelIssues?: number;
    issueIds?: number[];
    skipValidation?: boolean;
    noPr?: boolean;
    respondToReviews?: boolean;
    provider?: string;
  },
): RuntimeConfig {
  const merged = { ...config };

  if (overrides.resume != null) {
    merged.options = { ...merged.options, resume: overrides.resume };
  }

  if (overrides.dryRun != null) {
    merged.options = { ...merged.options, dryRun: overrides.dryRun };
  }

  if (overrides.issue != null) {
    merged.issues = { ids: [overrides.issue] };
  }

  if (overrides.issueIds && overrides.issueIds.length > 0) {
    merged.issues = { ids: overrides.issueIds };
  }

  if (overrides.maxParallelIssues != null) {
    merged.options = { ...merged.options, maxParallelIssues: overrides.maxParallelIssues };
  }

  if (overrides.skipValidation != null) {
    merged.options = { ...merged.options, skipValidation: overrides.skipValidation };
  }

  if (overrides.noPr != null) {
    merged.pullRequest = { ...merged.pullRequest, autoCreate: !overrides.noPr };
  }

  if (overrides.respondToReviews != null) {
    merged.options = { ...merged.options, respondToReviews: overrides.respondToReviews };
  }

  if (overrides.provider != null) {
    merged.isolation = { ...merged.isolation, provider: overrides.provider };
  }

  return Object.freeze(merged) as RuntimeConfig;
}
