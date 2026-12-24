import { z } from 'zod';

const IsolationDockerOptionsSchema = z.object({
  /** Docker image to use for isolation (e.g. "node:20-slim"). */
  image: z.string().optional(),
  /** Extra arguments to pass to the docker run command. */
  extraArgs: z.array(z.string()).optional(),
});

const IsolationConfigSchema = z
  .object({
    /** Enable isolation for agent invocations. */
    enabled: z.boolean().default(false),
    /** Isolation provider to use. */
    provider: z.string().min(1).default('host'),
    /** Policy profile name to apply. */
    policyProfile: z.string().default('default'),
    /** Fall back to host execution if the configured provider is unavailable. */
    allowFallbackToHost: z.boolean().default(false),
    /** Docker-specific options (used when provider is 'docker'). */
    dockerOptions: IsolationDockerOptionsSchema.optional(),
  })
  .default({ enabled: false, provider: 'host', policyProfile: 'default', allowFallbackToHost: false });

export type IsolationConfig = z.infer<typeof IsolationConfigSchema>;

const NotificationsProviderSchema = z.object({
  /** Provider type. */
  type: z.string().min(1),
  /** Webhook URL (webhook/slack providers). Supports ${ENV_VAR} syntax. */
  url: z.string().optional(),
  /** Slack channel (slack provider). */
  channel: z.string().optional(),
  /** Log file path (log provider). */
  logFile: z.string().optional(),
  /** Event types to include. Omit to receive all events. */
  events: z.array(z.string()).optional(),
});

const NotificationsConfigSchema = z
  .object({
    /** Enable notifications. */
    enabled: z.boolean().default(false),
    /** Notification providers. */
    providers: z.array(NotificationsProviderSchema).default([]),
  })
  .default({ enabled: false, providers: [] });

export type NotificationsConfig = z.infer<typeof NotificationsConfigSchema>;

const CopilotEffortSchema = z.enum(['low', 'medium', 'high', 'xhigh']);

const DeepSeekHarnessConfigSchema = z
  .object({
    /** DeepSeek Harness CLI executable. */
    cliCommand: z.string().default('dsh'),
    /** DSH profile used for one-shot agent runs. */
    profile: z.string().default('headless'),
    /** Directory where plain `{agent}.md` instruction files live. */
    agentDir: z.string().default('agents'),
    /** Permission preset forwarded to DSH as `--permission-mode`. */
    permissionMode: z.string().default('workspace-write'),
    /** Approval behavior forwarded to DSH as `--approval-policy`. */
    approvalPolicy: z.enum(['ask', 'never']).default('never'),
    /** Registered DSH provider route used when a model override is configured. */
    provider: z.string().optional(),
    /** DSH model id. Omit to use the active DSH profile's model selection. */
    model: z.string().optional(),
    /** Optional DSH reasoning effort applied alongside a model override. */
    reasoningEffort: z.string().optional(),
    /** Extra DSH arguments inserted before CADRE's managed arguments. */
    extraArgs: z.array(z.string()).default([]),
    /** Disable plain-text token-usage fallbacks for this backend. */
    structuredUsageOnly: z.boolean().default(false),
  })
  .prefault({});

const AntigravityModeSchema = z.enum(['accept-edits', 'auto', 'plan']);

const AntigravityOutputFormatSchema = z.enum(['json', 'stream-json']);

const AntigravityEffortSchema = z.enum(['none', 'low', 'medium', 'high', 'xhigh', 'max']);

const AntigravityConfigSchema = z
  .object({
    /** Antigravity CLI executable. */
    cliCommand: z.string().default('agy'),
    /** Directory where plain `{agent}.md` instruction files live. */
    agentDir: z.string().default('agents'),
    /** Headless output format forwarded as `--output-format`. */
    outputFormat: AntigravityOutputFormatSchema.default('json'),
    /** Agent execution mode forwarded as `--mode`. */
    mode: AntigravityModeSchema.optional(),
    /** Antigravity model id. Omit to use the CLI's default model. */
    model: z.string().optional(),
    /** Optional reasoning effort level forwarded as `--effort`. */
    effort: AntigravityEffortSchema.optional(),
    /** Run inside Antigravity's terminal sandbox (`--sandbox`). */
    sandbox: z.boolean().default(false),
    /** Pass `--dangerously-skip-permissions` for unattended execution. */
    dangerouslySkipPermissions: z.boolean().default(false),
    /** Pass `--disable-slash-commands` in print mode. */
    disableSlashCommands: z.boolean().default(false),
    /** Pass `--no-server` to run with an embedded language server. */
    noServer: z.boolean().default(false),
    /** Optional headless timeout duration forwarded as `--print-timeout` (e.g. `10m`, `300s`). */
    printTimeout: z.string().optional(),
    /** Extra CLI arguments inserted before CADRE's managed arguments. */
    extraArgs: z.array(z.string()).default([]),
    /** Disable plain-text token-usage fallbacks for this backend. */
    structuredUsageOnly: z.boolean().default(false),
  })
  .prefault({});

