//! Declarative ACP agent profile definitions embedded from the shared `profiles/agents.json` manifest.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use cadre_agent::{AcpLaunchConfig, ToolPolicy};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Raw contents of the shared `profiles/agents.json` manifest embedded at compile time.
pub const RAW_AGENTS_MANIFEST: &str = include_str!("../../../profiles/agents.json");

static EMBEDDED_MANIFEST: OnceLock<AgentProfileManifest> = OnceLock::new();

/// Top-level schema of `profiles/agents.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfileManifest {
    pub schema_version: u32,
    pub profiles: Vec<AgentProfile>,
}

/// Declarative ACP profile definition loaded from `profiles/agents.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfile {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub default_env: BTreeMap<String, String>,
    #[serde(default)]
    pub default_read_roots: Vec<PathBuf>,
    #[serde(default)]
    pub default_session_meta: BTreeMap<String, Value>,
}

/// Optional per-run overrides applied when converting an `AgentProfile` into an `AcpLaunchConfig`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProfileLaunchOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_policy: Option<ToolPolicy>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub extra_read_roots: Vec<PathBuf>,
    #[serde(default)]
    pub extra_write_roots: Vec<PathBuf>,
    #[serde(default)]
    pub deny_write_roots: Vec<PathBuf>,
    #[serde(default)]
    pub session_meta: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_key: Option<String>,
}

impl AgentProfile {
    /// Converts this profile into an `AcpLaunchConfig` targeting `cwd`.
    pub fn to_acp_launch(&self, cwd: impl Into<PathBuf>) -> AcpLaunchConfig {
        let mut launch = AcpLaunchConfig::new(self.command.clone(), cwd);
        launch.args.clone_from(&self.args);
        launch.env.clone_from(&self.default_env);
        launch.extra_read_roots.clone_from(&self.default_read_roots);
        launch.session_meta.clone_from(&self.default_session_meta);
        launch
    }

    /// Converts this profile into an `AcpLaunchConfig` targeting `cwd` and applies `overrides`.
    pub fn to_acp_launch_with(
        &self,
        cwd: impl Into<PathBuf>,
        overrides: ProfileLaunchOverrides,
    ) -> AcpLaunchConfig {
        let mut launch = self.to_acp_launch(cwd);
        if let Some(model) = overrides.model {
            launch.model = Some(model);
        }
        if let Some(effort) = overrides.effort {
            launch.effort = Some(effort);
        }
        if let Some(system_prompt) = overrides.system_prompt {
            launch.system_prompt = Some(system_prompt);
        }
        if let Some(tool_policy) = overrides.tool_policy {
            launch.tool_policy = tool_policy;
        }
        launch.env.extend(overrides.env);
        launch.extra_read_roots.extend(overrides.extra_read_roots);
        launch.extra_write_roots.extend(overrides.extra_write_roots);
        launch.deny_write_roots.extend(overrides.deny_write_roots);
        launch.session_meta.extend(overrides.session_meta);
        if let Some(log_file) = overrides.log_file {
            launch.log_file = Some(log_file);
        }
        if let Some(rate_limit_key) = overrides.rate_limit_key {
            launch.rate_limit_key = Some(rate_limit_key);
        }
        launch
    }
}

/// Parses a custom JSON manifest string into an `AgentProfileManifest`.
pub fn parse_manifest(json: &str) -> Result<AgentProfileManifest, serde_json::Error> {
    serde_json::from_str(json)
}

fn manifest() -> &'static AgentProfileManifest {
    EMBEDDED_MANIFEST.get_or_init(|| {
        parse_manifest(RAW_AGENTS_MANIFEST)
            .expect("embedded profiles/agents.json must be a valid AgentProfileManifest")
    })
}

/// Loads all declarative ACP agent profiles from the embedded manifest.
pub fn load_profiles() -> Vec<AgentProfile> {
    manifest().profiles.clone()
}

/// Looks up a single profile by its unique `id` (e.g. `"claude_acp"`).
pub fn get_profile(id: &str) -> Option<AgentProfile> {
    manifest().profiles.iter().find(|p| p.id == id).cloned()
}

/// Returns the built-in `claude_acp` profile.
pub fn claude_acp() -> AgentProfile {
    get_profile("claude_acp").expect("profiles/agents.json must define claude_acp")
}

/// Returns the built-in `copilot_acp` profile.
pub fn copilot_acp() -> AgentProfile {
    get_profile("copilot_acp").expect("profiles/agents.json must define copilot_acp")
}

/// Returns the built-in `deepseek_acp` profile.
pub fn deepseek_acp() -> AgentProfile {
    get_profile("deepseek_acp").expect("profiles/agents.json must define deepseek_acp")
}

/// Returns the built-in `antigravity_acp` profile.
pub fn antigravity_acp() -> AgentProfile {
    get_profile("antigravity_acp").expect("profiles/agents.json must define antigravity_acp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemars::schema_for;

    #[test]
    fn loads_embedded_manifest_and_all_builtin_profiles() {
        let profiles = load_profiles();
        assert_eq!(profiles.len(), 4);

        let claude = claude_acp();
        assert_eq!(claude.id, "claude_acp");
        assert_eq!(claude.command, "npx");
        assert!(claude.args.iter().any(|a| a.contains("claude-agent-acp")));

        let copilot = copilot_acp();
        assert_eq!(copilot.command, "copilot");
        assert_eq!(copilot.args, vec!["--acp"]);

        let deepseek = deepseek_acp();
        assert_eq!(deepseek.command, "dsh");
        assert_eq!(deepseek.args, vec!["--acp"]);

        let agy = antigravity_acp();
        assert_eq!(agy.command, "agy");
        assert_eq!(agy.args, vec!["--acp"]);

        assert!(get_profile("nonexistent_agent").is_none());
    }

    #[test]
    fn converts_profile_to_acp_launch_with_overrides() {
        let launch = copilot_acp().to_acp_launch_with(
            "/workspace",
            ProfileLaunchOverrides {
                model: Some("gpt-5".to_string()),
                effort: Some("medium".to_string()),
                tool_policy: Some(ToolPolicy {
                    read_only: true,
                    ..ToolPolicy::default()
                }),
                env: BTreeMap::from([("COPILOT_DEBUG".to_string(), "1".to_string())]),
                rate_limit_key: Some("copilot".to_string()),
                ..ProfileLaunchOverrides::default()
            },
        );

        assert_eq!(launch.command, "copilot");
        assert_eq!(launch.args, vec!["--acp"]);
        assert_eq!(launch.cwd, PathBuf::from("/workspace"));
        assert_eq!(launch.model.as_deref(), Some("gpt-5"));
        assert_eq!(launch.effort.as_deref(), Some("medium"));
        assert!(launch.tool_policy.read_only);
        assert_eq!(
            launch.env.get("COPILOT_DEBUG").map(String::as_str),
            Some("1")
        );
        assert_eq!(launch.rate_limit_key.as_deref(), Some("copilot"));
    }

    #[test]
    fn profile_types_generate_json_schemas() {
        let s1 = serde_json::to_value(schema_for!(AgentProfileManifest)).unwrap();
        assert!(s1["properties"]["schemaVersion"].is_object());
        assert!(s1["properties"]["profiles"].is_object());

        let s2 = serde_json::to_value(schema_for!(AgentProfile)).unwrap();
        assert!(s2["properties"]["displayName"].is_object());
        assert!(s2["properties"]["defaultSessionMeta"].is_object());
    }
}
