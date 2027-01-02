//! Grant, launch and effective policy types shared by all protocol peers.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    pub executable: PathBuf,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
}

#[derive(Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub root: PathBuf,
    #[serde(rename = "transcriptDirectory")]
    pub transcript_directory: Option<PathBuf>,
    #[serde(rename = "commandDirectory")]
    pub command_directory: Option<PathBuf>,
    #[serde(rename = "maxResultBytes")]
    pub max_result_bytes: Option<usize>,
    #[serde(default)]
    pub writable: bool,
    #[serde(default)]
    pub network: bool,
    pub tool: Option<PathBuf>,
    #[serde(default)]
    pub tools: BTreeMap<String, Tool>,
    #[serde(default)]
    pub inputs: BTreeMap<String, PathBuf>,
    #[serde(default)]
    pub toolchains: BTreeMap<String, PathBuf>,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    #[serde(default)]
    pub services: BTreeMap<String, Service>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Launch {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub directory: Option<PathBuf>,
    pub writable: Option<bool>,
    pub network: Option<bool>,
    pub timeout_ms: Option<u32>,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub toolchains: Vec<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub scratch: bool,
    pub log: Option<String>,
}

impl Launch {
    pub(crate) fn timeout(&self) -> Option<u32> {
        let ms = self.timeout_ms.unwrap_or(super::DEFAULT_TIMEOUT_MS);
        (1..=super::MAX_TIMEOUT_MS).contains(&ms).then_some(ms)
    }

    /// Select a named executable together with its private environment.
    pub fn tool(name: &str, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::new(&format!("/tool/{name}"), args)
    }

    pub fn new(program: &str, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            directory: None,
            writable: None,
            network: None,
            timeout_ms: None,
            inputs: Vec::new(),
            toolchains: Vec::new(),
            evidence: Vec::new(),
            services: Vec::new(),
            scratch: false,
            log: None,
        }
    }
}

#[derive(Debug)]
pub(super) enum Program {
    Tool(String),
    Path(PathBuf),
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Effective {
    #[serde(skip)]
    pub(super) program: Program,
    pub directory: PathBuf,
    pub writable: bool,
    pub network: bool,
    pub timeout_ms: u32,
    pub inputs: Vec<String>,
    pub toolchains: Vec<String>,
    pub evidence: Vec<String>,
    pub services: Vec<String>,
    pub scratch: bool,
}
