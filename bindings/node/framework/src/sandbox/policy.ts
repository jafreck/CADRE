import type { NativeFsPolicy, NativeFsRule } from '@cadre-dev/native';

/** Single filesystem access rule in an [`FsPolicy`]. */
export type FsRule =
  | { readonly kind: 'readOnly'; readonly path: string }
  | { readonly kind: 'readWrite'; readonly path: string }
  | { readonly kind: 'denyWrite'; readonly path: string; readonly label?: string }
  | { readonly kind: 'defaultDenyParent'; readonly path: string };

/** Plain object or [`FsPolicy`] instance accepted wherever a policy is expected. */
export type FsPolicyInput = FsPolicy | { readonly rules: readonly FsRule[] };

/**
 * Unified, immutable filesystem policy normalized by `cadre-sandbox` across all
 * OS and container drivers.
 */
export class FsPolicy {
  readonly rules: readonly FsRule[];

  constructor(rules: readonly FsRule[] = []) {
    this.rules = Object.freeze([...rules]);
    Object.freeze(this);
  }

  /** Create a new filesystem policy from an optional list of rules. */
  static create(rules: readonly FsRule[] = []): FsPolicy {
    return new FsPolicy(rules);
  }

  /** Create a policy containing a single read-only root rule. */
  static readOnly(path: string): FsPolicy {
    return new FsPolicy([{ kind: 'readOnly', path }]);
  }

  /** Create a policy containing a single read-write root rule. */
  static readWrite(path: string): FsPolicy {
    return new FsPolicy([{ kind: 'readWrite', path }]);
  }

  /** Create a policy containing a single strict deny-write root rule. */
  static denyWrite(path: string, label?: string): FsPolicy {
    return new FsPolicy([
      label !== undefined
        ? { kind: 'denyWrite', path, label }
        : { kind: 'denyWrite', path },
    ]);
  }

  /** Create a policy containing a single default-deny parent container rule. */
  static defaultDenyParent(path: string): FsPolicy {
    return new FsPolicy([{ kind: 'defaultDenyParent', path }]);
  }

  /** Return a new policy with an added read-only root rule. */
  readOnly(path: string): FsPolicy {
    return new FsPolicy([...this.rules, { kind: 'readOnly', path }]);
  }

  /** Return a new policy with an added read-write root rule. */
  readWrite(path: string): FsPolicy {
    return new FsPolicy([...this.rules, { kind: 'readWrite', path }]);
  }

  /** Return a new policy with an added strict deny-write root rule. */
  denyWrite(path: string, label?: string): FsPolicy {
    return new FsPolicy([
      ...this.rules,
      label !== undefined
        ? { kind: 'denyWrite', path, label }
        : { kind: 'denyWrite', path },
    ]);
  }

  /** Return a new policy with an added default-deny parent container rule. */
  defaultDenyParent(path: string): FsPolicy {
    return new FsPolicy([...this.rules, { kind: 'defaultDenyParent', path }]);
  }

  /** Return a new policy appending all rules from `other`. */
  merge(other: FsPolicyInput): FsPolicy {
    return new FsPolicy([...this.rules, ...other.rules]);
  }

  /** Convert this policy to the raw N-API representation. */
  toNative(): NativeFsPolicy {
    return toNativeFsPolicy(this)!;
  }
}

/** Convert an [`FsPolicyInput`] to a [`NativeFsPolicy`]. */
export function toNativeFsPolicy(input?: FsPolicyInput): NativeFsPolicy | undefined {
  if (!input) return undefined;
  const rules: NativeFsRule[] = input.rules.map((rule) => {
    if (rule.kind === 'denyWrite' && rule.label !== undefined) {
      return { kind: rule.kind, path: rule.path, label: rule.label };
    }
    return { kind: rule.kind, path: rule.path };
  });
  return { rules };
}
