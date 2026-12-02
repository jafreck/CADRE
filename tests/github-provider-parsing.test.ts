import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { Octokit } from '@octokit/rest';
import { GitHubProvider } from '../src/platform/github-provider.js';

const mockLogger = {
  info: vi.fn(),
  warn: vi.fn(),
  error: vi.fn(),
  debug: vi.fn(),
  child: vi.fn().mockReturnThis(),
} as any;

function createMockOctokit() {
  return {
    rest: {
      issues: {
        get: vi.fn(),
        listComments: vi.fn(),
        createComment: vi.fn(),
        createLabel: vi.fn(),
        addLabels: vi.fn(),
        listForRepo: vi.fn(),
      },
      pulls: {
        create: vi.fn(),
        get: vi.fn(),
        update: vi.fn(),
        list: vi.fn(),
        listReviewComments: vi.fn(),
        listReviews: vi.fn(),
        requestReviewers: vi.fn(),
      },
      users: {
        getAuthenticated: vi.fn(),
      },
      search: {
        issuesAndPullRequests: vi.fn(),
      },
    },
    paginate: Object.assign(vi.fn(), { iterator: vi.fn() }),
  };
}

let octokit: ReturnType<typeof createMockOctokit>;

async function makeProvider(): Promise<GitHubProvider> {
  octokit = createMockOctokit();
  const provider = new GitHubProvider('owner/repo', mockLogger, octokit as unknown as Octokit);
  await provider.connect();
  return provider;
}

describe('GitHubProvider – issue mapping', () => {
  let provider: GitHubProvider;

  beforeEach(async () => {
    vi.clearAllMocks();
    provider = await makeProvider();
  });

  it('should parse a fully-populated issue', async () => {
    octokit.rest.issues.get.mockResolvedValue({
      data: {
        number: 42,
        title: 'Fix bug',
        body: 'Description here',
        state: 'open',
        created_at: '2024-01-01T00:00:00Z',
        updated_at: '2024-01-02T00:00:00Z',
        labels: [{ name: 'bug' }, 'priority'],
        assignees: [{ login: 'alice' }],
        milestone: { title: 'v1.0' },
      },
    });
    octokit.rest.issues.listComments.mockResolvedValue({
      data: [
        { user: { login: 'bob' }, body: 'Comment text', created_at: '2024-01-03T00:00:00Z' },
      ],
    });

    const issue = await provider.getIssue(42);

    expect(issue.number).toBe(42);
    expect(issue.title).toBe('Fix bug');
    expect(issue.body).toBe('Description here');
    expect(issue.state).toBe('open');
    expect(issue.labels).toEqual(['bug', 'priority']);
    expect(issue.assignees).toEqual(['alice']);
    expect(issue.milestone).toBe('v1.0');
    expect(issue.comments).toHaveLength(1);
    expect(issue.comments[0].author).toBe('bob');
    expect(issue.comments[0].body).toBe('Comment text');
    expect(issue.createdAt).toBe('2024-01-01T00:00:00Z');
    expect(issue.updatedAt).toBe('2024-01-02T00:00:00Z');
  });

  it('should fall back to empty string when optional fields are null/undefined', async () => {
    octokit.rest.issues.get.mockResolvedValue({
      data: { number: 1, title: '', body: null, state: 'open', labels: [], assignees: null, milestone: null },
    });
    octokit.rest.issues.listComments.mockResolvedValue({ data: [] });

    const issue = await provider.getIssue(1);

    expect(issue.title).toBe('');
    expect(issue.body).toBe('');
    expect(issue.labels).toEqual([]);
    expect(issue.assignees).toEqual([]);
    expect(issue.milestone).toBeUndefined();
    expect(issue.comments).toEqual([]);
  });

  it('should parse state "closed" correctly', async () => {
    octokit.rest.issues.get.mockResolvedValue({ data: { number: 7, state: 'closed' } });
    octokit.rest.issues.listComments.mockResolvedValue({ data: [] });

    const issue = await provider.getIssue(7);

    expect(issue.state).toBe('closed');
  });

  it('should use "unknown" as comment author fallback when user is null', async () => {
    octokit.rest.issues.get.mockResolvedValue({ data: { number: 12, state: 'open' } });
    octokit.rest.issues.listComments.mockResolvedValue({
      data: [{ user: null, body: 'hello', created_at: '' }],
    });

    const issue = await provider.getIssue(12);

    expect(issue.comments[0].author).toBe('unknown');
  });
});

