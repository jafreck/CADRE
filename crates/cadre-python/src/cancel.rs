//! Cooperative cancellation token bridged from Python `asyncio` into Rust
//! `cadre-sandbox` (`ProgressHandle`), `cadre-workspace` (`CancellationToken`),
//! and `cadre-agent` (`AgentCancelHandle`).

use std::sync::{Arc, Mutex};

use cadre_agent::AgentCancelHandle;
use cadre_sandbox::ProgressHandle;
use cadre_workspace::CancellationToken;
use pyo3::prelude::*;

#[derive(Debug, Default)]
struct CancelInner {
    cancelled: bool,
    reason: Option<String>,
    sandbox_handles: Vec<ProgressHandle>,
    agent_handles: Vec<AgentCancelHandle>,
}

#[derive(Debug, Default)]
struct CancelState {
    inner: Mutex<CancelInner>,
    workspace_token: CancellationToken,
}

/// Cooperative cancellation token bridging Python cancellation into Rust
/// `sandbox`, `workspace`, and `agent` operations.
#[pyclass(name = "PyCancelToken", frozen)]
#[derive(Debug, Clone, Default)]
pub struct PyCancelToken {
    state: Arc<CancelState>,
}

#[pymethods]
impl PyCancelToken {
    /// Construct a fresh, uncancelled token.
    #[new]
    pub fn new() -> Self {
        Self::default()
    }

    /// Trigger cancellation across all attached sandbox, workspace, and agent operations.
    #[pyo3(signature = (reason=None))]
    #[allow(clippy::needless_pass_by_value)]
    pub fn cancel(&self, reason: Option<String>) {
        let (sandbox_handles, agent_handles) = {
            let mut inner = self
                .state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if inner.cancelled {
                return;
            }
            inner.cancelled = true;
            inner.reason.clone_from(&reason);
            (
                std::mem::take(&mut inner.sandbox_handles),
                std::mem::take(&mut inner.agent_handles),
            )
        };
        self.state.workspace_token.cancel();
        for handle in sandbox_handles {
            handle.cancel(reason.clone());
        }
        for handle in agent_handles {
            handle.cancel(reason.clone());
        }
    }

    /// Returns `True` if `cancel()` has been invoked.
    #[getter]
    pub fn is_cancelled(&self) -> bool {
        self.state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancelled
    }

    /// Optional cancellation reason recorded when `cancel()` fired.
    #[getter]
    pub fn reason(&self) -> Option<String> {
        self.state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reason
            .clone()
    }
}

impl PyCancelToken {
    /// Return the underlying [`cadre_workspace::CancellationToken`].
    pub fn workspace_token(&self) -> CancellationToken {
        self.state.workspace_token.clone()
    }

    /// Attach a [`cadre_sandbox::ProgressHandle`], cancelling it immediately if this token
    /// has already been cancelled.
    pub fn attach_sandbox_handle(&self, handle: ProgressHandle) {
        let cancel_reason = {
            let mut inner = self
                .state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if inner.cancelled {
                Some(inner.reason.clone())
            } else {
                inner.sandbox_handles.push(handle);
                return;
            }
        };
        if let Some(reason) = cancel_reason {
            handle.cancel(reason);
        }
    }

    /// Attach an [`AgentCancelHandle`], cancelling it immediately if this token
    /// has already been cancelled.
    pub fn attach_agent_handle(&self, handle: AgentCancelHandle) {
        let cancel_reason = {
            let mut inner = self
                .state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if inner.cancelled {
                Some(inner.reason.clone())
            } else {
                inner.agent_handles.push(handle);
                return;
            }
        };
        if let Some(reason) = cancel_reason {
            handle.cancel(reason);
        }
    }
}
