/**
 * Kata-specific type definitions.
 * Canonical isolation types (IsolationProvider, IsolationPolicy, CapabilityMismatchError, etc.)
 * come from @cadre-dev/framework/runtime.
 */
export { CapabilityMismatchError } from '@cadre-dev/framework/runtime';

/** KataSessionConfig holds the Kata OCI/VM runtime parameters produced by policy translation. */
export type KataSessionConfig = {
  /** OCI runtime to use (e.g. "io.containerd.kata.v2") */
  runtime: string;
  /** Memory limit in bytes passed to the VM */
  memoryLimitBytes?: number;
  /** CPU quota passed to the VM */
  cpuQuota?: number;
  /** Whether network isolation is enforced */
  networkIsolation: boolean;
  /** Whether the root filesystem is mounted read-only */
  readOnlyRootfs: boolean;
  /** Arbitrary OCI annotations forwarded to the Kata runtime */
  annotations?: Record<string, string>;
};
