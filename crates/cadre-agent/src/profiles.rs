//! Thin ACP launch profiles (`copilot`, `antigravity`, `deepseek`, `generic_acp`).
//!
//! Each profile translates backend-specific CLI flags, auth seeding, and ACP `_meta`
//! extensions into an [`AcpLaunchConfig`] executed by [`AcpClient`] over `Sandbox::spawn()`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use cadre_sandbox::{ScratchFile, TimeoutPolicy};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::acp::{AcpClient, AcpLaunchConfig, SystemPromptDelivery};
use crate::error::AgentError;
use crate::types::{
    AdapterRuntime, AgentAdapter, AgentEffort, AgentErrorKind, AgentRequest, AgentResponse,
    BoxAgentFuture, PreparedLaunch, extract_mcp_loopback_ports,
};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const AUTH_CMD_TIMEOUT: Duration = Duration::from_secs(5);

const ANTIGRAVITY_UNIFIED_SESSION_REL: &str = ".gemini/antigravity-unified-session";
const ANTIGRAVITY_UNIFIED_TOKEN_REL: &str =
    ".gemini/antigravity-cli/antigravity-oauth-token-unified";
const ANTIGRAVITY_LEGACY_TOKEN_REL: &str = ".gemini/antigravity-cli/antigravity-oauth-token";
const GO_KEYRING_BASE64_PREFIX: &str = "go-keyring-base64:";

/// Custom async token resolver for deterministic testing.
pub type AuthTokenResolver = Arc<dyn Fn() -> BoxAgentFuture<'static, Option<String>> + Send + Sync>;

/// Antigravity OAuth session payload seeded into sandbox scratch `HOME`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityAuthSeed {
    /// Whether the host uses the unified Antigravity session format.
    pub unified_session: bool,
    /// Serialized OAuth token JSON.
    pub token_json: String,
}

/// Custom async Antigravity auth resolver for deterministic testing.
pub type AntigravityAuthResolver =
    Arc<dyn Fn() -> BoxAgentFuture<'static, Option<AntigravityAuthSeed>> + Send + Sync>;

fn default_timeout_policy(timeout_ms: Option<u64>) -> TimeoutPolicy {
    TimeoutPolicy {
        total: Some(Duration::from_millis(
            timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
        )),
        inactivity: None,
        progress: None,
    }
}

/// Decode a `go-keyring-base64:` secret payload (used by Antigravity on macOS Keychain).
pub fn decode_go_keyring_secret(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(encoded) = trimmed.strip_prefix(GO_KEYRING_BASE64_PREFIX) {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .ok()?;
        let decoded = String::from_utf8(bytes).ok()?;
        let s = decoded.trim();
        (!s.is_empty()).then(|| s.to_owned())
    } else {
        Some(trimmed.to_owned())
    }
}

fn host_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

// ============================================================================
// Generic ACP Profile
// ============================================================================

/// Configuration for [`GenericAcpAdapter`] (`gemini --acp`, `claude-agent-acp`,
/// Codex, or custom fake ACP test servers).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenericAcpOptions {
    /// Logical adapter name (defaults to `"acp"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Executable command to launch inside `Sandbox::spawn()`.
    pub command: String,
    /// Arguments passed to `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Default model when `request.model` is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Default reasoning effort when `request.effort` is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<AgentEffort>,
    /// Default timeout in milliseconds (default: `120_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Extra environment variables forwarded to the ACP process.
    #[serde(default)]
    pub env: BTreeMap<String, Option<String>>,
    /// Extra read-only roots granted inside OS confinement.
    #[serde(default)]
    pub extra_readable_roots: Vec<PathBuf>,
    /// Allow arbitrary local loopback connections in `NetworkPolicy::Online`.
    #[serde(default)]
    pub allow_local_loopback: bool,
    /// Static `_meta` object merged into `session/new`.
    #[serde(default)]
    pub session_meta: Map<String, Value>,
    /// Never fall back to heuristic plain-text usage parsing.
    #[serde(default)]
    pub structured_usage_only: bool,
}

/// Generic ACP adapter driving any ACP v1 compliant CLI executable over `Sandbox::spawn()`.
#[derive(Debug, Clone)]
pub struct GenericAcpAdapter {
    name: String,
    options: GenericAcpOptions,
}

