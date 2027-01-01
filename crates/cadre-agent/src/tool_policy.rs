use crate::types::ToolPolicy;

/// High-level semantic category inferred for an ACP tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCategory {
    Shell,
    Write,
    Delegate,
    Read,
    Other,
}

/// Deterministic outcome of evaluating a tool request against a `ToolPolicy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyDecision {
    pub allowed: bool,
    pub category: ToolCategory,
    pub reason: String,
}

/// An option presented by an ACP `session/request_permission` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionOption {
    pub option_id: String,
    pub kind: Option<String>,
    pub name: Option<String>,
}

impl ToolPolicy {
    /// Evaluates whether a tool call with `tool_name` and optional ACP `kind` is allowed.
    ///
    /// Rule precedence:
    /// 1. Explicit `deny` list always wins.
    /// 2. `read_only: true` strictly denies `Shell` and `Write` tools.
    /// 3. Category toggles (`shell`, `write`, `delegate`) when set to `Some(false)`.
    /// 4. Explicit `allow` list (if non-empty, tool must match at least one pattern).
    /// 5. Allowed by default.
    pub fn evaluate(&self, tool_name: &str, kind: Option<&str>) -> PolicyDecision {
        let category = classify_tool(tool_name, kind);

        if let Some(pattern) = find_matching_pattern(&self.deny, tool_name, kind) {
            return PolicyDecision {
                allowed: false,
                category,
                reason: format!("denied by explicit deny rule '{pattern}'"),
            };
        }

        if self.read_only && matches!(category, ToolCategory::Shell | ToolCategory::Write) {
            return PolicyDecision {
                allowed: false,
                category,
                reason: format!("denied by readOnly policy ({category:?} tool)"),
            };
        }

        match category {
            ToolCategory::Shell if self.shell == Some(false) => {
                return PolicyDecision {
                    allowed: false,
                    category,
                    reason: "denied by toolPolicy.shell = false".to_string(),
                };
            }
            ToolCategory::Write if self.write == Some(false) => {
                return PolicyDecision {
                    allowed: false,
                    category,
                    reason: "denied by toolPolicy.write = false".to_string(),
                };
            }
            ToolCategory::Delegate if self.delegate == Some(false) => {
                return PolicyDecision {
                    allowed: false,
                    category,
                    reason: "denied by toolPolicy.delegate = false".to_string(),
                };
            }
            _ => {}
        }

        if !self.allow.is_empty() {
            if let Some(pattern) = find_matching_pattern(&self.allow, tool_name, kind) {
                return PolicyDecision {
                    allowed: true,
                    category,
                    reason: format!("allowed by explicit allow rule '{pattern}'"),
                };
            }
            return PolicyDecision {
                allowed: false,
                category,
                reason: "denied: tool did not match any entry in toolPolicy.allow".to_string(),
            };
        }

        PolicyDecision {
            allowed: true,
            category,
            reason: "allowed by default policy".to_string(),
        }
    }
}

/// Selects the best ACP permission `optionId` matching an `allowed` decision.
///
/// Returns `None` if no matching option is present (the caller should then reply with
/// `outcome: "cancelled"`).
pub fn select_permission_option(options: &[PermissionOption], allowed: bool) -> Option<&str> {
    let preferred_kinds: &[&str] = if allowed {
        &["allow_once", "allow_always", "allow"]
    } else {
        &["reject_once", "reject_always", "reject", "deny"]
    };

    for target in preferred_kinds {
        if let Some(opt) = options.iter().find(|opt| {
            opt.kind
                .as_deref()
                .is_some_and(|k| k.eq_ignore_ascii_case(target))
        }) {
            return Some(opt.option_id.as_str());
        }
    }

    // Fallback: prefix match on kind or optionId/name.
    let prefixes: &[&str] = if allowed {
        &["allow", "approve", "accept"]
    } else {
        &["reject", "deny", "decline", "refuse"]
    };

    for prefix in prefixes {
        if let Some(opt) = options.iter().find(|opt| {
            let kind_match = opt
                .kind
                .as_deref()
                .is_some_and(|k| k.to_ascii_lowercase().starts_with(prefix));
            let id_match = opt.option_id.to_ascii_lowercase().starts_with(prefix);
            kind_match || id_match
        }) {
            return Some(opt.option_id.as_str());
        }
    }

    None
}

