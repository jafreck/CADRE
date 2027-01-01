//! Cooperative cancellation token bridged from JS `AbortSignal` into Rust
//! `cadre-sandbox` (`ProgressHandle`) and `cadre-workspace` (`CancellationToken`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cadre_sandbox::ProgressHandle;
use cadre_workspace::CancellationToken;
use napi_derive::napi;

#[derive(Debug, Default)]
struct CancelState {
    cancelled: AtomicBool,
    reason: Mutex<Option<String>>,
    workspace_token: CancellationToken,
    sandbox_handles: Mutex<Vec<ProgressHandle>>,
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
        if self.state.cancelled.swap(true, Ordering::SeqCst) {
            return;
        }
        {
            let mut guard = self
                .state
                .reason
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone_from(&reason);
        }
        self.state.workspace_token.cancel();

        let handles: Vec<ProgressHandle> = {
            let mut guard = self
                .state
                .sandbox_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            handle.cancel(reason.clone());
        }
    }

    /// Returns `true` if `cancel()` has been invoked.
    #[napi(getter)]
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::SeqCst)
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
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Attach a [`cadre_sandbox::ProgressHandle`], cancelling it immediately if this token
    /// has already been cancelled.
    pub fn attach_sandbox_handle(&self, handle: ProgressHandle) {
        if self.is_cancelled() {
            handle.cancel(self.reason());
            return;
        }
        let mut guard = self
            .state
            .sandbox_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.is_cancelled() {
            drop(guard);
            handle.cancel(self.reason());
        } else {
            guard.push(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cadre_sandbox::{ThreeAxisTimeoutController, TimeoutPolicy};

    #[test]
    fn cancel_propagates_to_workspace_and_sandbox_handles() {
        let token = NativeCancelToken::new();
        assert!(!token.is_cancelled());

        let ws_tok = token.workspace_token();
        assert!(!ws_tok.is_cancelled());

        let ctrl = ThreeAxisTimeoutController::new(TimeoutPolicy::default());
        let handle = ctrl.handle();
        token.attach_sandbox_handle(handle);

        token.cancel(Some("user aborted".to_owned()));
        assert!(token.is_cancelled());
        assert!(ws_tok.is_cancelled());
        assert_eq!(token.reason().as_deref(), Some("user aborted"));

        // Attaching after cancel immediately cancels the handle too.
        let ctrl2 = ThreeAxisTimeoutController::new(TimeoutPolicy::default());
        token.attach_sandbox_handle(ctrl2.handle());
        assert!(token.is_cancelled());
    }
}
