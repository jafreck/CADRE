import type { MacSeatbeltProfileInput } from './types.js';

/**
 * Build a macOS Seatbelt (SBPL) profile enforcing strict filesystem write
 * boundaries and profile-scoped networking (`online-agent` vs `offline-verify`).
 */
export function buildMacSeatbeltProfile(input: MacSeatbeltProfileInput): string {
  const subpathList = (entries: readonly string[]): string =>
    entries.map((p) => `(subpath ${JSON.stringify(p)})`).join(' ');
  const literalList = (entries: readonly string[]): string =>
    entries.map((p) => `(literal ${JSON.stringify(p)})`).join(' ');

  const rules: string[] = [
    '(version 1)',
    '(deny default)',
    '(allow process-exec process-fork sysctl-read file-read-metadata)',
    '(allow file-read* (literal "/"))',
    '(allow signal (target same-sandbox))',
  ];

  if (input.readRoots.length > 0) {
    rules.push(`(allow file-read* file-map-executable ${subpathList(input.readRoots)})`);
  }

  // Deny writes across default-deny parent directories before allowing specific
  // child worktree/cache/scratch grants so sibling state files remain unwritable.
  if (input.defaultDenyParentRoots.length > 0) {
    rules.push(`(deny file-write* ${subpathList(input.defaultDenyParentRoots)})`);
  }

  if (input.writableDirs.length > 0) {
    rules.push(`(allow file-read* file-map-executable file-write* ${subpathList(input.writableDirs)})`);
  }

  rules.push('(allow file-write-data (literal "/dev/null"))');
  rules.push('(allow pseudo-tty)');
  rules.push('(allow file-read-data file-write-data file-ioctl (literal "/dev/ptmx"))');
  rules.push(
    '(allow file-read-data file-write-data file-ioctl (require-all (regex #"^/dev/ttys[0-9]+$") (extension "com.apple.sandbox.pty")))',
  );
  rules.push('(deny file-link)');
  // Some tools publish files with link(2). Seatbelt checks both link operands
  // against a path filter, so restricting links to writable roots still
  // excludes every read-only path.
  if (input.writableDirs.length > 0) {
    rules.push(`(allow file-link ${subpathList(input.writableDirs)})`);
  }

  // Explicit post-allow denials: prevent mutating protected roots, renaming
  // granted root directories themselves, or altering worktree `.git` markers.
  const denySubpaths = [...input.strictDenyWriteRoots, ...input.readOnlyPaths];
  const denyLiterals = [...input.writableDirs];
  if (denySubpaths.length > 0 || denyLiterals.length > 0) {
    const parts: string[] = [];
    if (denyLiterals.length > 0) parts.push(literalList(denyLiterals));
    if (denySubpaths.length > 0) parts.push(subpathList(denySubpaths));
    rules.push(`(deny file-write* ${parts.join(' ')})`);
  }
  if (denySubpaths.length > 0) {
    rules.push(`(deny file-link ${subpathList(denySubpaths)})`);
  }

  if (input.profile === 'online-agent') {
    // Security.framework requires com.apple.SecurityServer to load system root CAs
    // from /System/Library/Keychains/SystemRootCertificates.keychain.
    // User and system keychains remain excluded from file-read*.
    const validPorts = input.allowedLoopbackPorts.filter(
      (port) => Number.isInteger(port) && port > 0 && port <= 65535,
    );
    const listenerPorts = (input.loopbackListenerPorts ?? []).filter(
      (port) => Number.isInteger(port) && port > 0 && port <= 65535,
    );
    const outboundTargets = [
      '(remote tcp "*:443")',
      ...(input.allowLocalLoopback
        ? ['(remote tcp "localhost:*")']
        : [...validPorts, ...listenerPorts].map((port) => `(remote tcp "localhost:${port}")`)),
      '(literal "/private/var/run/mDNSResponder")',
    ];
    rules.push(
      `(allow network-outbound ${outboundTargets.join(' ')})`,
      ...(input.allowLocalLoopback
        ? [
            '(allow network-bind (local tcp "localhost:*"))',
            '(allow network-inbound (local tcp "localhost:*"))',
          ]
        : []),
      '(allow mach-lookup (global-name "com.apple.dnssd.service") (global-name "com.apple.trustd.agent") (global-name "com.apple.SecurityServer"))',
    );
  } else {
    rules.push('(deny network*)');
    const listenerPorts = (input.loopbackListenerPorts ?? []).filter(
      (port) => Number.isInteger(port) && port > 0 && port <= 65535,
    );
    if (listenerPorts.length > 0) {
      rules.push(
        `(allow network-outbound ${listenerPorts.map((port) => `(remote tcp "localhost:${port}")`).join(' ')})`,
      );
    }
  }

  if (input.unixSocketDir !== undefined) {
    const socketPaths = `(subpath ${JSON.stringify(input.unixSocketDir)})`;
    rules.push(
      '(allow system-socket (socket-domain AF_UNIX))',
      `(allow network-bind (local unix-socket ${socketPaths}))`,
      `(allow network-outbound (remote unix-socket ${socketPaths}))`,
    );
  }

  return rules.join('\n');
}