/// Classifies a tool into a semantic `ToolCategory` using ACP `kind` first and
/// normalized tool name heuristics second.
pub fn classify_tool(tool_name: &str, kind: Option<&str>) -> ToolCategory {
    if let Some(raw_kind) = kind {
        let k = raw_kind.trim().to_ascii_lowercase();
        match k.as_str() {
            "execute" | "exec" | "shell" | "terminal" | "command" => return ToolCategory::Shell,
            "edit" | "write" | "delete" | "move" | "create" | "patch" | "modify" => {
                return ToolCategory::Write;
            }
            "delegate" | "subagent" | "task" | "agent" => return ToolCategory::Delegate,
            "read" | "search" | "think" | "fetch" | "list" => return ToolCategory::Read,
            _ => {}
        }
    }

    let normalized = normalize_identifier(tool_name);
    if normalized.is_empty() {
        return ToolCategory::Other;
    }

    let tokens: Vec<&str> = normalized.split('_').filter(|t| !t.is_empty()).collect();

    if is_shell_name(&normalized, &tokens) {
        return ToolCategory::Shell;
    }
    if is_write_name(&normalized, &tokens) {
        return ToolCategory::Write;
    }
    if is_delegate_name(&normalized, &tokens) {
        return ToolCategory::Delegate;
    }
    if is_read_name(&normalized, &tokens) {
        return ToolCategory::Read;
    }

    ToolCategory::Other
}

fn normalize_identifier(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    let mut prev_lower_or_digit = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if ch.is_ascii_uppercase() && prev_lower_or_digit {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
            prev_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        } else {
            if !out.ends_with('_') && !out.is_empty() {
                out.push('_');
            }
            prev_lower_or_digit = false;
        }
    }
    out.trim_matches('_').to_string()
}

fn is_shell_name(normalized: &str, tokens: &[&str]) -> bool {
    matches!(
        normalized,
        "bash"
            | "sh"
            | "zsh"
            | "fish"
            | "cmd"
            | "powershell"
            | "pwsh"
            | "shell"
            | "terminal"
            | "exec"
            | "execute"
            | "run"
            | "command"
            | "run_command"
            | "run_shell"
            | "run_shell_command"
            | "execute_command"
            | "shell_exec"
    ) || tokens.iter().any(|t| {
        matches!(
            *t,
            "bash" | "shell" | "terminal" | "exec" | "execute" | "powershell" | "pwsh"
        )
    })
}

fn is_write_name(normalized: &str, tokens: &[&str]) -> bool {
    matches!(
        normalized,
        "write"
            | "edit"
            | "delete"
            | "remove"
            | "rm"
            | "mv"
            | "move"
            | "rename"
            | "mkdir"
            | "touch"
            | "patch"
            | "apply_patch"
            | "str_replace"
            | "str_replace_editor"
            | "replace"
            | "create_file"
            | "write_file"
            | "edit_file"
            | "delete_file"
            | "multi_edit"
            | "notebook_edit"
    ) || tokens.iter().any(|t| {
        matches!(
            *t,
            "write" | "edit" | "delete" | "remove" | "patch" | "mkdir" | "unlink" | "overwrite"
        )
    })
}

fn is_delegate_name(normalized: &str, tokens: &[&str]) -> bool {
    matches!(
        normalized,
        "task" | "delegate" | "subagent" | "agent" | "spawn_agent" | "dispatch_agent"
    ) || tokens.iter().any(|t| matches!(*t, "delegate" | "subagent"))
}

fn is_read_name(normalized: &str, tokens: &[&str]) -> bool {
    matches!(
        normalized,
        "read"
            | "read_file"
            | "view"
            | "view_file"
            | "cat"
            | "ls"
            | "list"
            | "list_dir"
            | "list_files"
            | "glob"
            | "grep"
            | "find"
            | "search"
            | "fetch"
            | "web_fetch"
            | "web_search"
            | "think"
    ) || tokens
        .iter()
        .any(|t| matches!(*t, "read" | "grep" | "glob" | "search" | "list" | "view"))
}

fn find_matching_pattern<'a>(
    patterns: &'a [String],
    tool_name: &str,
    kind: Option<&str>,
) -> Option<&'a str> {
    for pattern in patterns {
        let p = pattern.trim();
        if p.is_empty() {
            continue;
        }
        if wildcard_match_ci(p, tool_name) || kind.is_some_and(|k| wildcard_match_ci(p, k)) {
            return Some(pattern.as_str());
        }
    }
    None
}