impl GenericAcpAdapter {
    /// Construct a new [`GenericAcpAdapter`].
    pub fn new(options: GenericAcpOptions) -> Result<Self, AgentError> {
        if options.command.trim().is_empty() {
            return Err(AgentError::InvalidConfig(
                "generic ACP adapter requires a non-empty command".to_owned(),
            ));
        }
        let name = options
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("acp")
            .to_owned();
        Ok(Self { name, options })
    }

    fn build_launch(&self) -> AcpLaunchConfig {
        AcpLaunchConfig {
            adapter_name: self.name.clone(),
            command: self.options.command.clone(),
            args: self.options.args.clone(),
            env: self.options.env.clone(),
            scratch_files: Vec::new(),
            extra_readable_roots: self.options.extra_readable_roots.clone(),
            allow_local_loopback: self.options.allow_local_loopback,
            default_model: self.options.model.clone(),
            default_effort: self.options.effort,
            default_context_tier: None,
            session_meta: self.options.session_meta.clone(),
            system_prompt_delivery: SystemPromptDelivery::AutoOrPrepend,
            default_timeout: Some(default_timeout_policy(self.options.timeout_ms)),
            structured_usage_only: self.options.structured_usage_only,
        }
    }
}

impl AgentAdapter for GenericAcpAdapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn default_model(&self) -> Option<&str> {
        self.options.model.as_deref()
    }

    fn prepare_launch<'a>(
        &'a self,
        request: &'a AgentRequest,
        _confined: bool,
    ) -> BoxAgentFuture<'a, Result<PreparedLaunch, AgentError>> {
        Box::pin(async move {
            let launch = self.build_launch();
            let ports = extract_mcp_loopback_ports(&request.mcp_servers);
            Ok(launch.to_prepared_launch(request, ports))
        })
    }

    fn invoke<'a>(
        &'a self,
        request: &'a AgentRequest,
        runtime: AdapterRuntime,
    ) -> BoxAgentFuture<'a, Result<AgentResponse, AgentError>> {
        Box::pin(async move {
            let launch = self.build_launch();
            AcpClient::execute(&launch, request, runtime).await
        })
    }
}

/// Construct a generic ACP adapter for arbitrary ACP commands (`gemini --acp`,
/// `claude-agent-acp`, Codex, custom fake ACP test servers, etc.).
pub fn generic_acp(options: GenericAcpOptions) -> Result<GenericAcpAdapter, AgentError> {
    GenericAcpAdapter::new(options)
}

// ============================================================================
// GitHub Copilot ACP Profile (`copilot --acp --stdio`)
// ============================================================================

/// Options for [`CopilotAcpAdapter`] (`copilot --acp --stdio`).
#[derive(Clone, Default)]
pub struct CopilotProfileOptions {
    /// CLI executable (default: `"copilot"`).
    pub cli_command: Option<String>,
    /// Default model override.
    pub model: Option<String>,
    /// Default reasoning effort.
    pub effort: Option<AgentEffort>,
    /// Default context tier (`contextTier` config option).
    pub context_tier: Option<String>,
    /// Default timeout in milliseconds (default: `120_000`).
    pub timeout_ms: Option<u64>,
    /// Pass `--no-custom-instructions` prompt-hygiene flag.
    pub no_custom_instructions: bool,
    /// Pass `--disable-builtin-mcps` prompt-hygiene flag.
    pub disable_builtin_mcps: bool,
    /// Optional explicit `--tools` list (empty `Some(vec![])` passes `--tools ""`).
    pub tools: Option<Vec<String>>,
    /// Never fall back to plain-text usage estimation.
    pub structured_usage_only: bool,
    /// Additional CLI arguments appended before `--acp --stdio`.
    pub extra_args: Vec<String>,
    /// Optional auth token resolver override (defaults to `COPILOT_GITHUB_TOKEN` -> `gh auth token`).
    pub resolve_auth_token: Option<AuthTokenResolver>,
}

impl fmt::Debug for CopilotProfileOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CopilotProfileOptions")
            .field("cli_command", &self.cli_command)
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("context_tier", &self.context_tier)
            .field("timeout_ms", &self.timeout_ms)
            .field("no_custom_instructions", &self.no_custom_instructions)
            .field("disable_builtin_mcps", &self.disable_builtin_mcps)
            .field("tools", &self.tools)
            .field("structured_usage_only", &self.structured_usage_only)
            .field("extra_args", &self.extra_args)
            .field("has_resolve_auth_token", &self.resolve_auth_token.is_some())
            .finish()
    }
}

