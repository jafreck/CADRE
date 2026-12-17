/**
 * Shared workspace, Git worktree, and CoW checkout types.
 *
 * @module workspace/types
 */
export class GitWorktreeError extends Error {
    command;
    exitCode;
    stderr;
    constructor(message, command, exitCode, stderr) {
        super(message);
        this.name = 'GitWorktreeError';
        this.command = command;
        this.exitCode = exitCode;
        this.stderr = stderr;
    }
}
//# sourceMappingURL=types.js.map