use std::collections::BTreeMap;

use serde_json::json;

use super::*;
use crate::config::{ServerPolicy, ToolFilter, Transport};

const HASH: &str = "0123456789abcdef";
const STALE: &str = "fedcba9876543210";

fn saved_site() -> BrowserGrants {
    BrowserGrants {
        site_approved: true,
        ..Default::default()
    }
}

fn server(configure: impl FnOnce(&mut ToolFilter, &mut ServerPolicy)) -> ServerConfig {
    let mut server = ServerConfig::new(
        "github".parse().unwrap(),
        Transport::Stdio {
            command: "github-mcp-server".into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
        },
    );
    configure(&mut server.filter, &mut server.policy);
    server
}

fn globs(patterns: &[&str]) -> Vec<String> {
    patterns.iter().map(|&pattern| pattern.into()).collect()
}

fn tool<'a>(name: &'a str, arguments: &'a Value) -> Target<'a> {
    Target {
        name,
        title: None,
        description: "",
        arguments,
        site: None,
        page: None,
        read_only: false,
        destructive: true,
        open_world: false,
        resource: None,
    }
}

fn read_only<'a>(name: &'a str, arguments: &'a Value) -> Target<'a> {
    Target {
        read_only: true,
        destructive: false,
        ..tool(name, arguments)
    }
}

#[test]
fn review_skips_read_only_tools_and_routine_navigation() {
    let args = json!({});
    for name in [
        "browser_navigate",
        "browser_navigate_back",
        "browser_tabs",
        "browser_hover",
        "browser_network_requests",
    ] {
        assert!(!needs_site_action_review(&tool(name, &args)), "{name}");
    }
    for name in [
        "browser_click",
        "browser_evaluate",
        "browser_fill_form",
        "browser_type",
        "browser_select_option",
        "browser_drag",
        "browser_handle_dialog",
        "browser_network_request",
        "unfamiliar_browser_tool",
    ] {
        assert!(needs_site_action_review(&tool(name, &args)), "{name}");
        assert!(!needs_site_action_review(&read_only(name, &args)), "{name}");
    }
}

#[test]
fn review_only_skips_explicit_non_submitting_keys() {
    for key in [
        "Escape",
        "esc",
        "PAGEUP",
        "PageDown",
        "Home",
        "End",
        "ArrowUp",
        "ArrowDown",
        "ArrowLeft",
        "ArrowRight",
        "Tab",
        "Shift+Tab",
    ] {
        assert!(
            !needs_site_action_review(&tool("browser_press_key", &json!({"key":key}))),
            "{key}"
        );
    }
    for key in [
        "Enter",
        "Return",
        "NumpadEnter",
        "Space",
        " ",
        "Unknown",
        "Ctrl+Home",
        "Alt+Tab",
        "Shift+Escape",
    ] {
        assert!(
            needs_site_action_review(&tool("browser_press_key", &json!({"key":key}))),
            "{key}"
        );
    }
    for args in [json!({}), json!({"key":9})] {
        assert!(
            needs_site_action_review(&tool("browser_press_key", &args)),
            "{args}"
        );
    }
}

#[test]
fn filtered_tools_are_denied_before_any_other_rule() {
    let args = json!({});
    let excluded = server(|filter, policy| {
        filter.exclude = globs(&["delete_*"]);
        policy.allow = globs(&["*"]);
        policy.approval = ApprovalDefault::Allow;
    });
    let target = read_only("delete_issue", &args);
    assert_eq!(
        decide(
            &excluded,
            &target,
            Some(HASH),
            HASH,
            BrowserGrants::default()
        ),
        Decision::Deny
    );

    let included = server(|filter, _| filter.include = globs(&["list_*"]));
    assert_eq!(
        decide(
            &included,
            &read_only("get_issue", &args),
            None,
            HASH,
            BrowserGrants::default()
        ),
        Decision::Deny
    );
    assert_eq!(
        decide(
            &included,
            &read_only("list_issues", &args),
            None,
            HASH,
            BrowserGrants::default()
        ),
        Decision::Allow(Basis::ReadOnly)
    );
}

