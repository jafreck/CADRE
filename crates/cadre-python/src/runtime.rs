//! Shared multi-threaded Tokio runtime and GIL-detaching execution helpers.

use std::future::Future;
use std::sync::OnceLock;

use pyo3::Python;
use tokio::runtime::{Builder, EnterGuard, Runtime};

static TOKIO_RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// Return the shared CADRE Python Tokio runtime, initializing it on first use.
pub fn runtime() -> &'static Runtime {
    TOKIO_RUNTIME.get_or_init(|| {
        Builder::new_multi_thread()
            .enable_all()
            .thread_name("cadre-py-tokio")
            .build()
            .expect("failed to initialize CADRE Tokio runtime")
    })
}

/// Enter the shared Tokio runtime context on the calling thread.
pub fn enter() -> EnterGuard<'static> {
    runtime().enter()
}

/// Run an async Rust future on the shared Tokio runtime while releasing the Python GIL.
pub fn block_on<F, T>(py: Python<'_>, fut: F) -> T
where
    F: Future<Output = T> + Send,
    T: Send,
{
    py.detach(|| runtime().block_on(fut))
}