/// Built-in GitHub Copilot ACP adapter (`copilot --acp --stdio`).
pub struct CopilotAcpAdapter {
    cli_command: String,
    options: CopilotProfileOptions,
    cached_token: Mutex<Option<String>>,
}

impl fmt::Debug for CopilotAcpAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CopilotAcpAdapter")
            .field("cli_command", &self.cli_command)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl CopilotAcpAdapter {
    /// Construct a new [`CopilotAcpAdapter`].
    pub fn new(options: CopilotProfileOptions) -> Self {
        let cli_command = options
            .cli_command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("copilot")
            .to_owned();
        Self {
            cli_command,
            options,
            cached_token: Mutex::new(None),
        }
    }

    async fn resolve_auth_token(&self) -> Option<String> {
        if let Some(ref resolver) = self.options.resolve_auth_token {
            return resolver().await;
        }
        if let Ok(token) = std::env::var("COPILOT_GITHUB_TOKEN") {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        {
            let guard = self.cached_token.lock().await;
            if let Some(ref tok) = *guard {
                return Some(tok.clone());
            }
        }

        let resolved = tokio::time::timeout(
            AUTH_CMD_TIMEOUT,
            Command::new("gh").args(["auth", "token"]).output(),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

        if let Some(ref tok) = resolved {
            *self.cached_token.lock().await = Some(tok.clone());
        }
        resolved
    }

    async fn build_launch(&self, request: &AgentRequest) -> AcpLaunchConfig {
        let mut args = self.options.extra_args.clone();
        args.push("--acp".to_owned());
        args.push("--stdio".to_owned());
        if self.options.no_custom_instructions {
            args.push("--no-custom-instructions".to_owned());
        }
        if self.options.disable_builtin_mcps {
            args.push("--disable-builtin-mcps".to_owned());
        }
        if let Some(ref tools) = self.options.tools {
            args.push("--tools".to_owned());
            args.push(tools.join(","));
        }

        let mut env = BTreeMap::new();
        if !request.env.contains_key("COPILOT_GITHUB_TOKEN")
            && let Some(token) = self.resolve_auth_token().await
        {
            env.insert("COPILOT_GITHUB_TOKEN".to_owned(), Some(token));
        }

        let mut session_meta = Map::new();
        session_meta.insert(
            "github.com/copilot".to_owned(),
            json!({ "interactive": false }),
        );

        AcpLaunchConfig {
            adapter_name: "copilot".to_owned(),
            command: self.cli_command.clone(),
            args,
            env,
            scratch_files: Vec::new(),
            extra_readable_roots: Vec::new(),
            allow_local_loopback: false,
            default_model: self.options.model.clone(),
            default_effort: self.options.effort,
            default_context_tier: self.options.context_tier.clone(),
            session_meta,
            system_prompt_delivery: SystemPromptDelivery::AutoOrPrepend,
            default_timeout: Some(default_timeout_policy(self.options.timeout_ms)),
            structured_usage_only: self.options.structured_usage_only,
        }
    }
}

impl AgentAdapter for CopilotAcpAdapter {
    fn name(&self) -> &'static str {
        "copilot"
    }

    fn default_model(&self) -> Option<&str> {
        self.options.model.as_deref()
    }

    fn prepare_launch<'a>(
        &'a self,
        request: &'a AgentRequest,
        _confined: bool,
    ) -> BoxAgentFuture<'a, Result<PreparedLaunch, AgentError>> {
        Box::pin(async move {
            let launch = self.build_launch(request).await;
            let ports = extract_mcp_loopback_ports(&request.mcp_servers);
            Ok(launch.to_prepared_launch(request, ports))
        })
    }

    fn invoke<'a>(
        &'a self,
        request: &'a AgentRequest,
        runtime: AdapterRuntime,
    ) -> BoxAgentFuture<'a, Result<AgentResponse, AgentError>> {
        Box::pin(async move {
            let launch = self.build_launch(request).await;
            let resp = AcpClient::execute(&launch, request, runtime).await?;
            if !resp.ok
                && resp
                    .error
                    .as_ref()
                    .is_some_and(|e| e.kind == AgentErrorKind::Auth)
            {
                *self.cached_token.lock().await = None;
            }
            Ok(resp)
        })
    }
}