describe('GitHubProvider – createPullRequest', () => {
  let provider: GitHubProvider;

  beforeEach(async () => {
    vi.clearAllMocks();
    provider = await makeProvider();
  });

  it('should parse a full createPullRequest response', async () => {
    octokit.rest.pulls.create.mockResolvedValue({
      data: {
        number: 55,
        html_url: 'https://github.com/owner/repo/pull/55',
        title: 'My PR',
      },
    });

    const pr = await provider.createPullRequest({
      title: 'My PR',
      body: 'body',
      head: 'feature-branch',
      base: 'main',
    });

    expect(pr.number).toBe(55);
    expect(pr.url).toBe('https://github.com/owner/repo/pull/55');
    expect(pr.title).toBe('My PR');
    expect(pr.headBranch).toBe('feature-branch');
    expect(pr.baseBranch).toBe('main');
  });

  it('should fall back to params.title when response title is absent', async () => {
    octokit.rest.pulls.create.mockResolvedValue({
      data: {
        number: 56,
        html_url: 'https://github.com/owner/repo/pull/56',
      },
    });

    const pr = await provider.createPullRequest({
      title: 'Fallback Title',
      body: 'body',
      head: 'branch',
      base: 'main',
    });

    expect(pr.title).toBe('Fallback Title');
  });

  it('should fall back to url when html_url is absent', async () => {
    octokit.rest.pulls.create.mockResolvedValue({
      data: {
        number: 57,
        url: 'https://api.github.com/repos/owner/repo/pulls/57',
      },
    });

    const pr = await provider.createPullRequest({
      title: 'PR',
      body: '',
      head: 'branch',
      base: 'main',
    });

    expect(pr.url).toBe('https://api.github.com/repos/owner/repo/pulls/57');
  });

  it('should apply labels and request reviewers after PR creation', async () => {
    octokit.rest.pulls.create.mockResolvedValue({
      data: {
        number: 60,
        html_url: 'https://github.com/owner/repo/pull/60',
        title: 'PR with labels',
      },
    });
    octokit.rest.issues.addLabels.mockResolvedValue({ data: [] });
    octokit.rest.pulls.requestReviewers.mockResolvedValue({ data: {} });

    await provider.createPullRequest({
      title: 'PR with labels',
      body: 'body',
      head: 'branch',
      base: 'main',
      labels: ['bug', 'enhancement'],
      reviewers: ['alice', 'bob'],
    });

    expect(octokit.rest.issues.addLabels).toHaveBeenCalledWith({
      owner: 'owner',
      repo: 'repo',
      issue_number: 60,
      labels: ['bug', 'enhancement'],
    });
    expect(octokit.rest.pulls.requestReviewers).toHaveBeenCalledWith({
      owner: 'owner',
      repo: 'repo',
      pull_number: 60,
      reviewers: ['alice', 'bob'],
    });
  });
});

describe('GitHubProvider – getPullRequest', () => {
  let provider: GitHubProvider;

  beforeEach(async () => {
    vi.clearAllMocks();
    provider = await makeProvider();
  });

  it('should parse a full getPullRequest response', async () => {
    octokit.rest.pulls.get.mockResolvedValue({
      data: {
        number: 88,
        html_url: 'https://github.com/owner/repo/pull/88',
        title: 'Great PR',
        head: { ref: 'feature/cool' },
        base: { ref: 'main' },
        state: 'open',
        merged: false,
        mergeable_state: 'clean',
      },
    });

    const pr = await provider.getPullRequest(88);

    expect(pr.number).toBe(88);
    expect(pr.url).toBe('https://github.com/owner/repo/pull/88');
    expect(pr.title).toBe('Great PR');
    expect(pr.headBranch).toBe('feature/cool');
    expect(pr.baseBranch).toBe('main');
    expect(pr.mergeableState).toBe('clean');
  });

  it('should default branch refs to empty string and mergeableState to unknown when absent', async () => {
    octokit.rest.pulls.get.mockResolvedValue({
      data: {
        number: 89,
        title: 'PR no refs',
        state: 'open',
      },
    });

    const pr = await provider.getPullRequest(89);

    expect(pr.headBranch).toBe('');
    expect(pr.baseBranch).toBe('');
    expect(pr.mergeableState).toBe('unknown');
  });
});

