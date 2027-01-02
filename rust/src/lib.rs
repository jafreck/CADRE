//! Typed, in-process workflows for Rust applications.
//!
//! A [`Session`] schedules multiple runs on the same lanes. Build a [`Graph`]
//! once, then read each run's outputs using the original [`Task`] handles.
//! Only explicitly schema-checked outputs need to be serializable.
//!
//! ```
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> cadre::Result<()> {
//! use cadre::{Graph, Session};
//! let session = Session::open().await?;
//! let mut graph = Graph::new();
//! let build = graph.task("build", |_| async { Ok(21) });
//! let verify = graph.task("verify", move |ctx| async move {
//!     Ok(*ctx.output(build)? * 2)
//! });
//! graph.depends_on(verify, build);
//! let outputs = session.start(&graph).await?.result().await?;
//! assert_eq!(*outputs.output(verify)?, 42);
//! session.close().await
//! # }
//! ```

mod driver;
mod error;
mod graph;
mod operations;
mod session;

pub use cadre_runtime::{
    AttemptStatus, CheckFailure, Limits, MAX_CHECKS, MAX_ITERATIONS, MAX_RETRIES, MAX_TASKS,
    PROCESS_LIMIT, Reason, Retry, RetryPolicy, session::GraphPlan,
};
pub use error::{Error, Result};
pub use graph::*;
pub use operations::*;
pub use session::*;

type Value = std::sync::Arc<dyn std::any::Any + Send + Sync>;
