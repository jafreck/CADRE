// @cadre-dev/framework/sandbox — cross-platform OS confinement & subprocess runner

export { Sandbox, createPlatformSandboxDriver } from './sandbox.js';
export {
  runProcess,
  resolveShellCommand,
  stripVSCodeEnv,
  trackProcess,
  killAllTrackedProcesses,
  getTrackedProcessCount,
  isProcessGroupAlive,
  ProcessExecutionError,
  type InheritedFd,
  type ProcessRunRequest,
} from './process-runner.js';
export { ThreeAxisTimeoutController, type ThreeAxisTimeoutConfig } from './timeout.js';
export { SeatbeltDriver, buildMacSeatbeltProfile } from './drivers/seatbelt.js';
export { BwrapDriver, buildLinuxBwrapArgs } from './drivers/bwrap.js';
export {
  AppContainerDriver,
  serializeWindowsLauncherConfig,
  windowsProtectedSystemRoots,
  isWindowsSystemRoot,
  windowsAppContainerLauncherPath,
  resolveWindowsAppContainerLauncher,
  WINDOWS_LOOPBACK_HANDLES_ENV,
  WINDOWS_LOOPBACK_PORTS_ENV,
  type WindowsAppContainerConfig,
} from './drivers/appcontainer.js';
export { DirectDriver } from './drivers/direct.js';
export {
  LOOPBACK_LISTENER_PORTS_ENV,
  buildLinuxLoopbackBootstrap,
  buildLinuxHostPortForwardBootstrap,
  openHostPortForwarders,
  validateForwardHostPorts,
  type HostPortForwarderSet,
} from './loopback.js';

export {
  SandboxPolicyError,
  SandboxUnavailableError,
  type TimeoutAxis,
  type TimeoutPolicy,
  type LoopbackListener,
  type NetworkPolicy,
  type SandboxMechanism,
  type SandboxExecRequest,
  type SandboxExecResult,
  type SandboxSpawnStdio,
  type SandboxSpawnRequest,
  type SandboxSpawnHandle,
  type SandboxOutputControls,
  type SandboxProtectedRoots,
  type SandboxOptions,
  type ConfinementCheckResult,
  type SandboxExecutor,
  type PreparedSandboxExec,
  type SandboxDriver,
  type MacSeatbeltProfileInput,
  type LinuxBwrapArgsInput,
} from './types.js';