export const AgentConfigSchema = z.object({
  /** Which AI backend to use for agent invocations. */
  backend: z.string().min(1).default('copilot'),
  /** Model identifier to pass to the backend (overrides backend-specific default). */
  model: z.string().default('claude-sonnet-4.6'),
  /** Timeout in milliseconds for agent invocations. */
  timeout: z.number().int().default(300_000),
  /** Copilot-backend-specific options. */
  copilot: z
    .object({
      cliCommand: z.string().default('copilot'),
      agentDir: z.string().default('agents'),
      allowAllTools: z.boolean().default(true),
      allowAllPaths: z.boolean().default(true),
      /** Reasoning effort level to pass to the Copilot CLI via --effort. */
      effort: CopilotEffortSchema.optional(),
      costOverrides: z
        .record(
          z.string(),
          z.object({
            input: z.number().min(0),
            output: z.number().min(0),
          }),
        )
        .optional(),
    })
    .prefault({}),
  /** Claude-backend-specific options. */
  claude: z
    .object({
      cliCommand: z.string().default('claude'),
      /** Directory where Claude subagent files live. */
      agentDir: z.string().default('agents'),
      allowedTools: z.string().default('Bash,Read,Write,Edit,MultiEdit,Glob,Grep,TodoRead,TodoWrite,mcp__*'),
    })
    .prefault({}),
  /** DeepSeek Harness (`dsh`) backend-specific options. */
  deepseek: DeepSeekHarnessConfigSchema,
  /** Google Antigravity CLI (`agy`) backend-specific options. */
  antigravity: AntigravityConfigSchema,
  /** Arbitrary options for registered custom backends, keyed by backend name. */
  backends: z.record(z.string(), z.record(z.string(), z.unknown()).optional()).optional(),
});

