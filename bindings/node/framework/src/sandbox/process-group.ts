import { native, type NativeProcessGroup } from '@cadre-dev/native';
import { toSandboxError } from './errors.js';

const nativeGroupMap = new WeakMap<ProcessGroup, NativeProcessGroup>();

export function getNativeProcessGroup(group?: ProcessGroup): NativeProcessGroup | null {
  if (!group) return null;
  return nativeGroupMap.get(group) ?? null;
}

/**
 * Explicit scoped process group tracking sandbox-spawned children and optional
 * external OS PIDs without process-global singletons.
 *
 * Implements `Disposable` (`using group = new ProcessGroup()`) so exiting a
 * scope deterministically terminates all tracked processes.
 */
export class ProcessGroup implements Disposable {
  readonly #native: NativeProcessGroup;

  constructor() {
    this.#native = new native.NativeProcessGroup();
    nativeGroupMap.set(this, this.#native);
  }

  /** Track an external OS process ID in this group. */
  trackPid(pid: number): void {
    try {
      this.#native.trackPid(pid);
    } catch (err) {
      throw toSandboxError(err);
    }
  }

  /** Stop tracking an external OS process ID. Returns `true` if it was tracked. */
  untrackPid(pid: number): boolean {
    return this.#native.untrackPid(pid);
  }

  /** Number of currently tracked live sandbox children plus external PIDs. */
  get trackedCount(): number {
    return this.#native.trackedCount;
  }

  /** Cancel and terminate all sandbox children and tracked external PIDs. */
  killAll(reason?: string): void {
    this.#native.killAll(reason ?? null);
  }

  [Symbol.dispose](): void {
    this.killAll('process group disposed');
  }
}
