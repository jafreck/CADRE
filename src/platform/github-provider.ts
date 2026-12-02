import type {
  PlatformProvider,
  IssueDetail,
  IssueComment,
  PullRequestInfo,
  CreatePullRequestParams,
  ListPullRequestsParams,
  ListIssuesParams,
  ReviewThread,
  PRComment,
  PRReview,
  PullRequestMergeMethod,
} from './provider.js';
import { Logger } from '@cadre-dev/framework/core';
import { Octokit } from '@octokit/rest';

const MERGE_POLL_INTERVAL_MS = 15_000;
const MERGE_POLL_TIMEOUT_MS = 30 * 60_000;
const KNOWN_MERGEABLE_STATES = new Set(['clean', 'dirty', 'behind', 'blocked', 'unstable']);

function extractStatusCode(err: unknown): number | undefined {
  if (err && typeof err === 'object') {
    const value = err as { status?: unknown; response?: { status?: unknown } };
    if (typeof value.status === 'number') return value.status;
    if (typeof value.response?.status === 'number') return value.response.status;
  }
  return undefined;
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function isPullRequestIssue(item: { pull_request?: unknown }): boolean {
  return item.pull_request !== undefined;
}

/**
 * GitHub implementation of PlatformProvider backed directly by Octokit.
 */
export class GitHubProvider implements PlatformProvider {
  readonly name = 'GitHub';

  private client: Octokit | null = null;
  private readonly owner: string;
  private readonly repo: string;

  constructor(
    private readonly repository: string,
    private readonly logger: Logger,
    private readonly octokit?: Octokit,
  ) {
    const [owner, repo] = repository.split('/');
    this.owner = owner;
    this.repo = repo;
  }

  // ── Lifecycle ──

  async connect(): Promise<void> {
    this.client = this.octokit ?? new Octokit({ auth: process.env.GITHUB_TOKEN });
  }

  async disconnect(): Promise<void> {
    this.client = null;
  }

  async checkAuth(): Promise<boolean> {
    const oct = this.getClient();
    try {
      await oct.rest.users.getAuthenticated();
      return true;
    } catch {
      return false;
    }
  }

  // ── Issues ──

  async getIssue(issueNumber: number): Promise<IssueDetail> {
    const oct = this.getClient();
    const { data: issue } = await oct.rest.issues.get({
      owner: this.owner,
      repo: this.repo,
      issue_number: issueNumber,
    });

    let comments: IssueComment[] = [];
    try {
      const { data: rawComments } = await oct.rest.issues.listComments({
        owner: this.owner,
        repo: this.repo,
        issue_number: issueNumber,
      });
      comments = rawComments.map((c) => ({
        author: c.user?.login ?? 'unknown',
        body: c.body ?? '',
        createdAt: c.created_at ?? '',
      }));
    } catch {
      this.logger.debug(`Could not fetch comments for issue #${issueNumber}`);
    }

    const labels = (issue.labels ?? []).map((label) =>
      typeof label === 'string' ? label : (label.name ?? ''),
    );
    const assignees = (issue.assignees ?? []).map((a) => a.login);

    return {
      number: issue.number,
      title: issue.title ?? '',
      body: issue.body ?? '',
      labels,
      assignees,
      milestone: issue.milestone?.title,
      comments,
      state: issue.state === 'closed' ? 'closed' : 'open',
      createdAt: issue.created_at ?? '',
      updatedAt: issue.updated_at ?? '',
      linkedPRs: [],
    };
  }

  async listIssues(filters: ListIssuesParams): Promise<IssueDetail[]> {
    const rawIssues = await this.listRawIssues(filters);
    const issues: IssueDetail[] = [];

    for (const raw of rawIssues) {
      if (isPullRequestIssue(raw)) {
        continue;
      }
      try {
        const detail = await this.getIssue(raw.number);
        issues.push(detail);
      } catch (err) {
        this.logger.warn(`Failed to fetch details for issue #${raw.number}: ${err}`, {
          workItemId: String(raw.number),
        });
      }
    }

    return issues;
  }

  async addIssueComment(issueNumber: number, body: string): Promise<void> {
    await this.getClient().rest.issues.createComment({
      owner: this.owner,
      repo: this.repo,
      issue_number: issueNumber,
      body,
    });
  }

  // ── Pull Requests ──

  async createPullRequest(params: CreatePullRequestParams): Promise<PullRequestInfo> {
    const oct = this.getClient();
    const { data: pr } = await oct.rest.pulls.create({
      owner: this.owner,
      repo: this.repo,
      title: params.title,
      body: params.body,
      head: params.head,
      base: params.base,
      draft: params.draft ?? false,
    });

    const prNumber = pr.number;

    // Add labels via the Issues API (PRs are a type of issue in GitHub).
    if (params.labels && params.labels.length > 0) {
      try {
        await oct.rest.issues.addLabels({
          owner: this.owner,
          repo: this.repo,
          issue_number: prNumber,
          labels: params.labels,
        });
      } catch (err) {
        this.logger.warn(`Failed to set labels on PR #${prNumber}: ${err}`);
      }
    }

    // Request reviewers via the PR review requests endpoint.
    if (params.reviewers && params.reviewers.length > 0) {
      try {
        await oct.rest.pulls.requestReviewers({
          owner: this.owner,
          repo: this.repo,
          pull_number: prNumber,
          reviewers: params.reviewers,
        });
      } catch (err) {
        this.logger.warn(`Failed to set reviewers on PR #${prNumber}: ${err}`);
      }
    }

    return {
      number: pr.number,
      url: pr.html_url || pr.url || '',
      title: pr.title || params.title,
      headBranch: params.head,
      baseBranch: params.base,
      state: 'open',
    };
  }

  async getPullRequest(prNumber: number): Promise<PullRequestInfo> {
    const { data: pr } = await this.getClient().rest.pulls.get({
      owner: this.owner,
      repo: this.repo,
      pull_number: prNumber,
    });
    const merged = Boolean(pr.merged || pr.merged_at);
    const rawMergeableState = pr.mergeable_state ?? '';
    const mergeableState = (KNOWN_MERGEABLE_STATES.has(rawMergeableState)
      ? rawMergeableState
      : 'unknown') as PullRequestInfo['mergeableState'];

    return {
      number: pr.number,
      url: pr.html_url || pr.url || '',
      title: pr.title ?? '',
      headBranch: pr.head?.ref ?? '',
      baseBranch: pr.base?.ref ?? '',
      state: merged ? 'merged' : pr.state === 'closed' ? 'closed' : 'open',
      mergeableState,
    };
  }

  async updatePullRequest(
    prNumber: number,
    updates: { title?: string; body?: string },
  ): Promise<void> {
    await this.getClient().rest.pulls.update({
      owner: this.owner,
      repo: this.repo,
      pull_number: prNumber,
      ...updates,
    });
  }

  async listPullRequests(filters?: ListPullRequestsParams): Promise<PullRequestInfo[]> {
    const oct = this.getClient();
    const params: Parameters<typeof oct.rest.pulls.list>[0] = {
      owner: this.owner,
      repo: this.repo,
    };

    if (filters?.head) {
      params.head = `${this.owner}:${filters.head}`;
    }
    if (filters?.base) {
      params.base = filters.base;
    }
    if (filters?.state) {
      params.state = filters.state as 'open' | 'closed' | 'all';
    }

    const { data } = await oct.rest.pulls.list(params);
    return data.map((pr) => {
      const merged = Boolean(pr.merged_at);
      const prState: PullRequestInfo['state'] = merged
        ? 'merged'
        : pr.state === 'closed'
          ? 'closed'
          : 'open';
      return {
        number: pr.number,
        url: pr.html_url || pr.url || '',
        title: pr.title ?? '',
        headBranch: pr.head?.ref ?? '',
        baseBranch: pr.base?.ref ?? '',
        state: prState,
      };
    });
  }

  async findOpenPR(issueNumber: number, branch: string): Promise<PullRequestInfo | null> {
    const prs = await this.listPullRequests({ head: branch, state: 'open' });
    return prs.find((pr) => pr.headBranch === branch) ?? null;
  }

  async mergePullRequest(
    prNumber: number,
    _baseBranch: string,
    mergeMethod: PullRequestMergeMethod = 'merge',
  ): Promise<void> {
    const oct = this.client ?? this.octokit ?? new Octokit({ auth: process.env.GITHUB_TOKEN });
    try {
      await oct.rest.pulls.merge({
        owner: this.owner,
        repo: this.repo,
        pull_number: prNumber,
        merge_method: mergeMethod,
      });
      return;
    } catch (err) {
      const status = extractStatusCode(err);
      const canRetry = status === 405 || status === 409 || status === 422;
      if (!canRetry || !this.supportsMergeMonitoring(oct)) {
        throw err;
      }

      this.logger.info(`PR #${prNumber} is not mergeable yet; waiting for checks and branch freshness`, {
        data: { prNumber, status },
      });
    }

    await this.waitForMergeReadiness(oct, prNumber);

    await oct.rest.pulls.merge({
      owner: this.owner,
      repo: this.repo,
      pull_number: prNumber,
      merge_method: mergeMethod,
    });
  }

  async updatePullRequestBranch(prNumber: number): Promise<boolean> {
    const oct = this.client ?? this.octokit ?? new Octokit({ auth: process.env.GITHUB_TOKEN });
    try {
      await oct.rest.pulls.updateBranch({
        owner: this.owner,
        repo: this.repo,
        pull_number: prNumber,
      });
      this.logger.info(`Queued server-side branch update for PR #${prNumber}`);
      return true;
    } catch (err) {
      this.logger.warn(`Could not update PR #${prNumber} branch from base: ${String(err)}`);
      return false;
    }
  }

  // ── Labels ──

  async ensureLabel(labelName: string, color = 'ededed'): Promise<void> {
    const oct = this.getClient();
    try {
      await oct.rest.issues.createLabel({
        owner: this.owner,
        repo: this.repo,
        name: labelName,
        color,
      });
    } catch (err) {
      const message = String(err);
      // GitHub returns 422 when the label already exists — safe to ignore
      if (!message.includes('422') && !message.toLowerCase().includes('already exists')) {
        this.logger.warn(`Failed to create label "${labelName}": ${err}`);
      }
    }
  }

  async applyLabels(prNumber: number, labels: string[]): Promise<void> {
    const oct = this.getClient();
    if (labels.length === 0) return;
    try {
      await oct.rest.issues.addLabels({
        owner: this.owner,
        repo: this.repo,
        issue_number: prNumber,
        labels,
      });
    } catch (err) {
      this.logger.warn(`Failed to apply labels to PR #${prNumber}: ${err}`);
    }
  }

  // ── Issue Linking ──

  issueLinkSuffix(issueNumber: number): string {
    return `Closes #${issueNumber}`;
  }

  async listPRReviewComments(prNumber: number): Promise<ReviewThread[]> {
    const { data } = await this.getClient().rest.pulls.listReviewComments({
      owner: this.owner,
      repo: this.repo,
      pull_number: prNumber,
    });

    type RawComment = (typeof data)[number];
    const threadComments = new Map<number, RawComment[]>();
    const rootComments: RawComment[] = [];

    for (const comment of data) {
      if (!comment.in_reply_to_id) {
        rootComments.push(comment);
        const existing = threadComments.get(comment.id);
        if (existing) {
          existing.unshift(comment);
        } else {
          threadComments.set(comment.id, [comment]);
        }
      } else {
        const existing = threadComments.get(comment.in_reply_to_id);
        if (existing) {
          existing.push(comment);
        } else {
          threadComments.set(comment.in_reply_to_id, [comment]);
        }
      }
    }

    return rootComments.map((root) => ({
      id: String(root.id),
      prNumber,
      isResolved: false,
      isOutdated: false,
      comments: (threadComments.get(root.id) ?? [root]).map((c) => ({
        id: String(c.id),
        author: c.user?.login ?? 'unknown',
        body: c.body ?? '',
        createdAt: c.created_at ?? '',
        path: c.path ?? '',
        line: c.line ?? c.original_line ?? undefined,
      })),
    }));
  }

  async listPRComments(prNumber: number): Promise<PRComment[]> {
    const { data } = await this.getClient().rest.issues.listComments({
      owner: this.owner,
      repo: this.repo,
      issue_number: prNumber,
    });

    return data.map((c) => {
      const login = c.user?.login ?? 'unknown';
      const isBot = login.includes('[bot]') || c.user?.type?.toLowerCase() === 'bot';
      return {
        id: String(c.id),
        author: login,
        isBot,
        body: c.body ?? '',
        createdAt: c.created_at ?? '',
        url: c.html_url || c.url || '',
      };
    });
  }

  async listPRReviews(prNumber: number): Promise<PRReview[]> {
    const { data } = await this.getClient().rest.pulls.listReviews({
      owner: this.owner,
      repo: this.repo,
      pull_number: prNumber,
    });

    return data.map((r) => {
      const login = r.user?.login ?? 'unknown';
      const isBot = login.includes('[bot]') || r.user?.type?.toLowerCase() === 'bot';
      return {
        id: String(r.id),
        author: login,
        isBot,
        body: r.body ?? '',
        state: r.state ?? '',
        submittedAt: r.submitted_at ?? '',
      };
    });
  }

  // ── Helpers ──

  private async listRawIssues(filters: ListIssuesParams): Promise<Array<{ number: number; pull_request?: unknown }>> {
    const oct = this.getClient();
    if (filters.milestone || filters.assignee) {
      return this.searchIssuesWithFilters(oct, filters);
    }

    const params: Parameters<typeof oct.rest.issues.listForRepo>[0] = {
      owner: this.owner,
      repo: this.repo,
    };

    if (filters.state) {
      params.state = filters.state as 'open' | 'closed' | 'all';
    }
    if (filters.labels && filters.labels.length > 0) {
      params.labels = filters.labels.join(',');
    }
    if (filters.limit) {
      params.per_page = Math.min(filters.limit, 100);
      const results: Array<{ number: number; pull_request?: unknown }> = [];
      for await (const response of oct.paginate.iterator(
        oct.rest.issues.listForRepo,
        params,
      )) {
        results.push(...response.data);
        if (results.length >= filters.limit) break;
      }
      return results.filter((item) => !isPullRequestIssue(item)).slice(0, filters.limit);
    }

    const issues = await oct.paginate(oct.rest.issues.listForRepo, params);
    return issues.filter((item) => !isPullRequestIssue(item));
  }

  private async searchIssuesWithFilters(
    oct: Octokit,
    filters: ListIssuesParams,
  ): Promise<Array<{ number: number; pull_request?: unknown }>> {
    const queryParts = [`repo:${this.repository}`, 'is:issue'];

    if (filters.state && filters.state !== 'all') {
      queryParts.push(`is:${filters.state}`);
    }
    if (filters.labels) {
      for (const label of filters.labels) {
        queryParts.push(`label:"${label}"`);
      }
    }
    if (filters.milestone) {
      queryParts.push(`milestone:"${filters.milestone}"`);
    }
    if (filters.assignee) {
      queryParts.push(`assignee:${filters.assignee}`);
    }

    const limit = filters.limit ?? 30;
    const results: Array<{ number: number; pull_request?: unknown }> = [];
    for await (const response of oct.paginate.iterator(
      oct.rest.search.issuesAndPullRequests,
      {
        q: queryParts.join(' '),
        per_page: Math.min(limit, 100),
      },
    )) {
      results.push(...response.data);
      if (results.length >= limit) break;
    }

    return results.filter((item) => !isPullRequestIssue(item)).slice(0, limit);
  }

  private supportsMergeMonitoring(oct: Octokit): boolean {
    const rest = (oct as unknown as { rest?: Record<string, unknown> }).rest;
    if (!rest) return false;
    const pulls = rest.pulls as Record<string, unknown> | undefined;
    const repos = rest.repos as Record<string, unknown> | undefined;
    const checks = rest.checks as Record<string, unknown> | undefined;
    return (
      typeof pulls?.get === 'function'
      && typeof pulls?.updateBranch === 'function'
      && typeof repos?.getCombinedStatusForRef === 'function'
      && typeof checks?.listForRef === 'function'
    );
  }

  private async waitForMergeReadiness(oct: Octokit, prNumber: number): Promise<void> {
    const deadline = Date.now() + MERGE_POLL_TIMEOUT_MS;
    let pollCount = 0;

    while (Date.now() < deadline) {
      pollCount++;
      const { data: pr } = await oct.rest.pulls.get({
        owner: this.owner,
        repo: this.repo,
        pull_number: prNumber,
      });

      if (pr.merged) return;
      if (pr.state === 'closed') {
        throw new Error(`PR #${prNumber} closed before auto-complete could finish`);
      }

      const headSha = pr.head?.sha;
      if (!headSha) {
        throw new Error(`PR #${prNumber} has no head SHA; cannot monitor checks`);
      }

      const mergeableState = pr.mergeable_state;
      if (mergeableState === 'behind') {
        try {
          await oct.rest.pulls.updateBranch({
            owner: this.owner,
            repo: this.repo,
            pull_number: prNumber,
          });
          this.logger.info(`Queued base-branch update for PR #${prNumber}`);
        } catch (err) {
          this.logger.warn(`Could not update PR #${prNumber} branch from base: ${String(err)}`);
        }
      }
      if (mergeableState === 'dirty') {
        throw new Error(`PR #${prNumber} has merge conflicts (mergeable_state=dirty)`);
      }
      if (mergeableState === 'blocked' && pr.mergeable === false) {
        throw new Error(`PR #${prNumber} is blocked (mergeable_state=blocked)`);
      }

      const checks = await this.getCheckHealth(oct, headSha);
      if (checks.failed.length > 0) {
        throw new Error(`PR #${prNumber} checks failed: ${checks.failed.join(', ')}`);
      }

      const isMergeable = pr.mergeable === true;
      if (!checks.pending && isMergeable) {
        return;
      }

      // Log every 4th poll (~60s) to provide visibility without flooding
      if (pollCount % 4 === 0) {
        this.logger.info(
          `PR #${prNumber} not ready yet (poll ${pollCount}): mergeable=${pr.mergeable}, mergeableState=${mergeableState}, checksPending=${checks.pending}`,
        );
      }

      await sleep(MERGE_POLL_INTERVAL_MS);
    }

    throw new Error(`Timed out waiting for PR #${prNumber} checks/mergeability`);
  }

  private async getCheckHealth(
    oct: Octokit,
    headSha: string,
  ): Promise<{ pending: boolean; failed: string[] }> {
    const failed: string[] = [];
    let pending = false;

    const combined = await oct.rest.repos.getCombinedStatusForRef({
      owner: this.owner,
      repo: this.repo,
      ref: headSha,
    });

    // GitHub returns state='pending' when there are zero commit statuses.
    // Only treat it as pending if there are actual statuses in pending state;
    // repos that use only check runs (GitHub Actions) have no commit statuses.
    const statuses = combined.data.statuses ?? [];
    if (combined.data.state === 'pending' && statuses.length > 0) {
      const hasPendingStatus = statuses.some(
        (s: { state: string }) => s.state === 'pending',
      );
      if (hasPendingStatus) pending = true;
    }
    if (combined.data.state === 'failure' || combined.data.state === 'error') {
      for (const status of statuses) {
        if (status.state === 'failure' || status.state === 'error') {
          failed.push(status.context || 'commit-status');
        }
      }
      if (failed.length === 0) failed.push('commit-status');
    }

    const checkRunsResult = await oct.rest.checks.listForRef({
      owner: this.owner,
      repo: this.repo,
      ref: headSha,
      per_page: 100,
    });

    for (const run of checkRunsResult.data.check_runs) {
      if (run.status !== 'completed') {
        pending = true;
        continue;
      }
      const conclusion = String(run.conclusion ?? 'neutral');
      if (
        conclusion === 'failure'
        || conclusion === 'timed_out'
        || conclusion === 'cancelled'
        || conclusion === 'action_required'
        || conclusion === 'startup_failure'
      ) {
        failed.push(run.name);
      }
    }

    return { pending, failed };
  }

  private getClient(): Octokit {
    if (!this.client) {
      throw new Error('GitHubProvider not connected — call connect() first');
    }
    return this.client;
  }
}