#[test]
fn ask_glob_asks_even_for_trusted_tools() {
    let args = json!({});
    let config = server(|_, policy| {
        policy.ask = globs(&["list_*"]);
        policy.approval = ApprovalDefault::Allow;
    });
    let target = read_only("list_issues", &args);
    assert_eq!(
        decide(&config, &target, Some(HASH), HASH, BrowserGrants::default()),
        Decision::Ask {
            can_remember: false
        }
    );
}

#[test]
fn ask_beats_allow() {
    let args = json!({});
    let config = server(|_, policy| {
        policy.ask = globs(&["create_*"]);
        policy.allow = globs(&["*_issue"]);
    });
    assert_eq!(
        decide(
            &config,
            &tool("create_issue", &args),
            None,
            HASH,
            BrowserGrants::default()
        ),
        Decision::Ask {
            can_remember: false
        }
    );
    assert_eq!(
        decide(
            &config,
            &tool("close_issue", &args),
            None,
            HASH,
            BrowserGrants::default()
        ),
        Decision::Allow(Basis::ConfigAllow)
    );
}

#[test]
fn config_allow_beats_a_recorded_approval() {
    let args = json!({});
    let config = server(|_, policy| policy.allow = globs(&["create_issue"]));
    let target = tool("create_issue", &args);
    assert_eq!(
        decide(&config, &target, Some(HASH), HASH, BrowserGrants::default()),
        Decision::Allow(Basis::ConfigAllow)
    );
}

#[test]
fn matching_recorded_approval_allows() {
    let args = json!({});
    let config = server(|_, _| {});
    assert_eq!(
        decide(
            &config,
            &tool("create_issue", &args),
            Some(HASH),
            HASH,
            BrowserGrants::default()
        ),
        Decision::Allow(Basis::Approval)
    );
    // A recorded approval comes before the read-only rule.
    assert_eq!(
        decide(
            &config,
            &read_only("list_issues", &args),
            Some(HASH),
            HASH,
            BrowserGrants::default()
        ),
        Decision::Allow(Basis::Approval)
    );
}

#[test]
fn site_approval_follows_globs_before_trusted_read_only_and_ignores_tool_approvals() {
    let args = json!({});
    let mut config = server(|_, _| {});
    let target = Target {
        site: Some("x.com"),
        ..read_only("browser_network_requests", &args)
    };
    assert_eq!(
        decide(&config, &target, None, HASH, saved_site()),
        Decision::Allow(Basis::ReadOnly)
    );

    config.sites = true;
    assert_eq!(
        decide(&config, &target, None, HASH, saved_site()),
        Decision::Allow(Basis::Site)
    );
    assert_eq!(
        decide(&config, &target, Some(HASH), HASH, saved_site()),
        Decision::Allow(Basis::Site)
    );

    config.policy.allow = globs(&["browser_*"]);
    assert_eq!(
        decide(&config, &target, Some(HASH), HASH, saved_site()),
        Decision::Allow(Basis::ConfigAllow)
    );
    config.policy.ask = globs(&["*_network_requests"]);
    assert_eq!(
        decide(&config, &target, Some(HASH), HASH, saved_site()),
        Decision::Ask {
            can_remember: false
        }
    );
    config.filter.exclude = globs(&["browser_*"]);
    assert_eq!(
        decide(&config, &target, Some(HASH), HASH, saved_site()),
        Decision::Deny
    );
}

#[test]
fn stale_approval_falls_through_to_later_rules() {
    let args = json!({});
    let asking = server(|_, _| {});
    assert_eq!(
        decide(
            &asking,
            &tool("create_issue", &args),
            Some(STALE),
            HASH,
            BrowserGrants::default()
        ),
        Decision::Ask { can_remember: true }
    );
    assert_eq!(
        decide(
            &asking,
            &read_only("list_issues", &args),
            Some(STALE),
            HASH,
            BrowserGrants::default()
        ),
        Decision::Allow(Basis::ReadOnly)
    );

    let allowing = server(|_, policy| policy.approval = ApprovalDefault::Allow);
    assert_eq!(
        decide(
            &allowing,
            &tool("create_issue", &args),
            Some(STALE),
            HASH,
            BrowserGrants::default()
        ),
        Decision::Allow(Basis::ServerAllow)
    );
}