/// Construct the built-in GitHub Copilot ACP adapter (`copilot --acp --stdio`).
pub fn copilot(options: CopilotProfileOptions) -> CopilotAcpAdapter {
    CopilotAcpAdapter::new(options)
}

// ============================================================================
// Google Antigravity ACP Profile (`agy acp --stdio`)
// ============================================================================

/// Options for [`AntigravityAcpAdapter`] (`agy acp --stdio`).
#[derive(Clone, Default)]
pub struct AntigravityProfileOptions {
    /// CLI executable (default: `"agy"`).
    pub cli_command: Option<String>,
    /// Default model override.
    pub model: Option<String>,
    /// Default reasoning effort.
    pub effort: Option<AgentEffort>,
    /// Default context tier (`contextTier` config option).
    pub context_tier: Option<String>,
    /// Default timeout in milliseconds (default: `120_000`).
    pub timeout_ms: Option<u64>,
    /// Never fall back to plain-text usage estimation.
    pub structured_usage_only: bool,
    /// Additional CLI arguments passed after `acp --stdio`.
    pub extra_args: Vec<String>,
    /// Optional auth seed resolver override for deterministic testing.
    pub resolve_auth: Option<AntigravityAuthResolver>,
}

impl fmt::Debug for AntigravityProfileOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AntigravityProfileOptions")
            .field("cli_command", &self.cli_command)
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("context_tier", &self.context_tier)
            .field("timeout_ms", &self.timeout_ms)
            .field("structured_usage_only", &self.structured_usage_only)
            .field("extra_args", &self.extra_args)
            .field("has_resolve_auth", &self.resolve_auth.is_some())
            .finish()
    }
}

/// Built-in Google Antigravity ACP adapter (`agy acp --stdio`).
pub struct AntigravityAcpAdapter {
    cli_command: String,
    options: AntigravityProfileOptions,
    cached_auth: Mutex<Option<AntigravityAuthSeed>>,
}

impl fmt::Debug for AntigravityAcpAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AntigravityAcpAdapter")
            .field("cli_command", &self.cli_command)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

