//! Cooperative cancellation token bridged from JS `AbortSignal` into Rust
//! `cadre-sandbox` (`ProgressHandle`) and `cadre-workspace` (`CancellationToken`).

use std::sync::{Arc, Mutex};

use cadre_agent::AgentCancelHandle;
use cadre_sandbox::ProgressHandle;
use cadre_workspace::CancellationToken;
use napi_derive::napi;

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

/// Lightweight cancellation token bridging JavaScript `AbortSignal` into Rust
/// `spawn()`, `exec()`, and workspace operations while allowing the TypeScript
/// layer to preserve the arbitrary JS `signal.reason` on `ExecResult.cancelReason`.
#[napi]
#[derive(Debug, Clone, Default)]
pub struct NativeCancelToken {
    state: Arc<CancelState>,
}

#[napi]
impl NativeCancelToken {
    /// Construct a fresh, uncancelled token.
    #[napi(constructor)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Trigger cancellation across all attached sandbox and workspace operations.
    #[napi]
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

    /// Returns `true` if `cancel()` has been invoked.
    #[napi(getter)]
    pub fn is_cancelled(&self) -> bool {
        self.state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancelled
    }
}

impl NativeCancelToken {
    /// Return the underlying [`cadre_workspace::CancellationToken`].
    pub fn workspace_token(&self) -> CancellationToken {
        self.state.workspace_token.clone()
    }

    /// Return the optional string cancellation reason recorded when `cancel()` fired.
    pub fn reason(&self) -> Option<String> {
        self.state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reason
            .clone()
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

#[cfg(test)]
mod tests {
    use super::*;
    use cadre_sandbox::{ThreeAxisTimeoutController, TimeoutPolicy, TimeoutTrigger};

    #[test]
    fn cancel_propagates_to_workspace_and_sandbox_handles() {
        let token = NativeCancelToken::new();
        assert!(!token.is_cancelled());

        let ws_tok = token.workspace_token();
        assert!(!ws_tok.is_cancelled());

        let ctrl = ThreeAxisTimeoutController::new(TimeoutPolicy::default());
        let handle = ctrl.handle();
        token.attach_sandbox_handle(handle.clone());

        token.cancel(Some("user aborted".to_owned()));
        assert!(token.is_cancelled());
        assert!(ws_tok.is_cancelled());
        assert_eq!(token.reason().as_deref(), Some("user aborted"));
        assert!(matches!(
            handle.trigger(),
            Some(TimeoutTrigger::Cancelled {
                reason: Some(ref r),
                ..
            }) if r == "user aborted"
        ));

        // Second cancel is ignored (first-writer-wins).
        token.cancel(Some("second reason".to_owned()));
        assert_eq!(token.reason().as_deref(), Some("user aborted"));

        // Attaching after cancel immediately cancels the handle with the exact recorded reason.
        let ctrl2 = ThreeAxisTimeoutController::new(TimeoutPolicy::default());
        let handle2 = ctrl2.handle();
        token.attach_sandbox_handle(handle2.clone());
        assert!(matches!(
            handle2.trigger(),
            Some(TimeoutTrigger::Cancelled {
                reason: Some(ref r),
                ..
            }) if r == "user aborted"
        ));
    }

    #[test]
    fn concurrent_cancel_and_attach_never_drops_reason() {
        for i in 0..200 {
            let token = NativeCancelToken::new();
            let reason = format!("abort-reason-{i}");
            let ctrl = ThreeAxisTimeoutController::new(TimeoutPolicy::default());
            let handle = ctrl.handle();

            let tok_cancel = token.clone();
            let reason_cancel = reason.clone();
            let t1 = std::thread::spawn(move || {
                tok_cancel.cancel(Some(reason_cancel));
            });

            let tok_attach = token.clone();
            let handle_attach = handle.clone();
            let t2 = std::thread::spawn(move || {
                tok_attach.attach_sandbox_handle(handle_attach);
            });

            t1.join().unwrap();
            t2.join().unwrap();

            assert!(token.is_cancelled());
            assert!(
                matches!(
                    handle.trigger(),
                    Some(TimeoutTrigger::Cancelled {
                        reason: Some(ref r),
                        ..
                    }) if r == &reason
                ),
                "iteration {i}: expected Cancelled with reason `{reason}`, got {:?}",
                handle.trigger()
            );
        }
    }
}