#[test]
fn trusts_only_closed_read_only_tools() {
    let args = json!({});
    let config = server(|_, _| {});
    assert_eq!(
        decide(
            &config,
            &read_only("list_issues", &args),
            None,
            HASH,
            BrowserGrants::default()
        ),
        Decision::Allow(Basis::ReadOnly)
    );

    let fetch = Target {
        open_world: true,
        ..read_only("fetch", &args)
    };
    assert_eq!(
        decide(&config, &fetch, None, HASH, BrowserGrants::default()),
        Decision::Ask { can_remember: true }
    );

    let distrusting = server(|_, policy| policy.trust_read_only = false);
    assert_eq!(
        decide(
            &distrusting,
            &read_only("list_issues", &args),
            None,
            HASH,
            BrowserGrants::default()
        ),
        Decision::Ask { can_remember: true }
    );
}

#[test]
fn falls_back_to_the_server_default() {
    let args = json!({});
    let target = tool("create_issue", &args);
    assert_eq!(
        decide(
            &server(|_, _| {}),
            &target,
            None,
            HASH,
            BrowserGrants::default()
        ),
        Decision::Ask { can_remember: true }
    );
    let allowing = server(|_, policy| policy.approval = ApprovalDefault::Allow);
    assert_eq!(
        decide(&allowing, &target, None, HASH, BrowserGrants::default()),
        Decision::Allow(Basis::ServerAllow)
    );

    // The server default also covers open-world read-only tools.
    let fetch = Target {
        open_world: true,
        ..read_only("fetch", &args)
    };
    assert_eq!(
        decide(&allowing, &fetch, None, HASH, BrowserGrants::default()),
        Decision::Allow(Basis::ServerAllow)
    );
}

#[test]
fn definition_hash_ignores_key_order() {
    let schema: Value = serde_json::from_str(
        r#"{"type":"object","properties":{"repo":{"type":"string"},"owner":{"type":"string"}},"required":["owner","repo"]}"#,
    )
    .unwrap();
    let reordered: Value = serde_json::from_str(
        r#"{"required":["owner","repo"],"properties":{"owner":{"type":"string"},"repo":{"type":"string"}},"type":"object"}"#,
    )
    .unwrap();
    let annotations = json!({"readOnlyHint": true, "openWorldHint": false});
    let swapped = json!({"openWorldHint": false, "readOnlyHint": true});

    let hash = definition_hash("List issues.", &schema, Some(&annotations));
    assert_eq!(hash.len(), 16);
    assert_eq!(
        definition_hash("List issues.", &reordered, Some(&swapped)),
        hash
    );
    assert_eq!(
        definition_hash("List issues.", &schema, Some(&annotations)),
        hash
    );
}

#[test]
fn definition_hash_changes_with_each_part() {
    let schema = json!({"type": "object"});
    let annotations = json!({"readOnlyHint": true});
    let hash = definition_hash("List issues.", &schema, Some(&annotations));

    assert_ne!(
        definition_hash("List all issues.", &schema, Some(&annotations)),
        hash
    );
    assert_ne!(
        definition_hash(
            "List issues.",
            &json!({"type": "object", "properties": {}}),
            Some(&annotations)
        ),
        hash
    );
    assert_ne!(
        definition_hash(
            "List issues.",
            &schema,
            Some(&json!({"readOnlyHint": false}))
        ),
        hash
    );
    assert_ne!(definition_hash("List issues.", &schema, None), hash);
    // Array order is meaningful and kept.
    assert_ne!(
        definition_hash("", &json!({"required": ["a", "b"]}), None),
        definition_hash("", &json!({"required": ["b", "a"]}), None)
    );
}

#[test]
fn warnings_follow_the_hints() {
    let args = json!({});
    assert_eq!(
        tool("create_issue", &args).warnings(),
        [Warning::Destructive]
    );
    let additive = Target {
        destructive: false,
        ..tool("create_issue", &args)
    };
    assert!(additive.warnings().is_empty());
    let read_only_destructive = Target {
        destructive: true,
        ..read_only("list_issues", &args)
    };
    assert!(read_only_destructive.warnings().is_empty());
    let fetch = Target {
        open_world: true,
        ..read_only("fetch", &args)
    };
    assert_eq!(fetch.warnings(), [Warning::OpenWorld]);
    let post = Target {
        open_world: true,
        ..tool("post", &args)
    };
    assert_eq!(post.warnings(), [Warning::Destructive, Warning::OpenWorld]);
}

