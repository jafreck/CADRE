// @cadre-dev/framework/sandbox — Rust-backed OS & Docker confinement facade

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
export { resolveHelperPath } from '@cadre-dev/native';
