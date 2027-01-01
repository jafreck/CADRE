// @cadre-dev/framework/sandbox — Rust-backed OS & Docker confinement facade

import { resolveHelperPath as resolveNativeHelperPath } from '@cadre-dev/native';
import { toSandboxError } from './errors.js';

export { Sandbox, type SandboxOptions, type SandboxOverrides } from './sandbox.js';
export {
  ConfinedChild,
  type ConfinementCheckResult,
  type ExecRequest,
  type ExecResult,
  type LoopbackListener,
  type NetworkPolicy,
  type OutputStream,
  type SandboxCapabilities,
  type SandboxMechanism,
  type SandboxMode,
  type ScratchFile,
  type SpawnRequest,
  type TimeoutAxis,
  type TimeoutPolicy,
} from './child.js';
export { FsPolicy, type FsPolicyInput, type FsRule } from './policy.js';
export { ToolchainPresets, type ToolchainPreset } from './presets.js';
export {
  DockerSandboxDriver,
  createDockerSandboxDriver,
  type DockerResourceLimits,
  type DockerSandboxDriverOptions,
  type DockerUlimit,
} from './docker.js';
export { ProcessGroup } from './process-group.js';
export {
  SandboxError,
  type SandboxErrorCode,
  type SandboxErrorOptions,
} from './errors.js';

/**
 * Resolve the path to the `cadre-helper` binary following CADRE's discovery order.
 * Converts any native N-API error into a typed [`SandboxError`] with
 * `code === "SANDBOX_HELPER_MISSING"`.
 */
export function resolveHelperPath(explicitPath?: string): string {
  try {
    return resolveNativeHelperPath(explicitPath);
  } catch (err) {
    throw toSandboxError(err, 'SANDBOX_HELPER_MISSING');
  }
}
