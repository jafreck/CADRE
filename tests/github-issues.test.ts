import { describe, it, expect, vi, beforeEach } from 'vitest';
import { GitHubProvider } from '../src/platform/github-provider.js';
import type { Octokit } from '@octokit/rest';
import { Logger } from '@cadre-dev/framework/core';

describe('GitHubProvider (Octokit REST operations)', () => {
  let provider: GitHubProvider;
  let mockLogger: Logger;
  let mockOctokit: Octokit;

  beforeEach(async () => {
    mockLogger = {
      debug: vi.fn(),
      info: vi.fn(),
      warn: vi.fn(),
      error: vi.fn(),
    } as unknown as Logger;

    mockOctokit = {
      rest: {
        issues: {
          get: vi.fn(),
          listComments: vi.fn(),
          createComment: vi.fn(),
          update: vi.fn(),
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
    } as unknown as Octokit;

    provider = new GitHubProvider('owner/repo', mockLogger, mockOctokit);
    await provider.connect();
  });

  describe('getIssue', () => {
    it('should fetch issue details via Octokit', async () => {
      const issueData = {
        number: 42,
        title: 'Fix login',
        body: 'Description',
        labels: [{ name: 'bug' }],
        assignees: [{ login: 'dev1' }],
        state: 'open',
        created_at: '2024-01-01',
        updated_at: '2024-01-02',
      };
      vi.mocked(mockOctokit.rest.issues.get).mockResolvedValue({ data: issueData } as never);
      vi.mocked(mockOctokit.rest.issues.listComments).mockResolvedValue({ data: [] } as never);

      const issue = await provider.getIssue(42);
      expect(issue).toBeDefined();
      expect(issue.number).toBe(42);
      expect(issue.title).toBe('Fix login');
      expect(issue.labels).toEqual(['bug']);
      expect(issue.assignees).toEqual(['dev1']);
      expect(issue.createdAt).toBe('2024-01-01');
      expect(issue.updatedAt).toBe('2024-01-02');
      expect(mockOctokit.rest.issues.get).toHaveBeenCalledWith({
        owner: 'owner',
        repo: 'repo',
        issue_number: 42,
      });
    });

    it('should include comments from separate Octokit call', async () => {
      vi.mocked(mockOctokit.rest.issues.get).mockResolvedValue({ data: { number: 42, title: 'Fix login' } } as never);
      vi.mocked(mockOctokit.rest.issues.listComments).mockResolvedValue({
        data: [{ body: 'comment 1', user: { login: 'user1' }, created_at: '2024-01-01' }],
      } as never);

      const issue = await provider.getIssue(42);
      expect(issue.comments).toEqual([
        { author: 'user1', body: 'comment 1', createdAt: '2024-01-01' },
      ]);
    });

    it('should return issue with empty comments when listComments throws', async () => {
      vi.mocked(mockOctokit.rest.issues.get).mockResolvedValue({ data: { number: 42, title: 'Fix login' } } as never);
      vi.mocked(mockOctokit.rest.issues.listComments).mockRejectedValue(new Error('Network error'));

      const issue = await provider.getIssue(42);
      expect(issue.comments).toEqual([]);
      expect(mockLogger.debug).toHaveBeenCalledWith(expect.stringContaining('#42'));
    });
  });

  describe('listIssues', () => {
    it('should fetch issues with filters via Octokit paginate', async () => {
      vi.mocked(mockOctokit.paginate).mockResolvedValue([
        { number: 42, title: 'Issue 1', state: 'open' },
        { number: 57, title: 'Issue 2', state: 'open' },
      ] as never);
      vi.mocked(mockOctokit.rest.issues.get)
        .mockResolvedValueOnce({ data: { number: 42, title: 'Issue 1', state: 'open' } } as never)
        .mockResolvedValueOnce({ data: { number: 57, title: 'Issue 2', state: 'open' } } as never);
      vi.mocked(mockOctokit.rest.issues.listComments).mockResolvedValue({ data: [] } as never);

      const issues = await provider.listIssues({ labels: ['bug'], state: 'open' });
      expect(issues).toHaveLength(2);
      expect(mockOctokit.paginate).toHaveBeenCalledWith(
        mockOctokit.rest.issues.listForRepo,
        expect.objectContaining({
          owner: 'owner',
          repo: 'repo',
          state: 'open',
          labels: 'bug',
        }),
      );
    });

    it('should use search for milestone/assignee filtering', async () => {
      const mockData = [{ number: 42, title: 'Issue 1' }];
      (mockOctokit.paginate as unknown as { iterator: ReturnType<typeof vi.fn> }).iterator.mockReturnValue(
        (async function* () {
          yield { data: mockData };
        })(),
      );
      vi.mocked(mockOctokit.rest.issues.get).mockResolvedValueOnce({
        data: { number: 42, title: 'Issue 1', state: 'open' },
      } as never);
      vi.mocked(mockOctokit.rest.issues.listComments).mockResolvedValue({ data: [] } as never);

      const issues = await provider.listIssues({ milestone: 'v1.0', assignee: 'dev1' });
      expect(issues).toHaveLength(1);
      expect((mockOctokit.paginate as unknown as { iterator: ReturnType<typeof vi.fn> }).iterator).toHaveBeenCalledWith(
        mockOctokit.rest.search.issuesAndPullRequests,
        expect.objectContaining({
          q: expect.stringContaining('milestone:"v1.0"'),
        }),
      );
    });

    it('should exclude pull requests from listForRepo results', async () => {
      vi.mocked(mockOctokit.paginate).mockResolvedValue([
        { number: 1, title: 'Issue 1' },
        { number: 2, title: 'PR 2', pull_request: { url: 'https://api.github.com/pulls/2' } },
      ] as never);
      vi.mocked(mockOctokit.rest.issues.get).mockResolvedValueOnce({
        data: { number: 1, title: 'Issue 1', state: 'open' },
      } as never);
      vi.mocked(mockOctokit.rest.issues.listComments).mockResolvedValue({ data: [] } as never);

      const issues = await provider.listIssues({ state: 'open' });

      expect(issues).toHaveLength(1);
      expect(issues[0].number).toBe(1);
    });

    it('should exclude pull requests from search results', async () => {
      const mockData = [
        { number: 10, title: 'Issue 10' },
        { number: 11, title: 'PR 11', pull_request: { url: 'https://api.github.com/pulls/11' } },
      ];
      (mockOctokit.paginate as unknown as { iterator: ReturnType<typeof vi.fn> }).iterator.mockReturnValue(
        (async function* () {
          yield { data: mockData };
        })(),
      );
      vi.mocked(mockOctokit.rest.issues.get).mockResolvedValueOnce({
        data: { number: 10, title: 'Issue 10', state: 'open' },
      } as never);
      vi.mocked(mockOctokit.rest.issues.listComments).mockResolvedValue({ data: [] } as never);

      const issues = await provider.listIssues({ milestone: 'v1.0', assignee: 'dev1' });

      expect(issues).toHaveLength(1);
      expect(issues[0].number).toBe(10);
    });
  });

  describe('checkAuth', () => {
    it('should return true when Octokit is authenticated', async () => {
      vi.mocked(mockOctokit.rest.users.getAuthenticated).mockResolvedValue({ data: { login: 'user' } } as never);

      const result = await provider.checkAuth();
      expect(result).toBe(true);
    });

    it('should return false when Octokit authentication fails', async () => {
      vi.mocked(mockOctokit.rest.users.getAuthenticated).mockRejectedValue(new Error('Unauthorized'));

      const result = await provider.checkAuth();
      expect(result).toBe(false);
    });
  });

  describe('listPRReviewComments', () => {
    it('should call listReviewComments on pulls and group comments into threads', async () => {
      const mockComments = [
        {
          id: 1,
          body: 'Looks good',
          in_reply_to_id: undefined,
          user: { login: 'reviewer' },
          created_at: '2024-01-01',
          path: 'src/foo.ts',
          line: 10,
          original_line: 10,
        },
        {
          id: 2,
          body: 'Thanks!',
          in_reply_to_id: 1,
          user: { login: 'author' },
          created_at: '2024-01-02',
          path: 'src/foo.ts',
          line: 10,
          original_line: 10,
        },
      ];
      vi.mocked(mockOctokit.rest.pulls.listReviewComments).mockResolvedValue({ data: mockComments } as never);

      const result = await provider.listPRReviewComments(42);

      expect(mockOctokit.rest.pulls.listReviewComments).toHaveBeenCalledWith({
        owner: 'owner',
        repo: 'repo',
        pull_number: 42,
      });
      expect(result).toEqual([
        {
          id: '1',
          prNumber: 42,
          isResolved: false,
          isOutdated: false,
          comments: [
            {
              id: '1',
              author: 'reviewer',
              body: 'Looks good',
              createdAt: '2024-01-01',
              path: 'src/foo.ts',
              line: 10,
            },
            {
              id: '2',
              author: 'author',
              body: 'Thanks!',
              createdAt: '2024-01-02',
              path: 'src/foo.ts',
              line: 10,
            },
          ],
        },
      ]);
    });
  });

  describe('ensureLabel', () => {
    it('should call createLabel with default color when no color provided', async () => {
      vi.mocked(mockOctokit.rest.issues.createLabel).mockResolvedValue({ data: {} } as never);

      await provider.ensureLabel('cadre-generated');

      expect(mockOctokit.rest.issues.createLabel).toHaveBeenCalledWith({
        owner: 'owner',
        repo: 'repo',
        name: 'cadre-generated',
        color: 'ededed',
      });
    });

    it('should call createLabel with provided color', async () => {
      vi.mocked(mockOctokit.rest.issues.createLabel).mockResolvedValue({ data: {} } as never);

      await provider.ensureLabel('bug', 'ff0000');

      expect(mockOctokit.rest.issues.createLabel).toHaveBeenCalledWith({
        owner: 'owner',
        repo: 'repo',
        name: 'bug',
        color: 'ff0000',
      });
    });

    it('should silently ignore 422 already-exists errors', async () => {
      vi.mocked(mockOctokit.rest.issues.createLabel).mockRejectedValue(new Error('422 Unprocessable Entity'));

      await expect(provider.ensureLabel('bug')).resolves.toBeUndefined();
      expect(mockLogger.warn).not.toHaveBeenCalled();
    });

    it('should silently ignore errors containing "already exists"', async () => {
      vi.mocked(mockOctokit.rest.issues.createLabel).mockRejectedValue(new Error('Label already exists'));

      await expect(provider.ensureLabel('bug')).resolves.toBeUndefined();
      expect(mockLogger.warn).not.toHaveBeenCalled();
    });

    it('should warn for non-422 errors', async () => {
      vi.mocked(mockOctokit.rest.issues.createLabel).mockRejectedValue(new Error('Network error'));

      await provider.ensureLabel('bug');

      expect(mockLogger.warn).toHaveBeenCalledWith(
        expect.stringContaining('Failed to create label "bug"'),
      );
    });
  });

  describe('applyLabels', () => {
    it('should call issues.addLabels with the given labels', async () => {
      vi.mocked(mockOctokit.rest.issues.addLabels).mockResolvedValue({ data: [] } as never);

      await provider.applyLabels(42, ['bug', 'enhancement']);

      expect(mockOctokit.rest.issues.addLabels).toHaveBeenCalledWith({
        owner: 'owner',
        repo: 'repo',
        issue_number: 42,
        labels: ['bug', 'enhancement'],
      });
    });

    it('should add labels without clobbering existing ones (addLabels API handles this)', async () => {
      vi.mocked(mockOctokit.rest.issues.addLabels).mockResolvedValue({ data: [] } as never);

      await provider.applyLabels(42, ['cadre-generated']);

      expect(mockOctokit.rest.issues.addLabels).toHaveBeenCalledWith(
        expect.objectContaining({ labels: ['cadre-generated'] }),
      );
    });

    it('should not call addLabels when labels array is empty', async () => {
      await provider.applyLabels(42, []);

      expect(mockOctokit.rest.issues.addLabels).not.toHaveBeenCalled();
    });

    it('should warn when addLabels fails', async () => {
      vi.mocked(mockOctokit.rest.issues.addLabels).mockRejectedValue(new Error('Forbidden'));

      await provider.applyLabels(42, ['bug']);

      expect(mockLogger.warn).toHaveBeenCalledWith(
        expect.stringContaining('Failed to apply labels to PR #42'),
      );
    });
  });

  describe('addIssueComment', () => {
    it('should call issues.createComment with the correct params', async () => {
      vi.mocked(mockOctokit.rest.issues.createComment).mockResolvedValue({ data: {} } as never);

      await provider.addIssueComment(42, 'Hello world');

      expect(mockOctokit.rest.issues.createComment).toHaveBeenCalledWith({
        owner: 'owner',
        repo: 'repo',
        issue_number: 42,
        body: 'Hello world',
      });
    });
  });

  describe('getPullRequest', () => {
    it('should return normalized PullRequestInfo via octokit.rest.pulls.get', async () => {
      const prData = {
        number: 5,
        title: 'My PR',
        state: 'open',
        html_url: 'https://github.com/owner/repo/pull/5',
        head: { ref: 'feature' },
        base: { ref: 'main' },
        merged: false,
        merged_at: null,
        mergeable_state: 'clean',
      };
      vi.mocked(mockOctokit.rest.pulls.get).mockResolvedValue({ data: prData } as never);

      const result = await provider.getPullRequest(5);

      expect(result).toEqual({
        number: 5,
        url: 'https://github.com/owner/repo/pull/5',
        title: 'My PR',
        headBranch: 'feature',
        baseBranch: 'main',
        state: 'open',
        mergeableState: 'clean',
      });
      expect(mockOctokit.rest.pulls.get).toHaveBeenCalledWith({
        owner: 'owner',
        repo: 'repo',
        pull_number: 5,
      });
    });
  });

  describe('updatePullRequest', () => {
    it('should call octokit.rest.pulls.update with provided updates', async () => {
      vi.mocked(mockOctokit.rest.pulls.update).mockResolvedValue({ data: {} } as never);

      await provider.updatePullRequest(5, { title: 'New title', body: 'New body' });

      expect(mockOctokit.rest.pulls.update).toHaveBeenCalledWith({
        owner: 'owner',
        repo: 'repo',
        pull_number: 5,
        title: 'New title',
        body: 'New body',
      });
    });

    it('should call pulls.update with only title when body is omitted', async () => {
      vi.mocked(mockOctokit.rest.pulls.update).mockResolvedValue({ data: {} } as never);

      await provider.updatePullRequest(5, { title: 'New title' });

      expect(mockOctokit.rest.pulls.update).toHaveBeenCalledWith(
        expect.objectContaining({ pull_number: 5, title: 'New title' }),
      );
    });
  });

  describe('listPRComments', () => {
    it('should return normalized issue comments for the given PR number', async () => {
      const comments = [
        { id: 1, body: 'LGTM', user: { login: 'alice', type: 'User' }, created_at: '2024-01-01', html_url: 'https://github.com/owner/repo/pull/5#issuecomment-1' },
      ];
      vi.mocked(mockOctokit.rest.issues.listComments).mockResolvedValue({ data: comments } as never);

      const result = await provider.listPRComments(5);

      expect(result).toEqual([
        {
          id: '1',
          author: 'alice',
          isBot: false,
          body: 'LGTM',
          createdAt: '2024-01-01',
          url: 'https://github.com/owner/repo/pull/5#issuecomment-1',
        },
      ]);
      expect(mockOctokit.rest.issues.listComments).toHaveBeenCalledWith({
        owner: 'owner',
        repo: 'repo',
        issue_number: 5,
      });
    });
  });

  describe('listPRReviews', () => {
    it('should return normalized reviews for the given PR number', async () => {
      const reviews = [
        { id: 1, state: 'APPROVED', body: 'Ship it', user: { login: 'bob', type: 'User' }, submitted_at: '2024-01-02' },
      ];
      vi.mocked(mockOctokit.rest.pulls.listReviews).mockResolvedValue({ data: reviews } as never);

      const result = await provider.listPRReviews(5);

      expect(result).toEqual([
        {
          id: '1',
          author: 'bob',
          isBot: false,
          body: 'Ship it',
          state: 'APPROVED',
          submittedAt: '2024-01-02',
        },
      ]);
      expect(mockOctokit.rest.pulls.listReviews).toHaveBeenCalledWith({
        owner: 'owner',
        repo: 'repo',
        pull_number: 5,
      });
    });
  });

  describe('listPullRequests', () => {
    it('should call pulls.list with no filters when none provided', async () => {
      const prs = [
        { number: 1, title: 'PR 1', html_url: 'u1', state: 'open', head: { ref: 'a' }, base: { ref: 'main' }, merged_at: null },
        { number: 2, title: 'PR 2', html_url: 'u2', state: 'closed', head: { ref: 'b' }, base: { ref: 'main' }, merged_at: '2024-01-01' },
      ];
      vi.mocked(mockOctokit.rest.pulls.list).mockResolvedValue({ data: prs } as never);

      const result = await provider.listPullRequests();

      expect(result).toHaveLength(2);
      expect(result[0].state).toBe('open');
      expect(result[1].state).toBe('merged');
      expect(mockOctokit.rest.pulls.list).toHaveBeenCalledWith({
        owner: 'owner',
        repo: 'repo',
      });
    });

    it('should prefix owner to head filter', async () => {
      vi.mocked(mockOctokit.rest.pulls.list).mockResolvedValue({ data: [] } as never);

      await provider.listPullRequests({ head: 'my-branch' });

      expect(mockOctokit.rest.pulls.list).toHaveBeenCalledWith(
        expect.objectContaining({ head: 'owner:my-branch' }),
      );
    });

    it('should pass base and state filters through unchanged', async () => {
      vi.mocked(mockOctokit.rest.pulls.list).mockResolvedValue({ data: [] } as never);

      await provider.listPullRequests({ base: 'main', state: 'closed' });

      expect(mockOctokit.rest.pulls.list).toHaveBeenCalledWith(
        expect.objectContaining({ base: 'main', state: 'closed' }),
      );
    });
  });

  describe('createPullRequest (error paths)', () => {
    it('should warn but not throw when addLabels fails for labels', async () => {
      vi.mocked(mockOctokit.rest.pulls.create).mockResolvedValue({ data: { number: 100 } } as never);
      vi.mocked(mockOctokit.rest.issues.addLabels).mockRejectedValue(new Error('Forbidden'));

      await expect(
        provider.createPullRequest({ title: 'T', body: 'B', head: 'h', base: 'main', labels: ['bug'] }),
      ).resolves.toBeDefined();

      expect(mockLogger.warn).toHaveBeenCalledWith(expect.stringContaining('Failed to set labels on PR #100'));
    });

    it('should warn but not throw when requestReviewers fails', async () => {
      vi.mocked(mockOctokit.rest.pulls.create).mockResolvedValue({ data: { number: 101 } } as never);
      vi.mocked(mockOctokit.rest.pulls.requestReviewers).mockRejectedValue(new Error('Forbidden'));

      await expect(
        provider.createPullRequest({ title: 'T', body: 'B', head: 'h', base: 'main', reviewers: ['alice'] }),
      ).resolves.toBeDefined();

      expect(mockLogger.warn).toHaveBeenCalledWith(expect.stringContaining('Failed to set reviewers on PR #101'));
    });
  });

  describe('createPullRequest', () => {
    it('should create a PR via Octokit', async () => {
      vi.mocked(mockOctokit.rest.pulls.create).mockResolvedValue({
        data: {
          number: 87,
          html_url: 'https://github.com/owner/repo/pull/87',
          title: 'Fix login (#42)',
        },
      } as never);

      const pr = await provider.createPullRequest({
        title: 'Fix login (#42)',
        body: 'Closes #42',
        head: 'cadre/issue-42',
        base: 'main',
        draft: true,
      });

      expect(pr.number).toBe(87);
      expect(mockOctokit.rest.pulls.create).toHaveBeenCalledWith({
        owner: 'owner',
        repo: 'repo',
        title: 'Fix login (#42)',
        body: 'Closes #42',
        head: 'cadre/issue-42',
        base: 'main',
        draft: true,
      });
    });

    it('should apply labels via a separate issues.addLabels call after PR creation', async () => {
      vi.mocked(mockOctokit.rest.pulls.create).mockResolvedValue({ data: { number: 88 } } as never);
      vi.mocked(mockOctokit.rest.issues.addLabels).mockResolvedValue({ data: [] } as never);

      await provider.createPullRequest({
        title: 'Add feature',
        body: 'Adds a feature',
        head: 'feature-branch',
        base: 'main',
        labels: ['enhancement', 'cadre-generated'],
      });

      expect(mockOctokit.rest.pulls.create).toHaveBeenCalledWith(
        expect.not.objectContaining({ labels: expect.anything() }),
      );
      expect(mockOctokit.rest.issues.addLabels).toHaveBeenCalledWith(
        expect.objectContaining({
          issue_number: 88,
          labels: ['enhancement', 'cadre-generated'],
        }),
      );
    });

    it('should request reviewers via a separate requestReviewers call after PR creation', async () => {
      vi.mocked(mockOctokit.rest.pulls.create).mockResolvedValue({ data: { number: 89 } } as never);
      vi.mocked(mockOctokit.rest.pulls.requestReviewers).mockResolvedValue({ data: {} } as never);

      await provider.createPullRequest({
        title: 'Add feature',
        body: 'Adds a feature',
        head: 'feature-branch',
        base: 'main',
        reviewers: ['alice', 'bob'],
      });

      expect(mockOctokit.rest.pulls.create).toHaveBeenCalledWith(
        expect.not.objectContaining({ reviewers: expect.anything() }),
      );
      expect(mockOctokit.rest.pulls.requestReviewers).toHaveBeenCalledWith(
        expect.objectContaining({
          pull_number: 89,
          reviewers: ['alice', 'bob'],
        }),
      );
    });

    it('should apply labels and request reviewers via separate calls after PR creation', async () => {
      vi.mocked(mockOctokit.rest.pulls.create).mockResolvedValue({ data: { number: 90 } } as never);
      vi.mocked(mockOctokit.rest.issues.addLabels).mockResolvedValue({ data: [] } as never);
      vi.mocked(mockOctokit.rest.pulls.requestReviewers).mockResolvedValue({ data: {} } as never);

      await provider.createPullRequest({
        title: 'Refactor module',
        body: 'Refactors the module',
        head: 'refactor-branch',
        base: 'main',
        labels: ['refactor'],
        reviewers: ['charlie'],
      });

      expect(mockOctokit.rest.issues.addLabels).toHaveBeenCalledWith(
        expect.objectContaining({ issue_number: 90, labels: ['refactor'] }),
      );
      expect(mockOctokit.rest.pulls.requestReviewers).toHaveBeenCalledWith(
        expect.objectContaining({ pull_number: 90, reviewers: ['charlie'] }),
      );
    });

    it('should omit labels from PR call when labels array is empty', async () => {
      vi.mocked(mockOctokit.rest.pulls.create).mockResolvedValue({ data: { number: 91 } } as never);

      await provider.createPullRequest({
        title: 'Fix bug',
        body: 'Fixes the bug',
        head: 'fix-branch',
        base: 'main',
        labels: [],
      });

      const callArgs = vi.mocked(mockOctokit.rest.pulls.create).mock.calls[0][0];
      expect(callArgs).not.toHaveProperty('labels');
      expect(mockOctokit.rest.issues.addLabels).not.toHaveBeenCalled();
    });

    it('should omit reviewers from PR call when reviewers array is empty', async () => {
      vi.mocked(mockOctokit.rest.pulls.create).mockResolvedValue({ data: { number: 92 } } as never);

      await provider.createPullRequest({
        title: 'Fix bug',
        body: 'Fixes the bug',
        head: 'fix-branch',
        base: 'main',
        reviewers: [],
      });

      const callArgs = vi.mocked(mockOctokit.rest.pulls.create).mock.calls[0][0];
      expect(callArgs).not.toHaveProperty('reviewers');
      expect(mockOctokit.rest.pulls.requestReviewers).not.toHaveBeenCalled();
    });

    it('should omit labels and reviewers from PR call when neither is provided', async () => {
      vi.mocked(mockOctokit.rest.pulls.create).mockResolvedValue({ data: { number: 93 } } as never);

      await provider.createPullRequest({
        title: 'Fix bug',
        body: 'Fixes the bug',
        head: 'fix-branch',
        base: 'main',
      });

      const callArgs = vi.mocked(mockOctokit.rest.pulls.create).mock.calls[0][0];
      expect(callArgs).not.toHaveProperty('labels');
      expect(callArgs).not.toHaveProperty('reviewers');
    });
  });
});
