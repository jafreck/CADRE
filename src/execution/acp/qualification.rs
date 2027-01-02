//! ACP peer conventions beyond the core protocol.
use serde_json::Value;

pub(super) fn identifies_final_message(init: &Value) -> bool {
    let info = &init["agentInfo"];
    matches!(
        (info["name"].as_str(), info["version"].as_str()),
        (Some("Copilot"), Some("1.0.129")) | (Some("Antigravity ACP Server"), Some("1.6.7"))
    ) || init["agentCapabilities"]["cadreFinalMessage"] == true
}

pub(super) fn cumulative_usage(update: &Value) -> Option<&Value> {
    // `used` is context occupancy, not billable usage. agy reports turn totals
    // before the terminal reply, so retain them even if the turn is cancelled.
    update
        .get("cumulativeUsage")
        .or_else(|| update.pointer("/_meta/antigravity/turnUsage"))
}
