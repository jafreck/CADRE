# cadre.config.json Schema Reference

All fields are optional unless marked **required**.

---

## Top-level fields

| Field | Type | Required | Default | Description |
|---|---|---|---|---|
| `projectName` | `string` | ✓ | — | Human-readable project name used for directory naming. Lowercase alphanumeric and hyphens only (`^[a-z0-9-]+$`). |
| `platform` | `"github" \| "azure-devops"` | ✓ | — | Issue-tracking and PR platform. |
| `repository` | `string` | ✓ | — | Repository identifier. GitHub: `"owner/repo"`. Azure DevOps: `"project/repo"` or just the repo name. |
| `repoPath` | `string` | ✓ | — | Path to the local clone of the repository (the main worktree). Use `"."` when running from the repo root. |
| `baseBranch` | `string` | | `"main"` | Branch that issue worktrees are created from. |
| `stateDir` | `string` | | `~/.cadre/<projectName>/` | Directory where all CADRE runtime state is stored (fleet logs, checkpoints, reports, agents, worktrees, and unified per-issue directories under `<stateDir>/issues/<N>/`). |
| `worktreeRoot` | `string` | | `<stateDir>/worktrees/` | Directory where per-issue git worktrees are placed. |
| `branchTemplate` | `string` | | `"cadre/issue-{issue}"` | Branch naming template. Supports `{issue}` (issue number) and `{title}` (slugified title) placeholders. |

---

## `issues`

Selects which issues to work on. Provide **one** of the two forms below.

### Explicit IDs

```json
"issues": {
  "ids": [42, 43, 44]
}
```

| Field | Type | Description |
|---|---|---|
| `ids` | `number[]` | Exact issue numbers to process. |

### Query

```json
"issues": {
  "query": {
    "state": "open",
    "labels": ["dogfooding"],
    "limit": 20
  }
}
```

| Field | Type | Default | Description |
|---|---|---|---|
| `state` | `"open" \| "closed" \| "all"` | `"open"` | Filter by issue state. |
| `labels` | `string[]` | — | Filter to issues that have **all** of these labels. |
| `milestone` | `string` | — | Filter by milestone title. |
| `assignee` | `string` | — | Filter by assignee login. |
| `limit` | `number` (1–100) | `10` | Maximum number of issues to return. |

---

## `commits`