async fn read_non_empty_file(path: &Path) -> Option<String> {
    let text = tokio::fs::read_to_string(path).await.ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

impl AntigravityAcpAdapter {
    /// Construct a new [`AntigravityAcpAdapter`].
    pub fn new(options: AntigravityProfileOptions) -> Self {
        let cli_command = options
            .cli_command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("agy")
            .to_owned();
        Self {
            cli_command,
            options,
            cached_auth: Mutex::new(None),
        }
    }

    async fn resolve_host_auth(&self) -> Option<AntigravityAuthSeed> {
        if let Some(ref resolver) = self.options.resolve_auth {
            return resolver().await;
        }
        {
            let guard = self.cached_auth.lock().await;
            if let Some(ref seed) = *guard {
                return Some(seed.clone());
            }
        }

        let host_home = host_home_dir()?;
        let host_unified = tokio::fs::metadata(host_home.join(ANTIGRAVITY_UNIFIED_SESSION_REL))
            .await
            .is_ok();
        let file_candidates: [(&str, bool); 2] = if host_unified {
            [
                (ANTIGRAVITY_UNIFIED_TOKEN_REL, true),
                (ANTIGRAVITY_LEGACY_TOKEN_REL, false),
            ]
        } else {
            [
                (ANTIGRAVITY_LEGACY_TOKEN_REL, false),
                (ANTIGRAVITY_UNIFIED_TOKEN_REL, true),
            ]
        };
        for (rel_path, unified_session) in file_candidates {
            if let Some(token_json) = read_non_empty_file(&host_home.join(rel_path)).await {
                let seed = AntigravityAuthSeed {
                    unified_session,
                    token_json,
                };
                *self.cached_auth.lock().await = Some(seed.clone());
                return Some(seed);
            }
        }

        #[cfg(target_os = "macos")]
        {
            let accounts: [(&str, bool); 2] = if host_unified {
                [("antigravity-unified", true), ("antigravity", false)]
            } else {
                [("antigravity", false), ("antigravity-unified", true)]
            };
            for (account, unified_session) in accounts {
                let out = tokio::time::timeout(
                    AUTH_CMD_TIMEOUT,
                    Command::new("/usr/bin/security")
                        .args(["find-generic-password", "-s", "gemini", "-a", account, "-w"])
                        .output(),
                )
                .await
                .ok()
                .and_then(Result::ok);
                if let Some(out) = out
                    && out.status.success()
                    && let Ok(stdout) = String::from_utf8(out.stdout)
                    && let Some(token_json) = decode_go_keyring_secret(&stdout)
                {
                    let seed = AntigravityAuthSeed {
                        unified_session,
                        token_json,
                    };
                    *self.cached_auth.lock().await = Some(seed.clone());
                    return Some(seed);
                }
            }
        }

        None
    }

    async fn build_launch(&self, request: &AgentRequest, confined: bool) -> AcpLaunchConfig {
        let mut args = vec!["acp".to_owned(), "--stdio".to_owned()];
        args.extend(self.options.extra_args.iter().cloned());

        let mut env = BTreeMap::new();
        if !request.env.contains_key("GEMINI_API_KEY")
            && let Ok(key) = std::env::var("GEMINI_API_KEY")
            && !key.trim().is_empty()
        {
            env.insert("GEMINI_API_KEY".to_owned(), Some(key));
        }

        let has_api_key = request
            .env
            .get("GEMINI_API_KEY")
            .and_then(Option::as_deref)
            .is_some_and(|s| !s.trim().is_empty())
            || env.contains_key("GEMINI_API_KEY");

        let mut scratch_files = Vec::new();
        if confined
            && !has_api_key
            && let Some(seed) = self.resolve_host_auth().await
        {
            if seed.unified_session {
                scratch_files.push(ScratchFile {
                    relative_path: ANTIGRAVITY_UNIFIED_SESSION_REL.to_owned(),
                    content: String::new(),
                });
                scratch_files.push(ScratchFile {
                    relative_path: ANTIGRAVITY_UNIFIED_TOKEN_REL.to_owned(),
                    content: seed.token_json,
                });
            } else {
                scratch_files.push(ScratchFile {
                    relative_path: ANTIGRAVITY_LEGACY_TOKEN_REL.to_owned(),
                    content: seed.token_json,
                });
            }
        }

        AcpLaunchConfig {
            adapter_name: "antigravity".to_owned(),
            command: self.cli_command.clone(),
            args,
            env,
            scratch_files,
            extra_readable_roots: Vec::new(),
            allow_local_loopback: true,
            default_model: self.options.model.clone(),
            default_effort: self.options.effort,
            default_context_tier: self.options.context_tier.clone(),
            session_meta: Map::new(),
            system_prompt_delivery: SystemPromptDelivery::AntigravityMetaAppend,
            default_timeout: Some(default_timeout_policy(self.options.timeout_ms)),
            structured_usage_only: self.options.structured_usage_only,
        }
    }
}

impl AgentAdapter for AntigravityAcpAdapter {
    fn name(&self) -> &'static str {
        "antigravity"
    }

    fn default_model(&self) -> Option<&str> {
        self.options.model.as_deref()
    }

    fn prepare_launch<'a>(
        &'a self,
        request: &'a AgentRequest,
        confined: bool,
    ) -> BoxAgentFuture<'a, Result<PreparedLaunch, AgentError>> {
        Box::pin(async move {
            let launch = self.build_launch(request, confined).await;
            let ports = extract_mcp_loopback_ports(&request.mcp_servers);
            Ok(launch.to_prepared_launch(request, ports))
        })
    }

    fn invoke<'a>(
        &'a self,
        request: &'a AgentRequest,
        runtime: AdapterRuntime,
    ) -> BoxAgentFuture<'a, Result<AgentResponse, AgentError>> {
        Box::pin(async move {
            let launch = self.build_launch(request, runtime.sandbox.confined()).await;
            let resp = AcpClient::execute(&launch, request, runtime).await?;
            if !resp.ok
                && resp
                    .error
                    .as_ref()
                    .is_some_and(|e| e.kind == AgentErrorKind::Auth)
            {
                *self.cached_auth.lock().await = None;
            }
            Ok(resp)
        })
    }
}

/// Construct the built-in Google Antigravity ACP adapter (`agy acp --stdio`).
pub fn antigravity(options: AntigravityProfileOptions) -> AntigravityAcpAdapter {
    AntigravityAcpAdapter::new(options)
}

