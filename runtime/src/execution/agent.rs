//! Shared ACP wire types, including for hosts without a confinement driver.
use crate::schema::Schema;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Agent {
    pub prompt: String,
    pub output: Option<OutputRequest>,
    pub transcript: Option<String>,
    #[serde(default)]
    pub require: Vec<String>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
    pub quota_key: Option<String>,
    /// Maximum silence between inbound ACP messages, starting at launch.
    pub inactivity_ms: Option<u32>,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(
    tag = "mode",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum OutputRequest {
    Text { max_bytes: usize },
    Json { max_bytes: usize, schema: Schema },
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(tag = "mode", content = "value", rename_all = "camelCase")]
pub enum AgentOutput {
    Text(String),
    Json(Value),
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Transcript {
    pub id: String,
    pub complete: bool,
}

#[derive(Debug, Default, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cost: Option<Cost>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Cost {
    pub amount: f64,
    pub currency: String,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentOutcome {
    pub launched: bool,
    pub stop_reason: Option<String>,
    pub error_code: Option<&'static str>,
    pub retry_after_ms: Option<u32>,
    pub usage: Usage,
    pub model: Option<String>,
    pub output: Option<AgentOutput>,
    pub transcript: Option<Transcript>,
    pub recording_error: bool,
    pub cleanup_error: bool,
}
