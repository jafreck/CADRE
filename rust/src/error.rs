use cadre_runtime::{Verification, execution::Execution, session::Problem};
use std::{fmt, sync::Arc};

pub type Result<T> = std::result::Result<T, Error>;

/// Application failures retain their original error, including across async callbacks.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Error {
    Graph(String),
    Callback(String),
    Application(Arc<dyn std::error::Error + Send + Sync>),
    Runtime {
        code: &'static str,
        message: &'static str,
    },
    Agent(Arc<Execution>),
    Verification(Arc<Verification>),
    Cancelled,
    Closed,
    ShutdownTimeout,
}

impl Error {
    pub fn application(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Application(Arc::new(error))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Graph(message) | Self::Callback(message) => f.write_str(message),
            Self::Runtime { code, message } => write!(f, "{code}: {message}"),
            Self::Application(error) => error.fmt(f),
            Self::Agent(execution) => f.write_str(
                execution
                    .report
                    .agent
                    .as_ref()
                    .and_then(|a| a.error_code)
                    .unwrap_or("Agent failed"),
            ),
            Self::Verification(report) => {
                f.write_str(report.error_code.unwrap_or("Verification failed"))
            }
            Self::Cancelled => f.write_str("Run cancelled"),
            Self::Closed => f.write_str("Session closed"),
            Self::ShutdownTimeout => f.write_str("Session shutdown timed out"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Application(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<Problem> for Error {
    fn from(problem: Problem) -> Self {
        if problem.domain == "graph" || problem.code == "INVALID_GRAPH" {
            Self::Graph(problem.message.into())
        } else {
            Self::Runtime {
                code: problem.code,
                message: problem.message,
            }
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::application(error)
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::application(error)
    }
}