// ============================================================================
// DeepSeek Harness ACP Profile (`dsh --profile acp`)
// ============================================================================

/// Options for [`DeepSeekAcpAdapter`] (`dsh --profile acp`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepSeekProfileOptions {
    /// CLI executable (default: `"dsh"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_command: Option<String>,
    /// `dsh` profile name (default: `"acp"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Optional `--patch` file path forwarded to `dsh` (and mounted read-only in confinement).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_path: Option<PathBuf>,
    /// Default model override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Default reasoning effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<AgentEffort>,
    /// Default timeout in milliseconds (default: `120_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Never fall back to plain-text usage estimation.
    #[serde(default)]
    pub structured_usage_only: bool,
    /// Additional CLI arguments passed after `--profile <profile>`.
    #[serde(default)]
    pub extra_args: Vec<String>,
}

/// Built-in `DeepSeek` Harness ACP adapter (`dsh --profile acp`).
#[derive(Debug, Clone)]
pub struct DeepSeekAcpAdapter {
    cli_command: String,
    profile: String,
    options: DeepSeekProfileOptions,
}

impl DeepSeekAcpAdapter {
    /// Construct a new [`DeepSeekAcpAdapter`].
    pub fn new(options: DeepSeekProfileOptions) -> Self {
        let cli_command = options
            .cli_command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("dsh")
            .to_owned();
        let profile = options
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("acp")
            .to_owned();
        Self {
            cli_command,
            profile,
            options,
        }
    }

    fn build_launch(&self, request: &AgentRequest) -> AcpLaunchConfig {
        let mut args = vec!["--profile".to_owned(), self.profile.clone()];
        let mut extra_readable_roots = Vec::new();

        let patch_path = request
            .provider_options
            .get("patchPath")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .or_else(|| self.options.patch_path.clone());
        if let Some(ref patch) = patch_path {
            args.push("--patch".to_owned());
            args.push(patch.to_string_lossy().into_owned());
            let resolved_patch = if patch.is_absolute() {
                patch.clone()
            } else {
                request.cwd.join(patch)
            };
            if let Some(parent) = resolved_patch.parent()
                && !parent.as_os_str().is_empty()
            {
                extra_readable_roots.push(parent.to_path_buf());
            }
        }
        args.extend(self.options.extra_args.iter().cloned());

        let mut env = BTreeMap::new();
        if !request.env.contains_key("DEEPSEEK_API_KEY")
            && let Ok(key) = std::env::var("DEEPSEEK_API_KEY")
            && !key.trim().is_empty()
        {
            env.insert("DEEPSEEK_API_KEY".to_owned(), Some(key));
        }

        AcpLaunchConfig {
            adapter_name: "deepseek".to_owned(),
            command: self.cli_command.clone(),
            args,
            env,
            scratch_files: Vec::new(),
            extra_readable_roots,
            allow_local_loopback: false,
            default_model: self.options.model.clone(),
            default_effort: self.options.effort,
            default_context_tier: None,
            session_meta: Map::new(),
            system_prompt_delivery: SystemPromptDelivery::AutoOrPrepend,
            default_timeout: Some(default_timeout_policy(self.options.timeout_ms)),
            structured_usage_only: self.options.structured_usage_only,
        }
    }
}

impl AgentAdapter for DeepSeekAcpAdapter {
    fn name(&self) -> &'static str {
        "deepseek"
    }

    fn default_model(&self) -> Option<&str> {
        self.options.model.as_deref()
    }

    fn prepare_launch<'a>(
        &'a self,
        request: &'a AgentRequest,
        _confined: bool,
    ) -> BoxAgentFuture<'a, Result<PreparedLaunch, AgentError>> {
        Box::pin(async move {
            let launch = self.build_launch(request);
            let ports = extract_mcp_loopback_ports(&request.mcp_servers);
            Ok(launch.to_prepared_launch(request, ports))
        })
    }

    fn invoke<'a>(
        &'a self,
        request: &'a AgentRequest,
        runtime: AdapterRuntime,
    ) -> BoxAgentFuture<'a, Result<AgentResponse, AgentError>> {
        Box::pin(async move {
            let launch = self.build_launch(request);
            AcpClient::execute(&launch, request, runtime).await
        })
    }
}

