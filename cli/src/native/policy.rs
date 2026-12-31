use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::PathBuf;

/// Result of a policy check for an action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyResult {
    /// Action is allowed.
    Allow,
    /// Action is blocked with the given reason.
    Deny(String),
    /// Action requires confirmation before proceeding.
    RequiresConfirmation,
}

/// Policy configuration loaded from a JSON file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionPolicy {
    #[serde(skip)]
    path: PathBuf,
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    allow: Option<Vec<String>>,
    #[serde(default)]
    deny: Option<Vec<String>>,
    #[serde(default)]
    confirm: Option<Vec<String>>,
    /// Per-site rules (#781): `allow` / `deny` / `confirm` host lists plus
    /// `sensitiveSites`, `firstVisit` and `ask`. See `site_policy`.
    #[serde(default)]
    sites: Option<super::site_policy::SiteLayer>,
    /// Why the file cannot be used right now. While set, [`Self::check`]
    /// denies: rules nobody can read must not turn into "no rules".
    #[serde(skip)]
    unusable: Option<String>,
}

/// Confirmation categories parsed from AGENT_BROWSER_CONFIRM_ACTIONS.
#[derive(Debug, Clone)]
pub struct ConfirmActions {
    pub categories: HashSet<String>,
}

impl ConfirmActions {
    pub fn from_env() -> Option<Self> {
        let val = env::var("AGENT_BROWSER_CONFIRM_ACTIONS").ok()?;
        if val.is_empty() {
            return None;
        }
        let categories: HashSet<String> = val
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if categories.is_empty() {
            None
        } else {
            Some(Self { categories })
        }
    }

    pub fn requires_confirmation(&self, action: &str) -> bool {
        self.categories.contains(action)
    }
}

impl ActionPolicy {
    /// Load policy from a JSON file at the given path.
    pub fn load(path: &str) -> Result<Self, String> {
        let path_buf = PathBuf::from(path);
        let contents = fs::read_to_string(&path_buf)
            .map_err(|e| format!("Failed to read policy file: {}", e))?;
        let mut policy: ActionPolicy =
            serde_json::from_str(&contents).map_err(|e| format!("Invalid policy JSON: {}", e))?;
        policy.path = path_buf;
        Ok(policy)
    }

    /// A policy given as a JSON value (the managed `actionPolicy`), with no
    /// file behind it; `reload` is never called on one.
    pub fn from_value(value: &serde_json::Value) -> Result<Self, String> {
        serde_json::from_value(value.clone()).map_err(|e| format!("Invalid policy JSON: {}", e))
    }

    /// The `sites` block, if the file has one.
    pub fn sites(&self) -> Option<&super::site_policy::SiteLayer> {
        self.sites.as_ref()
    }

    /// The policy named by AGENT_BROWSER_ACTION_POLICY (or, for backwards
    /// compatibility, AGENT_BROWSER_POLICY); `None` when neither names one.
    /// A file that cannot be used gives a policy that denies until a later
    /// [`Self::reload`] reads it.
    pub fn from_env() -> Option<Self> {
        let path = ["AGENT_BROWSER_ACTION_POLICY", "AGENT_BROWSER_POLICY"]
            .iter()
            .find_map(|name| env::var(name).ok().filter(|v| !v.trim().is_empty()))?;
        Some(Self::from_path(&path))
    }

    /// The policy at `path`, or one that denies while the file cannot be used.
    fn from_path(path: &str) -> Self {
        Self::load(path).unwrap_or_else(|error| Self {
            path: PathBuf::from(path),
            default: None,
            allow: None,
            deny: None,
            confirm: None,
            sites: None,
            unusable: Some(error),
        })
    }

    /// Check whether an action is allowed, denied, or requires confirmation.
    pub fn check(&self, action: &str) -> PolicyResult {
        // chrome-use's own step when it is upgraded, not an agent's action:
        // without it the old daemon closes the session's tab as it stops.
        if action == crate::upgrade_handoff::HANDOFF_ACTION {
            return PolicyResult::Allow;
        }
        if let Some(error) = &self.unusable {
            // Ending a session or turning a held action down needs no rules.
            if matches!(action, "close" | "done" | "deny") {
                return PolicyResult::Allow;
            }
            return PolicyResult::Deny(format!(
                "the action policy file {} cannot be used: {error}. Fix the file and run the command again",
                self.path.display()
            ));
        }
        if let Some(deny) = &self.deny {
            if deny.iter().any(|a| a == action) {
                return PolicyResult::Deny(format!("Action '{}' is denied by policy", action));
            }
        }

        if let Some(confirm) = &self.confirm {
            if confirm.iter().any(|a| a == action) {
                return PolicyResult::RequiresConfirmation;
            }
        }

        if let Some(allow) = &self.allow {
            if !allow.is_empty() && !allow.iter().any(|a| a == action) {
                let is_default_deny = self
                    .default
                    .as_deref()
                    .map(|d| d.eq_ignore_ascii_case("deny"))
                    .unwrap_or(true);
                if is_default_deny {
                    return PolicyResult::Deny(format!(
                        "Action '{}' is not in the allow list",
                        action
                    ));
                }
            }
        } else if let Some(ref default) = self.default {
            if default.eq_ignore_ascii_case("deny") {
                return PolicyResult::Deny(format!(
                    "Action '{}' denied: default policy is deny",
                    action
                ));
            }
        }

        PolicyResult::Allow
    }

