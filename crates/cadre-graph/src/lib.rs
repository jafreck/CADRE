//! Sans-I/O workflow graph engine with fused `LanePool` scheduling and checkpoints.

#[cfg(feature = "tokio")]
pub fn has_tokio_runtime() -> bool {
    tokio::runtime::Handle::try_current().is_ok()
}