/// Construct the built-in `DeepSeek` Harness ACP adapter (`dsh --profile acp`).
pub fn deepseek(options: DeepSeekProfileOptions) -> DeepSeekAcpAdapter {
    DeepSeekAcpAdapter::new(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_go_keyring_base64_and_plain_secrets() {
        let encoded = format!(
            "{GO_KEYRING_BASE64_PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode(r#"{"access_token":"abc"}"#)
        );
        assert_eq!(
            decode_go_keyring_secret(&encoded).as_deref(),
            Some(r#"{"access_token":"abc"}"#)
        );
        assert_eq!(
            decode_go_keyring_secret(r#"{"plain":true}"#).as_deref(),
            Some(r#"{"plain":true}"#)
        );
        assert_eq!(decode_go_keyring_secret("   "), None);
    }

    #[tokio::test]
    async fn copilot_profile_builds_acp_flags_and_seeds_auth_token() {
        let adapter = copilot(CopilotProfileOptions {
            no_custom_instructions: true,
            disable_builtin_mcps: true,
            tools: Some(vec!["read".into(), "write".into()]),
            resolve_auth_token: Some(Arc::new(|| Box::pin(async { Some("gho_secret".into()) }))),
            ..Default::default()
        });
        let req = AgentRequest::new("hello", "/tmp/work");
        let launch = adapter.prepare_launch(&req, true).await.unwrap();
        assert_eq!(launch.command, "copilot");
        assert_eq!(
            launch.args,
            vec![
                "--acp",
                "--stdio",
                "--no-custom-instructions",
                "--disable-builtin-mcps",
                "--tools",
                "read,write"
            ]
        );
        assert_eq!(
            launch
                .env
                .get("COPILOT_GITHUB_TOKEN")
                .and_then(Option::as_deref),
            Some("gho_secret")
        );
    }

    #[tokio::test]
    async fn antigravity_profile_seeds_scratch_home_auth() {
        let adapter = antigravity(AntigravityProfileOptions {
            resolve_auth: Some(Arc::new(|| {
                Box::pin(async {
                    Some(AntigravityAuthSeed {
                        unified_session: true,
                        token_json: r#"{"token":"xyz"}"#.into(),
                    })
                })
            })),
            ..Default::default()
        });
        let req = AgentRequest::new("hello", "/tmp/work");
        let launch = adapter.prepare_launch(&req, true).await.unwrap();
        assert_eq!(launch.command, "agy");
        assert_eq!(launch.args, vec!["acp", "--stdio"]);
        assert!(launch.allow_local_loopback);
        assert_eq!(launch.scratch_files.len(), 2);
        assert_eq!(
            launch.scratch_files[0].relative_path,
            ANTIGRAVITY_UNIFIED_SESSION_REL
        );
        assert_eq!(
            launch.scratch_files[1].relative_path,
            ANTIGRAVITY_UNIFIED_TOKEN_REL
        );
    }

    #[tokio::test]
    async fn deepseek_profile_forwards_patch_flag_and_readable_parent() {
        let adapter = deepseek(DeepSeekProfileOptions {
            patch_path: Some(PathBuf::from("/tmp/dsh-cfg/patch.yml")),
            ..Default::default()
        });
        let req = AgentRequest::new("hello", "/tmp/work");
        let launch = adapter.prepare_launch(&req, true).await.unwrap();
        assert_eq!(launch.command, "dsh");
        assert_eq!(
            launch.args,
            vec!["--profile", "acp", "--patch", "/tmp/dsh-cfg/patch.yml"]
        );
        assert!(
            launch
                .readable_roots
                .contains(&PathBuf::from("/tmp/dsh-cfg"))
        );

        // Relative patchPath resolves against request.cwd and never inserts empty PathBuf.
        let rel_adapter = deepseek(DeepSeekProfileOptions {
            patch_path: Some(PathBuf::from("patch.yml")),
            ..Default::default()
        });
        let rel_launch = rel_adapter.prepare_launch(&req, true).await.unwrap();
        assert!(
            rel_launch
                .readable_roots
                .contains(&PathBuf::from("/tmp/work"))
        );
        assert!(
            rel_launch
                .readable_roots
                .iter()
                .all(|p| !p.as_os_str().is_empty())
        );
    }
}