/// Case-insensitive glob matching supporting `*` (zero or more chars) and `?` (one char).
fn wildcard_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let t: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();

    let (mut pat_idx, mut text_idx) = (0usize, 0usize);
    let mut wildcard_pat: Option<usize> = None;
    let mut backtrack_text = 0usize;

    while text_idx < t.len() {
        if pat_idx < p.len() && (p[pat_idx] == '?' || p[pat_idx] == t[text_idx]) {
            pat_idx += 1;
            text_idx += 1;
        } else if pat_idx < p.len() && p[pat_idx] == '*' {
            wildcard_pat = Some(pat_idx);
            pat_idx += 1;
            backtrack_text = text_idx;
        } else if let Some(wp) = wildcard_pat {
            pat_idx = wp + 1;
            backtrack_text += 1;
            text_idx = backtrack_text;
        } else {
            return false;
        }
    }

    while pat_idx < p.len() && p[pat_idx] == '*' {
        pat_idx += 1;
    }

    pat_idx == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deny_always_wins_over_allow_and_toggles() {
        let policy = ToolPolicy {
            shell: Some(true),
            write: Some(true),
            delegate: Some(true),
            read_only: false,
            allow: vec!["*".to_string()],
            deny: vec!["bash".to_string(), "mcp__danger_*".to_string()],
        };

        let d1 = policy.evaluate("Bash", Some("execute"));
        assert!(!d1.allowed);
        assert!(d1.reason.contains("deny"));

        let d2 = policy.evaluate("mcp__danger_drop_db", Some("other"));
        assert!(!d2.allowed);

        let d3 = policy.evaluate("read_file", Some("read"));
        assert!(d3.allowed);
    }

    #[test]
    fn read_only_strictly_denies_write_and_shell_even_when_allowed() {
        let policy = ToolPolicy {
            shell: Some(true),
            write: Some(true),
            delegate: None,
            read_only: true,
            allow: vec![
                "bash".to_string(),
                "write_file".to_string(),
                "read*".to_string(),
            ],
            deny: Vec::new(),
        };

        assert!(!policy.evaluate("bash", Some("execute")).allowed);
        assert!(!policy.evaluate("write_file", Some("edit")).allowed);
        assert!(!policy.evaluate("delete_file", Some("delete")).allowed);
        assert!(!policy.evaluate("applyPatch", None).allowed);
        assert!(!policy.evaluate("runCommand", None).allowed);

        let read = policy.evaluate("read_file", Some("read"));
        assert!(read.allowed);
        assert_eq!(read.category, ToolCategory::Read);
    }

    #[test]
    fn category_toggles_and_allowlist_work() {
        let policy = ToolPolicy {
            shell: Some(false),
            write: Some(true),
            delegate: Some(false),
            read_only: false,
            allow: Vec::new(),
            deny: Vec::new(),
        };

        assert!(!policy.evaluate("run_shell", None).allowed);
        assert!(policy.evaluate("edit_file", Some("edit")).allowed);
        assert!(!policy.evaluate("subagent", Some("delegate")).allowed);

        let allowlist = ToolPolicy {
            allow: vec!["read_*".to_string(), "search".to_string()],
            ..ToolPolicy::default()
        };
        assert!(allowlist.evaluate("read_file", None).allowed);
        assert!(allowlist.evaluate("grep_tool", Some("search")).allowed);
        assert!(!allowlist.evaluate("write_file", Some("edit")).allowed);
    }

    #[test]
    fn permission_option_selection_prefers_once_and_handles_missing() {
        let opts = vec![
            PermissionOption {
                option_id: "allow-always".to_string(),
                kind: Some("allow_always".to_string()),
                name: Some("Allow always".to_string()),
            },
            PermissionOption {
                option_id: "allow-once".to_string(),
                kind: Some("allow_once".to_string()),
                name: Some("Allow once".to_string()),
            },
            PermissionOption {
                option_id: "reject-once".to_string(),
                kind: Some("reject_once".to_string()),
                name: Some("Reject".to_string()),
            },
        ];

        assert_eq!(select_permission_option(&opts, true), Some("allow-once"));
        assert_eq!(select_permission_option(&opts, false), Some("reject-once"));
        assert_eq!(select_permission_option(&[], false), None);
    }
}
