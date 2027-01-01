//! Python `PyO3` (`abi3-py310`) native bindings for CADRE core crates.

pub mod agent;
pub mod cancel;
pub mod error;
pub mod graph;
pub mod json;
pub mod runtime;
pub mod sandbox;
pub mod workspace;

use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::cancel::PyCancelToken;

/// Crate version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Return version and feature metadata for the loaded CADRE native extension.
#[pyfunction]
fn native_info(py: Python<'_>) -> PyResult<Py<PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("version", VERSION)?;
    dict.set_item("sandboxVersion", cadre_sandbox::crate_version())?;
    dict.set_item("workspaceVersion", cadre_workspace::crate_version())?;
    dict.set_item("agentVersion", cadre_agent::crate_version())?;
    dict.set_item("graphVersion", cadre_graph::crate_version())?;
    dict.set_item("dockerEnabled", cadre_sandbox::DOCKER_FEATURE_ENABLED)?;
    Ok(dict.unbind())
}

/// CADRE Python native module (`cadre._native`).
#[pymodule(name = "_native")]
fn native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("VERSION", VERSION)?;
    m.add_function(wrap_pyfunction!(native_info, m)?)?;
    m.add_class::<PyCancelToken>()?;
    sandbox::register(m)?;
    workspace::register(m)?;
    graph::register(m)?;
    agent::register(m)?;
    Ok(())
}