#[test]
fn browser_policy_checks_explicit_rules_before_tab_site_and_topic_grants() {
    let args = json!({});
    let mut config = server(|_, _| {});
    config.sites = true;
    let target = Target {
        site: Some("example.test"),
        ..tool("browser_tabs", &args)
    };
    for (safe_tab_call, site_approved, topic_site_approved, recorded, basis) in [
        (false, false, true, None, Basis::TopicSite),
        (false, true, true, None, Basis::Site),
        (true, true, true, None, Basis::BrowserTab),
        (true, true, true, Some(HASH), Basis::BrowserTab),
    ] {
        let grants = || BrowserGrants {
            safe_tab_call,
            site_approved,
            topic_site_approved,
        };
        assert_eq!(
            decide(&config, &target, recorded, HASH, grants()),
            Decision::Allow(basis)
        );
        config.policy.ask = globs(&["browser_tabs"]);
        assert_eq!(
            decide(&config, &target, recorded, HASH, grants()),
            Decision::Ask {
                can_remember: false
            }
        );
        config.policy.ask.clear();
    }
}

#[test]
fn site_enabled_browser_exclusions_beat_configured_include_and_allow() {
    let args = json!({});
    let mut config = server(|filter, policy| {
        filter.include = globs(&["browser_*"]);
        policy.allow = globs(&["browser_*"]);
    });
    for name in ["browser_run_code_unsafe", "browser_close"] {
        let target = tool(name, &args);
        config.sites = false;
        assert_eq!(
            decide(&config, &target, None, HASH, BrowserGrants::default()),
            Decision::Allow(Basis::ConfigAllow),
        );
        config.sites = true;
        assert_eq!(
            decide(&config, &target, Some(HASH), HASH, saved_site()),
            Decision::Deny,
        );
    }
}

#[test]
fn per_call_browser_defaults_beat_grants_and_fallbacks() {
    let args = json!({});
    let mut config = server(|_, policy| policy.approval = ApprovalDefault::Allow);
    config.sites = true;
    for name in ["browser_file_upload", "browser_drop"] {
        let target = Target {
            site: Some("example.test"),
            ..read_only(name, &args)
        };
        let grants = || BrowserGrants {
            site_approved: true,
            topic_site_approved: true,
            ..Default::default()
        };
        assert_eq!(
            decide(&config, &target, Some(HASH), HASH, grants()),
            Decision::Ask {
                can_remember: false
            },
        );
        config.policy.allow = globs(&[name]);
        assert_eq!(
            decide(&config, &target, Some(HASH), HASH, grants()),
            Decision::Allow(Basis::ConfigAllow),
        );
        config.filter.exclude = globs(&[name]);
        assert_eq!(
            decide(&config, &target, Some(HASH), HASH, grants()),
            Decision::Deny,
        );
        config.policy.allow.clear();
        config.filter.exclude.clear();
    }
}

#[test]
fn explicit_rules_override_safe_browser_defaults() {
    let args = json!({});
    let mut config = server(|_, _| {});
    let target = tool("browser_snapshot", &args);
    assert_eq!(
        decide(&config, &target, None, HASH, BrowserGrants::default()),
        Decision::Ask { can_remember: true },
    );

    config.sites = true;
    assert_eq!(
        decide(&config, &target, None, HASH, BrowserGrants::default()),
        Decision::Allow(Basis::BrowserSafe),
    );
    config.policy.ask = globs(&["browser_snapshot"]);
    assert_eq!(
        decide(&config, &target, None, HASH, BrowserGrants::default()),
        Decision::Ask {
            can_remember: false
        },
    );
    config.filter.exclude = globs(&["browser_snapshot"]);
    assert_eq!(
        decide(&config, &target, None, HASH, BrowserGrants::default()),
        Decision::Deny,
    );
}