    /// Re-read the file. When that fails, the policy denies until it works.
    pub fn reload(&mut self) {
        match Self::load(&self.path.to_string_lossy()) {
            Ok(policy) => *self = policy,
            Err(error) => self.unusable = Some(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::EnvGuard;

    #[test]
    fn test_policy_allow_whitelist() {
        let json = r#"{"allow": ["click", "type"], "deny": [], "confirm": []}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("click"), PolicyResult::Allow);
        assert_eq!(policy.check("type"), PolicyResult::Allow);
        assert!(matches!(policy.check("navigate"), PolicyResult::Deny(_)));
    }

    #[test]
    fn test_policy_deny() {
        let json = r#"{"allow": [], "deny": ["delete"], "confirm": []}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert!(matches!(policy.check("delete"), PolicyResult::Deny(_)));
    }

    #[test]
    fn test_policy_confirm() {
        let json = r#"{"allow": [], "deny": [], "confirm": ["submit"]}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("submit"), PolicyResult::RequiresConfirmation);
    }

    #[test]
    fn test_policy_deny_takes_precedence() {
        let json = r#"{"allow": ["danger"], "deny": ["danger"], "confirm": []}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert!(matches!(policy.check("danger"), PolicyResult::Deny(_)));
    }

    #[test]
    fn test_policy_confirm_takes_precedence_over_allow() {
        let json = r#"{"allow": ["submit"], "deny": [], "confirm": ["submit"]}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("submit"), PolicyResult::RequiresConfirmation);
    }

    #[test]
    fn test_policy_empty_allow_allows_all() {
        let json = r#"{"allow": [], "deny": [], "confirm": []}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("anything"), PolicyResult::Allow);
    }

    #[test]
    fn test_policy_missing_allow_allows_all() {
        let json = r#"{"deny": []}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("anything"), PolicyResult::Allow);
    }

    #[test]
    fn test_policy_default_allow() {
        let json = r#"{"default": "allow", "deny": ["navigate"]}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("click"), PolicyResult::Allow);
        assert!(matches!(policy.check("navigate"), PolicyResult::Deny(_)));
    }

    #[test]
    fn test_policy_default_deny() {
        let json = r#"{"default": "deny", "allow": ["click"]}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("click"), PolicyResult::Allow);
        assert!(matches!(policy.check("navigate"), PolicyResult::Deny(_)));
    }

    #[test]
    fn test_policy_sites_block_and_value() {
        let json = r#"{"deny": [], "sites": {"allow": ["a.test"], "sensitiveSites": false}}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        let sites = policy.sites().unwrap();
        assert_eq!(sites.allow, vec!["a.test"]);
        assert_eq!(sites.sensitive_sites, Some(false));
        let managed = ActionPolicy::from_value(&serde_json::json!({"deny": ["upload"]})).unwrap();
        assert!(matches!(managed.check("upload"), PolicyResult::Deny(_)));
        assert_eq!(managed.check("click"), PolicyResult::Allow);
    }

    /// A typo in the file, or a wrong path, must not switch the rules off.
    #[test]
    fn a_policy_file_that_cannot_be_used_denies_until_it_is_fixed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let refused = |policy: &ActionPolicy, why: &str| match policy.check("click") {
            PolicyResult::Deny(reason) => {
                assert!(reason.contains(path.to_str().unwrap()), "{reason}");
                assert!(reason.contains(why), "{reason}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        };

        let mut policy = ActionPolicy::from_path(path.to_str().unwrap());
        refused(&policy, "Failed to read policy file");
        for action in ["close", "done", "deny", "upgrade_handoff"] {
            assert_eq!(policy.check(action), PolicyResult::Allow, "{action}");
        }

        fs::write(&path, r#"{"deny": ["upload"]}"#).unwrap();
        policy.reload();
        assert_eq!(policy.check("click"), PolicyResult::Allow);
        assert!(matches!(policy.check("upload"), PolicyResult::Deny(_)));

        fs::write(&path, r#"{"allow": ["snapshot"]}"#).unwrap();
        policy.reload();
        assert!(matches!(policy.check("click"), PolicyResult::Deny(_)));
        assert_eq!(policy.check("upgrade_handoff"), PolicyResult::Allow);

        fs::write(&path, r#"{"deny": ["upload"}"#).unwrap();
        policy.reload();
        refused(&policy, "Invalid policy JSON");
        refused(
            &ActionPolicy::from_path(path.to_str().unwrap()),
            "Invalid policy JSON",
        );
    }

    #[test]
    fn an_empty_policy_variable_names_no_policy() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_ACTION_POLICY", "AGENT_BROWSER_POLICY"]);
        guard.remove("AGENT_BROWSER_POLICY");
        guard.set("AGENT_BROWSER_ACTION_POLICY", "");
        assert!(ActionPolicy::from_env().is_none());
    }

    #[test]
    fn test_confirm_actions_from_env() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_CONFIRM_ACTIONS"]);
        _guard.set("AGENT_BROWSER_CONFIRM_ACTIONS", "navigate,click,fill");
        let ca = ConfirmActions::from_env().unwrap();
        assert!(ca.requires_confirmation("navigate"));
        assert!(ca.requires_confirmation("click"));
        assert!(ca.requires_confirmation("fill"));
        assert!(!ca.requires_confirmation("screenshot"));
    }
}