export const CadreConfigSchema = z.object({
  /** Human-readable project name, used for directory naming. */
  projectName: z.string().min(1).regex(/^[a-z0-9-]+$/),

  /** Platform to use for issue tracking and PRs. */
  platform: z.enum(['github', 'azure-devops']),

  /**
   * Repository identifier.
   * For GitHub: "owner/repo" format.
   * For Azure DevOps: the repository name (or "project/repo").
   */
  repository: z.string().min(1),

  /** Path to the local clone of the repository (the main worktree). */
  repoPath: z.string(),

  /** Base branch that worktrees are created from (e.g. "main", "develop"). */
  baseBranch: z.string().default('main'),

  /**
   * Directory where all cadre state is stored (logs, checkpoints, reports, agents, worktrees).
    * Defaults to `~/.cadre/` so cadre never writes inside the target repository.
   * Can be overridden to any absolute or relative path.
   */
  stateDir: z.string().optional(),

  /** Where to create worktree directories. Defaults to `{stateDir}/worktrees/`. */
  worktreeRoot: z.string().optional(),

  /** Issue selection — either explicit IDs or a query. */
  issues: z.union([
    z.object({
      ids: z.array(z.number().int().positive()),
    }),
    z.object({
      query: z.object({
        labels: z.array(z.string()).optional(),
        milestone: z.string().optional(),
        assignee: z.string().optional(),
        state: z.enum(['open', 'closed', 'all']).default('open'),
        limit: z.number().int().min(1).default(10),
      }),
    }),
  ]),

  /** Branch naming template. Supports {issue} and {title} placeholders. */
  branchTemplate: z.string().default('cadre/issue-{issue}'),

  /** Commit message conventions. */
  commits: z
    .object({
      /** Use conventional commits (feat:, fix:, etc.). */
      conventional: z.boolean().default(true),
      /** Sign commits with GPG. */
      sign: z.boolean().default(false),
      /** Commit after each completed phase. */
      commitPerPhase: z.boolean().default(true),
      /** Squash all phase commits into one before PR. */
      squashBeforePR: z.boolean().default(false),
    })
    .prefault({}),

  /** Pull request configuration. */
  pullRequest: z
    .object({
      /** Auto-create PR when issue pipeline completes. */
      autoCreate: z.boolean().default(true),
      /** Auto-complete behavior for created/updated PRs. */
      autoComplete: z
        .union([
          z.boolean(),
          z
            .object({
              /** Enable PR auto-complete. */
              enabled: z.boolean().default(false),
              /** Merge strategy to use for PR auto-complete. */
              merge_method: z.enum(['merge', 'squash', 'rebase']).default('squash'),
            })
            .prefault({}),
        ])
        .default(false),
      /** Draft PR instead of ready-for-review. */
      draft: z.boolean().default(true),
      /** Add labels to the PR. */
      labels: z.array(z.string()).default(['cadre-generated']),
      /** Request review from these users. */
      reviewers: z.array(z.string()).default([]),
      /** Link PR to the issue (closes #N). */
      linkIssue: z.boolean().default(true),
    })
    .prefault({}),

  options: z
    .object({
      /** Max issues processed in parallel (each in its own worktree). */
      maxParallelIssues: z.number().int().min(1).max(20).default(3),
      /** Max agents running in parallel within a single issue pipeline. */
      maxParallelAgents: z.number().int().min(1).max(10).default(3),
      /** Max retries per task before marking blocked. */
      maxRetriesPerTask: z.number().int().min(1).max(5).default(3),
      /** Total token budget across all issues (optional cap). */
      tokenBudget: z.number().int().optional(),
      /** Per-issue token budget (optional cap). */
      perIssueTokenBudget: z.number().int().optional(),
      /** Dry run — analyze and plan only, no code changes. */
      dryRun: z.boolean().default(false),
      /** Resume from last checkpoint. */
      resume: z.boolean().default(false),
      /** Delay between agent invocations in ms (rate limiting). */
      invocationDelayMs: z.number().int().min(0).default(0),
      /** Run build command after implementation to verify compilation. */
      buildVerification: z.boolean().default(true),
      /** Run test command after implementation to verify tests pass. */
      testVerification: z.boolean().default(true),
      /** Run a build check after each task completes (within the issue pipeline). */
      perTaskBuildCheck: z.boolean().default(true),
      /** Max fix-surgeon rounds per failing per-task build check. */
      maxBuildFixRounds: z.number().int().min(1).max(5).default(2),
      /** Skip pre-run validation checks. */
      skipValidation: z.boolean().default(false),
      /** Max fix-surgeon rounds per failing build/test command. */
      maxIntegrationFixRounds: z.number().int().min(1).max(5).default(1),
      /** Skip baseline capture and treat all failures as regressions. */
      skipBaseline: z.boolean().default(false),
      /** Number of ambiguous tasks that triggers the ambiguity gate. */
      ambiguityThreshold: z.number().int().min(0).default(5),
      /** Halt the pipeline when the ambiguity gate fires instead of continuing. */
      haltOnAmbiguity: z.boolean().default(false),
      /** Enable automatic reply comments on resolved review threads. */
      respondToReviews: z.boolean().default(false),
      /** Max fix-surgeon retries for the whole-PR review. */
      maxWholePrReviewRetries: z.number().int().min(1).max(5).default(2),
      /** Max gate-retry iterations per phase (1 = one retry after initial gate failure). */
      maxGateRetries: z.number().int().min(1).max(5).default(1),
      /** Post an issue comment with the cost summary when the pipeline finishes. */
      postCostComment: z.boolean().default(false),
    })
    .prefault({}),

  /** Build and test commands to run inside the worktree. */
  commands: z
    .object({
      /** Install dependencies command (runs once per worktree). */
      install: z.string().optional(),
      /** Build/compile command. */
      build: z.string().optional(),
      /** Test command. */
      test: z.string().optional(),
      /** Lint command. */
      lint: z.string().optional(),
    })
    .prefault({}),

  environment: z
    .object({
      inheritShellPath: z.boolean().default(true),
      shell: z.string().optional(),
      extraPath: z.array(z.string()).default([]),
    })
    .prefault({}),

  /**
   * GitHub MCP server and authentication configuration.
   * Required when platform is "github".
   *
   * If omitted entirely, CADRE will look for GITHUB_TOKEN in the environment
   * and use the default `github-mcp-server stdio` command.
   */
  github: z
    .object({
      /** MCP server spawn configuration. */
      mcpServer: z
        .object({
          /** Command to launch the GitHub MCP server. */
          command: z.string(),
          /** Arguments for the server command. */
          args: z.array(z.string()).default([]),
        })
        .default({
          command: 'github-mcp-server',
          args: ['stdio'],
        }),

      /**
       * Authentication method. Two options:
       *
       * 1. **Token** (simplest — works with `gh auth token`, Copilot CLI, Claude CLI):
       *    `{ "token": "${GITHUB_TOKEN}" }`
       *
       * 2. **GitHub App** (for CI / org-level access):
       *    `{ "appId": "...", "installationId": "...", "privateKeyFile": "..." }`
       *
       * If omitted, CADRE auto-detects from GITHUB_TOKEN env var.
       * Supports ${ENV_VAR} syntax in all values.
       */
      auth: z
        .union([
          // Token-based auth (PAT or gh auth token)
          z.object({
            /** Personal access token or `gh auth token` output. */
            token: z.string().min(1),
          }),
          // GitHub App auth (existing)
          z.object({
            /** GitHub App ID. */
            appId: z.string().min(1),
            /** GitHub App installation ID for the target repository/org. */
            installationId: z.string().min(1),
            /**
             * Path to the PEM-encoded private key file.
             * Supports ${ENV_VAR} syntax to reference host environment variables.
             */
            privateKeyFile: z.string().min(1),
          }),
        ])
        .optional(),
    })
    .optional(),

  /** Controls which lifecycle events post comments to the issue. */
  issueUpdates: z
    .object({
      /** Master switch — disable all issue comments at once. */
      enabled: z.boolean().default(true),
      /** Post a comment when an issue pipeline starts. */
      onStart: z.boolean().default(true),
      /** Post a comment when each phase completes. */
      onPhaseComplete: z.boolean().default(false),
      /** Post a comment when the pipeline completes successfully. */
      onComplete: z.boolean().default(true),
      /** Post a comment when the pipeline fails. */
      onFailed: z.boolean().default(true),
      /** Post a comment when approaching the token budget limit. */
      onBudgetWarning: z.boolean().default(true),
    })
    .prefault({}),

  /**
   * Azure DevOps configuration.
   * Required when platform is "azure-devops".
   */
  azureDevOps: z
    .object({
      /** Azure DevOps organization name. */
      organization: z.string().min(1),
      /** Azure DevOps project name. */
      project: z.string().min(1),
      /** Repository name within the project (defaults to project name). */
      repositoryName: z.string().optional(),
      /** Authentication credentials. */
      auth: z.object({
        /**
         * Personal Access Token.
         * Supports ${ENV_VAR} syntax to reference host environment variables.
         */
        pat: z.string().min(1),
      }),
    })
    .optional(),

  /** Notification provider configuration. Optional; defaults to disabled. */
  notifications: NotificationsConfigSchema,

  /** Agent backend configuration. */
  agent: AgentConfigSchema.prefault({}),

  /** Review response configuration. */
  reviewResponse: z
    .object({
      /** Automatically post a reply comment when a review thread is resolved. */
      autoReplyOnResolved: z.boolean().default(false),
    })
    .prefault({}),

  /** DAG (dependency graph) configuration for ordering issues by dependency. */
  dag: z
    .object({
      /** Enable DAG-based dependency ordering. */
      enabled: z.boolean().default(false),
      /** Run build verification on dependency branches before merging. */
      verifyDepsBuild: z.boolean().default(false),
      /** Automatically merge dependency branches when ready. */
      autoMerge: z.boolean().default(false),
      /** Strategy when dependency-branch merge conflicts are encountered. */
      onDependencyMergeConflict: z.enum(['fail', 'resolve']).default('fail'),
    })
    .default({ enabled: false, verifyDepsBuild: false, autoMerge: false, onDependencyMergeConflict: 'fail' }),

  /** Isolation provider configuration for agent invocations. */
  isolation: IsolationConfigSchema,

  /**
   * Lore knowledge-base configuration.
   *
   * When enabled, cadre builds a Lore index for the target repo once per issue
   * and registers the Lore MCP server in each worktree so agents can query a
   * pre-built knowledge base instead of reading full files.
   */
  lore: z
    .object({
      /** Enable the Lore knowledge-base integration. */
      enabled: z.boolean().default(false),
      /**
       * Command used to invoke the Lore CLI.  Defaults to `lore`.
       * The CLI must support `lore index --root <dir> --db <path>` and
       * `lore mcp --db <path>`.
       */
      command: z.string().default('lore'),
      /** Extra arguments appended to `lore index --root <worktree> --db <db>`. */
      indexArgs: z.array(z.string()).default([]),
      /**
       * Arguments for the Lore MCP server command written into each
       * worktree's MCP config.  Defaults to `['mcp']`.
       */
      serveArgs: z.array(z.string()).default(['mcp']),
      /**
       * Timeout in milliseconds for the index build step.
       * Defaults to 120 000 (2 min).
       */
      indexTimeout: z.number().int().min(1000).default(120_000),
    })
    .optional(),
});

export type CadreConfig = z.infer<typeof CadreConfigSchema>;
