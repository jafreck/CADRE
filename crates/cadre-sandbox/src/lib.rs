//! Layer 1 OS confinement, process lifecycle, and optional Docker driver for CADRE.

pub mod drivers;
pub mod error;
pub mod loopback;
pub mod policy;
pub mod presets;
pub mod process;
pub mod sandbox;
pub mod scratch;
pub mod timeout;
pub mod types;

pub use drivers::appcontainer::{
    AppContainerDriver, AppContainerWireConfig, encode_appcontainer_frame,
};
pub use drivers::bwrap::{BwrapDriver, LinuxBwrapArgsInput, build_linux_bwrap_args};
pub use drivers::direct::DirectDriver;
#[cfg(feature = "docker")]
pub use drivers::docker::{
    DockerProbeCommand, DockerResourceLimits, DockerSandboxDriver, DockerSandboxDriverOptions,
    DockerUlimit,
};
pub use drivers::seatbelt::{MacSeatbeltProfileInput, SeatbeltDriver, build_mac_seatbelt_profile};
pub use drivers::{ProbeKind, ProbeStrategy, SandboxDriver};
pub use error::SandboxError;
pub use loopback::{LOOPBACK_LISTENER_PORTS_ENV, LoopbackListenerHandle, LoopbackListenerSet};
pub use policy::{FsPolicy, FsRule, ResolvedFsPolicy};
pub use presets::ToolchainPreset;
pub use process::{
    BoundedTailBuffer, ConfinedChild, OutputCallback, OutputCaptureOptions, ProcessGroup,
    ProgressPredicate, ScopedProcessGroup,
};
pub use sandbox::{
    CADRE_HELPER_PATH_ENV, Sandbox, SandboxOptions, SandboxOverrides,
    create_platform_sandbox_driver, helper_binary_name, resolve_helper_path,
};
pub use scratch::{InvocationScratch, ScratchGuard, make_tree_removable};
pub use timeout::{ProgressHandle, ThreeAxisTimeoutController, TimeoutTrigger};
pub use types::{
    ConfinementCheckResult, ExecRequest, ExecResult, LoopbackListener, NetworkPolicy, OutputStream,
    SandboxCapabilities, SandboxMechanism, SandboxMode, ScratchFile, ShellMode, SpawnRequest,
    TimeoutAxis, TimeoutPolicy,
};

/// Crate version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Whether the optional `docker` driver feature is compiled into this build.
pub const DOCKER_FEATURE_ENABLED: bool = cfg!(feature = "docker");

/// Returns the active sandbox crate version inside a `tracing` span.
#[tracing::instrument]
pub fn crate_version() -> &'static str {
    VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_are_stable() {
        let cases = [
            (
                SandboxError::PolicyDenied("root grant".into()),
                "SANDBOX_POLICY_DENIED",
            ),
            (
                SandboxError::DriverUnavailable("bwrap".into()),
                "SANDBOX_DRIVER_UNAVAILABLE",
            ),
            (SandboxError::Timeout("total".into()), "SANDBOX_TIMEOUT"),
            (
                SandboxError::Cancelled("signal".into()),
                "SANDBOX_CANCELLED",
            ),
            (
                SandboxError::ProcessFailed("spawn".into()),
                "SANDBOX_PROCESS_FAILED",
            ),
            (
                SandboxError::HelperMissing("PATH".into()),
                "SANDBOX_HELPER_MISSING",
            ),
        ];

        for (err, expected) in cases {
            assert_eq!(err.code(), expected);
        }
    }

    #[test]
    fn docker_feature_flag_matches_cfg() {
        assert_eq!(DOCKER_FEATURE_ENABLED, cfg!(feature = "docker"));
        assert_eq!(crate_version(), VERSION);
    }
}