describe('GitHubProvider – listPRReviewComments', () => {
  let provider: GitHubProvider;

  beforeEach(async () => {
    vi.clearAllMocks();
    provider = await makeProvider();
  });

  it('should return [] when Octokit returns empty array', async () => {
    octokit.rest.pulls.listReviewComments.mockResolvedValue({ data: [] });

    const threads = await provider.listPRReviewComments(1);

    expect(threads).toEqual([]);
  });

  it('should group root comments and replies into review threads', async () => {
    octokit.rest.pulls.listReviewComments.mockResolvedValue({
      data: [
        {
          id: 101,
          in_reply_to_id: undefined,
          user: { login: 'alice' },
          body: 'Please fix this.',
          created_at: '2024-03-01T10:00:00Z',
          path: 'src/foo.ts',
          line: 42,
          original_line: 42,
        },
        {
          id: 102,
          in_reply_to_id: 101,
          user: { login: 'bob' },
          body: 'Done!',
          created_at: '2024-03-01T11:00:00Z',
          path: 'src/foo.ts',
          line: 42,
          original_line: 42,
        },
        {
          id: 201,
          in_reply_to_id: undefined,
          user: null,
          body: 'Another comment',
          created_at: '2024-03-01T12:00:00Z',
          path: 'src/bar.ts',
          line: null,
          original_line: null,
        },
      ],
    });

    const threads = await provider.listPRReviewComments(10);

    expect(threads).toHaveLength(2);
    expect(threads[0].id).toBe('101');
    expect(threads[0].prNumber).toBe(10);
    expect(threads[0].comments).toHaveLength(2);
    expect(threads[0].comments[0].author).toBe('alice');
    expect(threads[0].comments[0].line).toBe(42);
    expect(threads[0].comments[1].author).toBe('bob');
    expect(threads[1].comments[0].author).toBe('unknown');
    expect(threads[1].comments[0].line).toBeUndefined();
  });
});

describe('GitHubProvider – listPullRequests and findOpenPR', () => {
  let provider: GitHubProvider;

  beforeEach(async () => {
    vi.clearAllMocks();
    provider = await makeProvider();
  });

  it('should parse a list of pull requests', async () => {
    octokit.rest.pulls.list.mockResolvedValue({
      data: [
        {
          number: 10,
          html_url: 'https://github.com/owner/repo/pull/10',
          title: 'PR 10',
          state: 'open',
          head: { ref: 'branch-a' },
          base: { ref: 'main' },
          merged_at: null,
        },
        {
          number: 11,
          html_url: 'https://github.com/owner/repo/pull/11',
          title: 'PR 11',
          state: 'closed',
          head: { ref: 'branch-b' },
          base: { ref: 'main' },
          merged_at: '2024-01-01T00:00:00Z',
        },
      ],
    });

    const prs = await provider.listPullRequests();

    expect(prs).toHaveLength(2);
    expect(prs[0].number).toBe(10);
    expect(prs[0].headBranch).toBe('branch-a');
    expect(prs[0].state).toBe('open');
    expect(prs[1].number).toBe(11);
    expect(prs[1].state).toBe('merged');
  });

  it('should return matching open PR in findOpenPR or null when none matches', async () => {
    octokit.rest.pulls.list.mockResolvedValue({
      data: [
        {
          number: 42,
          html_url: 'https://github.com/owner/repo/pull/42',
          title: 'Fix issue 7',
          state: 'open',
          head: { ref: 'cadre/issue-7-fix-bug' },
          base: { ref: 'main' },
        },
      ],
    });

    const found = await provider.findOpenPR(7, 'cadre/issue-7-fix-bug');
    expect(found?.number).toBe(42);
    expect(octokit.rest.pulls.list).toHaveBeenCalledWith(
      expect.objectContaining({ head: 'owner:cadre/issue-7-fix-bug', state: 'open' }),
    );

    const notFound = await provider.findOpenPR(5, 'cadre/issue-5-other');
    expect(notFound).toBeNull();
  });
});

