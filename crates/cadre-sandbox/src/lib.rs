//! OS-level process confinement, policy validation, and process lifecycle management for CADRE.

pub mod driver;
pub mod error;
pub mod path;
pub mod policy;
pub mod process;
pub mod sandbox;
pub mod scratch;
pub mod timeout;
pub mod types;

pub use driver::{find_in_env_path, find_in_path, resolve_driver_kind};
pub use error::{Result, SandboxError, SandboxErrorCode};
pub use path::{
    canonicalize_existing, canonicalize_or_normalize, ensure_no_symlink_components,
    make_tree_removable, normalize_lexical, path_is_within, reject_symlink_escape,
    remove_tree_force, strip_verbatim_prefix, validate_relative_subpath,
};
pub use policy::{ResolvedFsPolicy, resolve_env, resolve_env_with_host};
pub use process::{
    ChildExitStatus, ChildStderr, ChildStdin, ChildStdout, ConfinedChild, TeardownHook,
    TeardownReason,
};
pub use sandbox::Sandbox;
pub use scratch::InvocationScratch;
pub use timeout::ThreeAxisTimeout;
pub use types::{
    DEFAULT_KILL_GRACE_MS, DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_POST_EXIT_DRAIN_MS, DockerConfig,
    DriverKind, EnvPolicy, ExecOutput, ExecRequest, FsPolicy, NetworkMode, SandboxConfig,
    SandboxMode, ScratchFile, SpawnRequest, TimeoutAxis, TimeoutPolicy, VerifyCheck, VerifyResult,
};