| Field | Type | Default | Description |
|---|---|---|---|
| `conventional` | `boolean` | `true` | Use [Conventional Commits](https://www.conventionalcommits.org/) format (`feat:`, `fix:`, etc.). |
| `sign` | `boolean` | `false` | Sign commits with GPG. |
| `commitPerPhase` | `boolean` | `true` | Commit after each completed pipeline phase. |
| `squashBeforePR` | `boolean` | `false` | Squash all phase commits into a single commit before opening the PR. |

---

## `pullRequest`

| Field | Type | Default | Description |
|---|---|---|---|
| `autoCreate` | `boolean` | `true` | Automatically open a PR when the issue pipeline completes. |
| `autoComplete` | `boolean \| { enabled?: boolean, merge_method?: "merge" \| "squash" \| "rebase" }` | `false` | Auto-complete issue PRs after creation/update. Boolean `true` defaults to squash; object form lets you choose `merge_method`. |
| `draft` | `boolean` | `true` | Open the PR as a draft. |
| `labels` | `string[]` | `["cadre-generated"]` | Labels to apply to the PR. |
| `reviewers` | `string[]` | `[]` | GitHub/ADO usernames to request reviews from. |
| `linkIssue` | `boolean` | `true` | Add a `Closes #N` footer to the PR body to auto-close the issue on merge. |

---

## `options`

| Field | Type | Default | Description |
|---|---|---|---|
| `maxParallelIssues` | `number` (1–20) | `3` | Maximum number of issues processed simultaneously (each in its own worktree). |
| `maxParallelAgents` | `number` (1–10) | `3` | Maximum agents running in parallel within a single issue pipeline. |
| `maxRetriesPerTask` | `number` (1–5) | `3` | Retries before marking a task as blocked. |
| `tokenBudget` | `number` | — | Total token cap across all issues. Omit for no cap. |
| `perIssueTokenBudget` | `number` | — | Per-issue token cap. Omit for no cap. |
| `dryRun` | `boolean` | `false` | Analyze and plan only — no code changes, commits, or PRs. |
| `resume` | `boolean` | `false` | Resume from the last checkpoint instead of starting fresh. |
| `invocationDelayMs` | `number` | `0` | Delay in milliseconds between agent invocations (rate-limiting). |
| `buildVerification` | `boolean` | `true` | Run `commands.build` after the implementation phase to verify compilation. |
| `testVerification` | `boolean` | `true` | Run `commands.test` after the implementation phase to verify tests pass. |
| `perTaskBuildCheck` | `boolean` | `true` | Run a build check after each individual task completes. |
| `maxBuildFixRounds` | `number` (1–5) | `2` | Maximum fix-surgeon rounds per failing per-task build check. |
| `maxIntegrationFixRounds` | `number` (1–5) | `1` | Maximum fix-surgeon rounds per failing end-of-phase build/test command. |
| `skipBaseline` | `boolean` | `false` | Skip baseline capture and treat all failures as regressions. |
| `skipValidation` | `boolean` | `false` | Skip pre-run validation checks (agent files, git state, etc.). |
| `ambiguityThreshold` | `number` | `5` | Number of ambiguous tasks required to trigger the ambiguity gate. |
| `haltOnAmbiguity` | `boolean` | `false` | Halt the pipeline when the ambiguity gate fires instead of continuing. |
| `respondToReviews` | `boolean` | `false` | Address open PR review comments instead of starting a new pipeline. |
| `maxWholePrReviewRetries` | `number` (1–5) | `2` | Maximum fix-surgeon retries for the whole-PR review. |
| `maxGateRetries` | `number` (1–5) | `1` | Maximum gate-retry iterations per phase. |
| `postCostComment` | `boolean` | `false` | Post an issue comment with the cost summary when the pipeline finishes. |

---

## `commands`

Shell commands executed inside the issue worktree.

| Field | Type | Description |
|---|---|---|
| `install` | `string` | Dependency installation command, run once per worktree (e.g. `"npm install"`). |
| `build` | `string` | Build/compile command (e.g. `"npm run build"`). |
| `test` | `string` | Test command (e.g. `"npx vitest run"`). |
| `lint` | `string` | Lint command (optional). |

---

## `isolation`

Optional. Configures workload isolation for agent sessions. Built-in providers are `"host"` (`@cadre-dev/framework/runtime`) and `"docker"` (`@cadre-dev/runtime-provider-docker`).

| Field | Type | Default | Description |
|---|---|---|---|
| `enabled` | `boolean` | `false` | Enable isolation for agent invocations. |
| `provider` | `string` | `"host"` | Isolation provider identifier. Built-ins: `"host"`, `"docker"`. Plugin providers may register additional identifiers. |
| `policyProfile` | `string` | `"default"` | Isolation policy profile name to apply. |
| `allowFallbackToHost` | `boolean` | `false` | Fall back to host execution if the configured provider is unavailable. |
| `dockerOptions.image` | `string` | — | Docker image to use when `provider` is `"docker"` (e.g. `"node:22-slim"`). |
| `dockerOptions.extraArgs` | `string[]` | — | Extra arguments passed to `docker run`. |

---

## `agent`

Agent backend configuration.

| Field | Type | Default | Description |
|---|---|---|---|
| `backend` | `string` | `"copilot"` | AI backend identifier. Built-ins: `"copilot"`, `"claude"`, `"deepseek"`, `"antigravity"`. Additional backends can be registered via plugin API. |
| `model` | `string` | `"claude-sonnet-4.6"` | Model identifier override (takes precedence over backend-specific default). |
| `timeout` | `number` | `300000` | Timeout in ms override for all agents. |
| `copilot.cliCommand` | `string` | `"copilot"` | Copilot CLI executable. |
| `copilot.agentDir` | `string` | `"agents"` | Agent file directory (bare names resolve under `<stateDir>/`; paths like `".github/agents"` resolve under `repoPath`). |
| `copilot.allowAllTools` | `boolean` | `true` | Pass `--allow-all-tools` to Copilot CLI. |
| `copilot.allowAllPaths` | `boolean` | `true` | Pass `--allow-all-paths` to Copilot CLI. |
| `copilot.effort` | `"low" \| "medium" \| "high" \| "xhigh"` | — | Optional Copilot reasoning effort passed through as `--effort`. |
| `copilot.costOverrides` | `Record<string, { input, output }>` | — | Per-model cost overrides. |
| `claude.cliCommand` | `string` | `"claude"` | Claude CLI executable. |
| `claude.agentDir` | `string` | `"agents"` | Directory where Claude subagent files live (resolved with the same rules as `copilot.agentDir`). |
| `claude.allowedTools` | `string` | `"Bash,Read,Write,Edit,MultiEdit,Glob,Grep,TodoRead,TodoWrite,mcp__*"` | Comma-separated allowed tools passed to Claude CLI. |
| `deepseek.cliCommand` | `string` | `"dsh"` | DeepSeek Harness CLI executable. |
| `deepseek.profile` | `string` | `"headless"` | DSH profile used for one-shot agent runs. |
| `deepseek.agentDir` | `string` | `"agents"` | Directory containing plain `{agent}.md` role instructions (resolved with the same rules as `copilot.agentDir`). |
| `deepseek.permissionMode` | `string` | `"workspace-write"` | DSH permission preset passed as `--permission-mode`. |
| `deepseek.approvalPolicy` | `"ask" \| "never"` | `"never"` | DSH approval policy passed as `--approval-policy`. |
| `deepseek.provider` | `string` | `"deepseek-official"` when a model is set | DSH provider route used with a model override. |
| `deepseek.model` | `string` | — | DSH model id (`deepseek-v4.1-flash` or `deepseek-v4-pro`). Omit to use the active DSH profile's model selection. |
| `deepseek.reasoningEffort` | `string` | — | DSH reasoning effort used with a model override (for example, `high` with `deepseek-v4.1-flash`). |
| `deepseek.extraArgs` | `string[]` | `[]` | Extra DSH arguments inserted before CADRE's managed arguments. |
| `deepseek.structuredUsageOnly` | `boolean` | `false` | Disable plain-text token-usage fallbacks. |
| `antigravity.cliCommand` | `string` | `"agy"` | Google Antigravity CLI executable. |
| `antigravity.agentDir` | `string` | `"agents"` | Directory containing plain `{agent}.md` role instructions (resolved with the same rules as `copilot.agentDir`). |
| `antigravity.outputFormat` | `"json" \| "stream-json"` | `"json"` | Headless output format forwarded as `--output-format`. |
| `antigravity.mode` | `"accept-edits" \| "auto" \| "plan"` | — | Agent execution mode forwarded as `--mode`. |
| `antigravity.model` | `string` | — | Antigravity model id. Omit to use the CLI's default model. |
| `antigravity.effort` | `"none" \| "low" \| "medium" \| "high" \| "xhigh" \| "max"` | — | Optional reasoning effort forwarded as `--effort`. |
| `antigravity.sandbox` | `boolean` | `false` | Pass `--sandbox` to Antigravity CLI. |
| `antigravity.dangerouslySkipPermissions` | `boolean` | `false` | Pass `--dangerously-skip-permissions` for unattended execution. |
| `antigravity.disableSlashCommands` | `boolean` | `false` | Pass `--disable-slash-commands` in print mode. |
| `antigravity.noServer` | `boolean` | `false` | Pass `--no-server` to run with an embedded language server. |
| `antigravity.printTimeout` | `string` | — | Optional headless timeout duration forwarded as `--print-timeout` (e.g. `"10m"`, `"300s"`). |
| `antigravity.extraArgs` | `string[]` | `[]` | Extra Antigravity CLI arguments inserted before CADRE's managed arguments. |
| `antigravity.structuredUsageOnly` | `boolean` | `false` | Disable plain-text token-usage fallbacks. |
| `backends` | `Record<string, Record<string, unknown>>` | — | Generic option objects for registered custom backends, keyed by normalized backend name. |

---

## `environment`

| Field | Type | Default | Description |
|---|---|---|---|
| `inheritShellPath` | `boolean` | `true` | Pass the current `PATH` to agent subprocesses. |
| `shell` | `string` | — | Shell to use for command execution (e.g. `"/bin/zsh"`). |
| `extraPath` | `string[]` | `[]` | Additional directories prepended to `PATH` for agent subprocesses. |

---

## `github`

GitHub-specific configuration. Required when `platform` is `"github"`. If omitted cadre auto-detects `GITHUB_TOKEN` from the environment and uses `github-mcp-server stdio` as the MCP server.

### `github.mcpServer`

| Field | Type | Default | Description |
|---|---|---|---|
| `command` | `string` | `"github-mcp-server"` | Command to launch the GitHub MCP server. |
| `args` | `string[]` | `["stdio"]` | Arguments for the server command. |

### `github.auth`

Provide **one** of the two forms:

**Token (PAT or `gh auth token`)**
```json
"auth": { "token": "${GITHUB_TOKEN}" }
```

**GitHub App (for CI / org-level access)**
```json
"auth": {
  "appId": "123456",
  "installationId": "78901234",
  "privateKeyFile": "/path/to/private-key.pem"
}
```

All values support `${ENV_VAR}` substitution.

---

## `azureDevOps`

Required when `platform` is `"azure-devops"`. Omit for GitHub.

| Field | Type | Description |
|---|---|---|
| `organization` | `string` | Azure DevOps organization name. |
| `project` | `string` | Azure DevOps project name. |
| `repositoryName` | `string` | Repository name within the project (defaults to the project name). |
| `auth.pat` | `string` | Personal Access Token. Supports `${ENV_VAR}` syntax. |

---

## `issueUpdates`

Controls which lifecycle events post comments back to the GitHub/ADO issue.

| Field | Type | Default | Description |
|---|---|---|---|
| `enabled` | `boolean` | `true` | Master switch — disables all issue comments when `false`. |
| `onStart` | `boolean` | `true` | Post a comment when the pipeline starts. |
| `onPhaseComplete` | `boolean` | `false` | Post a comment after each phase completes. |
| `onComplete` | `boolean` | `true` | Post a comment when the pipeline succeeds. |
| `onFailed` | `boolean` | `true` | Post a comment when the pipeline fails. |
| `onBudgetWarning` | `boolean` | `true` | Post a comment when approaching the token budget limit. |

---

## `notifications`

Out-of-band notifications sent independently of issue comments.

| Field | Type | Default | Description |
|---|---|---|---|
| `enabled` | `boolean` | `false` | Enable the notifications subsystem. |
| `providers` | `Provider[]` | `[]` | List of notification provider configs (see below). |

### Provider types

**`webhook`**
```json
{ "type": "webhook", "url": "${WEBHOOK_URL}", "events": ["issue.completed"] }
```

**`slack`**
```json
{ "type": "slack", "url": "${SLACK_WEBHOOK_URL}", "channel": "#builds", "events": ["fleet-completed", "issue-failed"] }
```

**`log`**
```json
{ "type": "log", "logFile": ".cadre/notifications.log" }
```

| Field | Type | Description |
|---|---|---|
| `type` | `string` | Provider type identifier. Built-ins: `"webhook"`, `"slack"`, `"log"`; plugin providers can register additional types. |
| `url` | `string` | Webhook URL (`webhook` and `slack` providers). Supports `${ENV_VAR}`. |
| `channel` | `string` | Slack channel (`slack` provider). |
| `logFile` | `string` | Log file path (`log` provider). |
| `events` | `string[]` | Events to subscribe to. Omit to receive all events. |

---

## `dag`

Dependency-graph scheduling for ordering issues that depend on one another.

| Field | Type | Default | Description |
|---|---|---|---|
| `enabled` | `boolean` | `false` | Enable DAG-based dependency ordering (can also be enabled with `--dag`). |
| `verifyDepsBuild` | `boolean` | `false` | Run build verification on composed dependency branches before starting issue work. |
| `autoMerge` | `boolean` | `false` | Automatically merge dependency branches when ready. |
| `onDependencyMergeConflict` | `"fail" \| "resolve"` | `"fail"` | Strategy when dependency-branch merge conflicts occur (`"resolve"` launches `dep-conflict-resolver`). |

---

## `reviewResponse`

| Field | Type | Default | Description |
|---|---|---|---|
| `autoReplyOnResolved` | `boolean` | `false` | Automatically post a reply comment when a review thread is resolved. |

---

## `lore`

Optional Lore knowledge-base integration. When enabled, CADRE builds a Lore index once per issue and writes a worktree MCP config so agents can query the pre-built index.

| Field | Type | Default | Description |
|---|---|---|---|
| `enabled` | `boolean` | `false` | Enable the Lore knowledge-base integration. |
| `command` | `string` | `"lore"` | Lore CLI command. |
| `indexArgs` | `string[]` | `[]` | Extra arguments appended to `lore index --root <worktree> --db <db>`. |
| `serveArgs` | `string[]` | `["mcp"]` | Arguments for the Lore MCP server command. |
| `indexTimeout` | `number` (min `1000`) | `120000` | Timeout in milliseconds for the index build step. |

---

## Minimal example

```json
{
  "projectName": "my-app",
  "platform": "github",
  "repository": "myorg/my-app",
  "repoPath": ".",
  "issues": { "ids": [12, 15] },
  "commands": {
    "build": "npm run build",
    "test": "npm test"
  }
}
```

## Full example

See [`cadre.config.json`](../cadre.config.json) in the repository root for a complete working example.