describe('GitHubProvider – listIssues', () => {
  let provider: GitHubProvider;

  beforeEach(async () => {
    vi.clearAllMocks();
    provider = await makeProvider();
  });

  it('should skip issues that fail to fetch and log a warning', async () => {
    octokit.paginate.mockResolvedValue([{ number: 10 }, { number: 11 }]);
    octokit.rest.issues.get
      .mockRejectedValueOnce(new Error('Not found'))
      .mockResolvedValueOnce({ data: { number: 11, title: 'Good', state: 'open' } });
    octokit.rest.issues.listComments.mockResolvedValue({ data: [] });

    const issues = await provider.listIssues({});

    expect(issues).toHaveLength(1);
    expect(issues[0].number).toBe(11);
    expect(mockLogger.warn).toHaveBeenCalledWith(
      expect.stringContaining('#10'),
      expect.any(Object),
    );
  });

  it('should ignore pull_request items returned by paginate', async () => {
    octokit.paginate.mockResolvedValue([
      { number: 1 },
      { number: 999, pull_request: { url: 'https://api.github.com/pulls/999' } },
      { number: 2 },
    ]);
    octokit.rest.issues.get
      .mockResolvedValueOnce({ data: { number: 1, title: 'First', state: 'open' } })
      .mockResolvedValueOnce({ data: { number: 2, title: 'Second', state: 'open' } });
    octokit.rest.issues.listComments.mockResolvedValue({ data: [] });

    const issues = await provider.listIssues({});

    expect(issues.map((i) => i.number)).toEqual([1, 2]);
    expect(octokit.rest.issues.get).toHaveBeenCalledTimes(2);
  });
});

describe('GitHubProvider – listPRComments and listPRReviews', () => {
  let provider: GitHubProvider;

  beforeEach(async () => {
    vi.clearAllMocks();
    provider = await makeProvider();
  });

  it('should detect bot comments by login and user type', async () => {
    octokit.rest.issues.listComments.mockResolvedValue({
      data: [
        { id: 1, user: { login: 'alice', type: 'User' }, body: 'Looks good!', created_at: '2024-01-01', html_url: 'u1' },
        { id: 2, user: { login: 'github-actions[bot]' }, body: 'CI passed', created_at: '', html_url: '' },
        { id: 3, user: { login: 'some-bot', type: 'Bot' }, body: 'Auto', created_at: '', html_url: '' },
      ],
    });

    const comments = await provider.listPRComments(1);

    expect(comments.map((c) => c.isBot)).toEqual([false, true, true]);
  });

  it('should map PR reviews and detect bots', async () => {
    octokit.rest.pulls.listReviews.mockResolvedValue({
      data: [
        { id: 1, user: { login: 'alice', type: 'User' }, body: 'LGTM', state: 'APPROVED', submitted_at: '2024-01-05' },
        { id: 2, user: { login: 'coderabbitai[bot]' }, body: '', state: 'COMMENTED', submitted_at: '' },
      ],
    });

    const reviews = await provider.listPRReviews(1);

    expect(reviews).toHaveLength(2);
    expect(reviews[0].isBot).toBe(false);
    expect(reviews[0].state).toBe('APPROVED');
    expect(reviews[1].isBot).toBe(true);
  });
});

describe('GitHubProvider – lifecycle', () => {
  let provider: GitHubProvider;

  beforeEach(() => {
    vi.clearAllMocks();
    octokit = createMockOctokit();
    provider = new GitHubProvider('owner/repo', mockLogger, octokit as unknown as Octokit);
  });

  it('should throw when calling getIssue before connect()', async () => {
    await expect(provider.getIssue(1)).rejects.toThrow('not connected');
  });

  it('should throw when calling checkAuth before connect()', async () => {
    await expect(provider.checkAuth()).rejects.toThrow('not connected');
  });

  it('should not throw after connect()', async () => {
    await provider.connect();
    octokit.rest.issues.get.mockResolvedValue({ data: { number: 1, state: 'open' } });
    octokit.rest.issues.listComments.mockResolvedValue({ data: [] });
    await expect(provider.getIssue(1)).resolves.toBeDefined();
  });

  it('should throw after disconnect()', async () => {
    await provider.connect();
    await provider.disconnect();
    await expect(provider.getIssue(1)).rejects.toThrow('not connected');
  });

  it('checkAuth should return true when authenticated and false on error', async () => {
    await provider.connect();
    octokit.rest.users.getAuthenticated.mockResolvedValueOnce({ data: { login: 'user' } });
    expect(await provider.checkAuth()).toBe(true);

    octokit.rest.users.getAuthenticated.mockRejectedValueOnce(new Error('401'));
    expect(await provider.checkAuth()).toBe(false);
  });

  it('issueLinkSuffix should return correct closing suffix', () => {
    expect(provider.issueLinkSuffix(42)).toBe('Closes #42');
  });
});

