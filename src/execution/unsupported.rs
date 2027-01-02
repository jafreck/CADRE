//! No platform driver: there is no way to obtain an execution grant.
use super::{Agent, Effective, Execution, Launch, Policy, Report};
use std::io;
use std::sync::Arc;
use tokio::sync::oneshot;

pub enum Sandbox {}

impl Sandbox {
    pub fn new(_: Policy) -> io::Result<Arc<Self>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "confinement is unavailable on this platform",
        ))
    }

    pub fn resolve(&self, _: &Launch) -> io::Result<Effective> {
        match *self {}
    }

    pub async fn verify(&self) -> io::Result<Report> {
        match *self {}
    }

    pub(crate) async fn verify_with_timeout(
        &self,
        _: u32,
        _: Option<oneshot::Receiver<()>>,
    ) -> io::Result<Report> {
        match *self {}
    }

    pub async fn exec(&self, _: Launch, _: Option<oneshot::Receiver<()>>) -> io::Result<Execution> {
        match *self {}
    }

    pub async fn agent(
        &self,
        _: Launch,
        _: Agent,
        _: Option<oneshot::Receiver<()>>,
    ) -> io::Result<Execution> {
        match *self {}
    }
}