// ──────────────────────────────────────────────────────────────────────────────
// mergePullRequest
// ──────────────────────────────────────────────────────────────────────────────

describe('GitHubProvider – mergePullRequest', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('should call octokit.rest.pulls.merge with the correct parameters', async () => {
    const mergeMock = vi.fn().mockResolvedValue({ data: { merged: true } });
    const mockOctokit = {
      rest: {
        pulls: { merge: mergeMock },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);
    await provider.connect();

    await provider.mergePullRequest(42, 'main');

    expect(mergeMock).toHaveBeenCalledWith({
      owner: 'owner',
      repo: 'repo',
      pull_number: 42,
      merge_method: 'merge',
    });
  });

  it('should ignore baseBranch parameter (uses Octokit merge defaults)', async () => {
    const mergeMock = vi.fn().mockResolvedValue({ data: { merged: true } });
    const mockOctokit = {
      rest: {
        pulls: { merge: mergeMock },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);
    await provider.connect();

    // baseBranch is intentionally unused — just verify no error is thrown
    await expect(provider.mergePullRequest(10, 'develop')).resolves.toBeUndefined();
    expect(mergeMock).toHaveBeenCalledTimes(1);
  });

  it('should propagate errors thrown by octokit merge', async () => {
    const mergeMock = vi.fn().mockRejectedValue(new Error('PR not mergeable'));
    const mockOctokit = {
      rest: {
        pulls: { merge: mergeMock },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);
    await provider.connect();

    await expect(provider.mergePullRequest(99, 'main')).rejects.toThrow('PR not mergeable');
  });

  it('should work without connecting first (uses injected octokit directly)', async () => {
    const mergeMock = vi.fn().mockResolvedValue({ data: { merged: true } });
    const mockOctokit = {
      rest: {
        pulls: { merge: mergeMock },
      },
    };

    // Not connected — mergePullRequest should still work with injected octokit
    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);

    await expect(provider.mergePullRequest(5, 'main')).resolves.toBeUndefined();
    expect(mergeMock).toHaveBeenCalled();
  });

  it('retries merge after retryable status when checks become mergeable', async () => {
    const mergeError = Object.assign(new Error('conflict'), { status: 409 });
    const mergeMock = vi
      .fn()
      .mockRejectedValueOnce(mergeError)
      .mockResolvedValueOnce({ data: { merged: true } });
    const getMock = vi.fn().mockResolvedValue({
      data: {
        merged: false,
        state: 'open',
        head: { sha: 'abc123' },
        mergeable: true,
        mergeable_state: 'clean',
      },
    });
    const updateBranchMock = vi.fn().mockResolvedValue({});
    const combinedStatusMock = vi.fn().mockResolvedValue({ data: { state: 'success', statuses: [] } });
    const listForRefMock = vi.fn().mockResolvedValue({
      data: { check_runs: [{ name: 'ci', status: 'completed', conclusion: 'success' }] },
    });

    const mockOctokit = {
      rest: {
        pulls: { merge: mergeMock, get: getMock, updateBranch: updateBranchMock },
        repos: { getCombinedStatusForRef: combinedStatusMock },
        checks: { listForRef: listForRefMock },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);

    await expect(provider.mergePullRequest(88, 'main', 'squash')).resolves.toBeUndefined();

    expect(mergeMock).toHaveBeenCalledTimes(2);
    expect(mergeMock).toHaveBeenLastCalledWith({
      owner: 'owner',
      repo: 'repo',
      pull_number: 88,
      merge_method: 'squash',
    });
    expect(getMock).toHaveBeenCalledTimes(1);
    expect(combinedStatusMock).toHaveBeenCalledTimes(1);
    expect(listForRefMock).toHaveBeenCalledTimes(1);
  });

  it('rethrows non-retryable merge errors', async () => {
    const mergeError = Object.assign(new Error('server exploded'), { status: 500 });
    const mergeMock = vi.fn().mockRejectedValue(mergeError);
    const mockOctokit = {
      rest: {
        pulls: { merge: mergeMock },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);

    await expect(provider.mergePullRequest(11, 'main')).rejects.toBe(mergeError);
  });

  it('rethrows retryable merge errors when monitoring APIs are unavailable', async () => {
    const mergeError = Object.assign(new Error('merge not ready'), { status: 409 });
    const mergeMock = vi.fn().mockRejectedValue(mergeError);
    const mockOctokit = {
      rest: {
        pulls: { merge: mergeMock },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);

    await expect(provider.mergePullRequest(12, 'main')).rejects.toBe(mergeError);
  });

  it('throws when PR closes while waiting for merge readiness', async () => {
    const mergeMock = vi.fn().mockRejectedValueOnce({ status: 422 });
    const getMock = vi.fn().mockResolvedValue({
      data: {
        merged: false,
        state: 'closed',
        head: { sha: 'def456' },
      },
    });
    const mockOctokit = {
      rest: {
        pulls: { merge: mergeMock, get: getMock, updateBranch: vi.fn() },
        repos: { getCombinedStatusForRef: vi.fn() },
        checks: { listForRef: vi.fn() },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);

    await expect(provider.mergePullRequest(13, 'main')).rejects.toThrow(
      'closed before auto-complete could finish',
    );
    expect(mergeMock).toHaveBeenCalledTimes(1);
  });

  it('throws when PR head SHA is missing during monitoring', async () => {
    const mergeMock = vi.fn().mockRejectedValueOnce({ status: 405 });
    const getMock = vi.fn().mockResolvedValue({
      data: {
        merged: false,
        state: 'open',
        head: {},
      },
    });
    const mockOctokit = {
      rest: {
        pulls: { merge: mergeMock, get: getMock, updateBranch: vi.fn() },
        repos: { getCombinedStatusForRef: vi.fn() },
        checks: { listForRef: vi.fn() },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);

    await expect(provider.mergePullRequest(14, 'main')).rejects.toThrow('has no head SHA');
    expect(mergeMock).toHaveBeenCalledTimes(1);
  });

  it('logs warning and continues when updateBranch fails for behind PRs', async () => {
    const mergeMock = vi
      .fn()
      .mockRejectedValueOnce({ response: { status: 409 } })
      .mockResolvedValueOnce({ data: { merged: true } });
    const getMock = vi.fn().mockResolvedValue({
      data: {
        merged: false,
        state: 'open',
        head: { sha: 'feedbeef' },
        mergeable: true,
        mergeable_state: 'behind',
      },
    });
    const updateBranchMock = vi.fn().mockRejectedValue(new Error('forbidden'));

    const mockOctokit = {
      rest: {
        pulls: { merge: mergeMock, get: getMock, updateBranch: updateBranchMock },
        repos: { getCombinedStatusForRef: vi.fn().mockResolvedValue({ data: { state: 'success', statuses: [] } }) },
        checks: {
          listForRef: vi
            .fn()
            .mockResolvedValue({ data: { check_runs: [{ name: 'ci', status: 'completed', conclusion: 'success' }] } }),
        },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);

    await expect(provider.mergePullRequest(15, 'main')).resolves.toBeUndefined();

    expect(updateBranchMock).toHaveBeenCalledTimes(1);
    expect(mockLogger.warn).toHaveBeenCalledWith(expect.stringContaining('Could not update PR #15 branch from base'));
    expect(mergeMock).toHaveBeenCalledTimes(2);
  });

  it('fails fast when mergeable_state is dirty', async () => {
    const mergeMock = vi.fn().mockRejectedValueOnce({ status: 409 });
    const mockOctokit = {
      rest: {
        pulls: {
          merge: mergeMock,
          get: vi.fn().mockResolvedValue({
            data: {
              merged: false,
              state: 'open',
              head: { sha: 'deadbeef' },
              mergeable: false,
              mergeable_state: 'dirty',
            },
          }),
          updateBranch: vi.fn(),
        },
        repos: { getCombinedStatusForRef: vi.fn() },
        checks: { listForRef: vi.fn() },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);

    await expect(provider.mergePullRequest(151, 'main')).rejects.toThrow('mergeable_state=dirty');
  });

  it('throws when combined commit statuses are failing with no named contexts', async () => {
    const mergeMock = vi.fn().mockRejectedValueOnce({ status: 409 });
    const mockOctokit = {
      rest: {
        pulls: {
          merge: mergeMock,
          get: vi.fn().mockResolvedValue({
            data: {
              merged: false,
              state: 'open',
              head: { sha: 'abc999' },
              mergeable: true,
              mergeable_state: 'clean',
            },
          }),
          updateBranch: vi.fn(),
        },
        repos: { getCombinedStatusForRef: vi.fn().mockResolvedValue({ data: { state: 'failure', statuses: [] } }) },
        checks: { listForRef: vi.fn().mockResolvedValue({ data: { check_runs: [] } }) },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);

    await expect(provider.mergePullRequest(16, 'main')).rejects.toThrow('checks failed: commit-status');
  });

  it('does not treat combined status pending as blocking when there are no actual commit statuses', async () => {
    // Repos using only GitHub Actions (check runs) have zero commit statuses,
    // causing getCombinedStatusForRef to return state='pending'.  This should
    // not block the merge when all check runs are passing.
    const mergeMock = vi.fn()
      .mockRejectedValueOnce({ status: 409 })
      .mockResolvedValueOnce({ data: { merged: true } });
    const getMock = vi.fn().mockResolvedValue({
      data: {
        merged: false,
        state: 'open',
        head: { sha: 'sha-no-statuses' },
        mergeable: true,
        mergeable_state: 'clean',
      },
    });
    const mockOctokit = {
      rest: {
        pulls: { merge: mergeMock, get: getMock, updateBranch: vi.fn() },
        repos: { getCombinedStatusForRef: vi.fn().mockResolvedValue({ data: { state: 'pending', statuses: [] } }) },
        checks: {
          listForRef: vi.fn().mockResolvedValue({
            data: { check_runs: [{ name: 'CI', status: 'completed', conclusion: 'success' }] },
          }),
        },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);

    // Should succeed — combined status 'pending' with empty statuses should not block
    await expect(provider.mergePullRequest(200, 'main')).resolves.toBeUndefined();
    expect(mergeMock).toHaveBeenCalledTimes(2);
  });

  it('throws when completed check runs finish with failing conclusions', async () => {
    const mergeMock = vi.fn().mockRejectedValueOnce({ status: 409 });
    const mockOctokit = {
      rest: {
        pulls: {
          merge: mergeMock,
          get: vi.fn().mockResolvedValue({
            data: {
              merged: false,
              state: 'open',
              head: { sha: 'bead1234' },
              mergeable: true,
              mergeable_state: 'clean',
            },
          }),
          updateBranch: vi.fn(),
        },
        repos: { getCombinedStatusForRef: vi.fn().mockResolvedValue({ data: { state: 'success', statuses: [] } }) },
        checks: {
          listForRef: vi.fn().mockResolvedValue({
            data: {
              check_runs: [{ name: 'integration', status: 'completed', conclusion: 'cancelled' }],
            },
          }),
        },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);

    await expect(provider.mergePullRequest(17, 'main')).rejects.toThrow('checks failed: integration');
  });

  it('throws timeout error when readiness polling deadline is exceeded', async () => {
    const dateNowSpy = vi
      .spyOn(Date, 'now')
      .mockReturnValueOnce(1)
      .mockReturnValue(2_000_000);

    const mergeMock = vi.fn().mockRejectedValueOnce({ status: 409 });
    const mockOctokit = {
      rest: {
        pulls: { merge: mergeMock, get: vi.fn(), updateBranch: vi.fn() },
        repos: { getCombinedStatusForRef: vi.fn() },
        checks: { listForRef: vi.fn() },
      },
    };

    const provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit as any);

    await expect(provider.mergePullRequest(18, 'main')).rejects.toThrow(
      'Timed out waiting for PR #18 checks/mergeability',
    );
    dateNowSpy.mockRestore();
  });
});
