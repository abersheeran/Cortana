use std::collections::BTreeMap;

use serde_json::json;

use super::*;
use crate::config::{ServerPolicy, ToolFilter, Transport};

const HASH: &str = "0123456789abcdef";
const STALE: &str = "fedcba9876543210";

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
fn filtered_tools_are_denied_before_any_other_rule() {
    let args = json!({});
    let excluded = server(|filter, policy| {
        filter.exclude = globs(&["delete_*"]);
        policy.allow = globs(&["*"]);
        policy.approval = ApprovalDefault::Allow;
    });
    let target = read_only("delete_issue", &args);
    assert_eq!(
        decide(&excluded, &target, Some(HASH), HASH, false),
        Decision::Deny
    );

    let included = server(|filter, _| filter.include = globs(&["list_*"]));
    assert_eq!(
        decide(&included, &read_only("get_issue", &args), None, HASH, false),
        Decision::Deny
    );
    assert_eq!(
        decide(
            &included,
            &read_only("list_issues", &args),
            None,
            HASH,
            false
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
        decide(&config, &target, Some(HASH), HASH, false),
        Decision::Ask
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
        decide(&config, &tool("create_issue", &args), None, HASH, false),
        Decision::Ask
    );
    assert_eq!(
        decide(&config, &tool("close_issue", &args), None, HASH, false),
        Decision::Allow(Basis::ConfigAllow)
    );
}

#[test]
fn config_allow_beats_a_recorded_approval() {
    let args = json!({});
    let config = server(|_, policy| policy.allow = globs(&["create_issue"]));
    let target = tool("create_issue", &args);
    assert_eq!(
        decide(&config, &target, Some(HASH), HASH, false),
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
            false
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
            false
        ),
        Decision::Allow(Basis::Approval)
    );
}

#[test]
fn site_approval_follows_globs_and_tool_approvals_before_trusted_read_only() {
    let args = json!({});
    let mut config = server(|_, _| {});
    let target = Target {
        site: Some("x.com"),
        ..read_only("browser_snapshot", &args)
    };
    assert_eq!(
        decide(&config, &target, None, HASH, true),
        Decision::Allow(Basis::ReadOnly)
    );

    config.sites = true;
    assert_eq!(
        decide(&config, &target, None, HASH, true),
        Decision::Allow(Basis::Site)
    );
    assert_eq!(
        decide(&config, &target, Some(HASH), HASH, true),
        Decision::Allow(Basis::Approval)
    );

    config.policy.allow = globs(&["browser_*"]);
    assert_eq!(
        decide(&config, &target, Some(HASH), HASH, true),
        Decision::Allow(Basis::ConfigAllow)
    );
    config.policy.ask = globs(&["*_snapshot"]);
    assert_eq!(
        decide(&config, &target, Some(HASH), HASH, true),
        Decision::Ask
    );
    config.filter.exclude = globs(&["browser_*"]);
    assert_eq!(
        decide(&config, &target, Some(HASH), HASH, true),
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
            false
        ),
        Decision::Ask
    );
    assert_eq!(
        decide(
            &asking,
            &read_only("list_issues", &args),
            Some(STALE),
            HASH,
            false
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
            false
        ),
        Decision::Allow(Basis::ServerAllow)
    );
}

#[test]
fn trusts_only_closed_read_only_tools() {
    let args = json!({});
    let config = server(|_, _| {});
    assert_eq!(
        decide(&config, &read_only("list_issues", &args), None, HASH, false),
        Decision::Allow(Basis::ReadOnly)
    );

    let fetch = Target {
        open_world: true,
        ..read_only("fetch", &args)
    };
    assert_eq!(decide(&config, &fetch, None, HASH, false), Decision::Ask);

    let distrusting = server(|_, policy| policy.trust_read_only = false);
    assert_eq!(
        decide(
            &distrusting,
            &read_only("list_issues", &args),
            None,
            HASH,
            false
        ),
        Decision::Ask
    );
}

#[test]
fn falls_back_to_the_server_default() {
    let args = json!({});
    let target = tool("create_issue", &args);
    assert_eq!(
        decide(&server(|_, _| {}), &target, None, HASH, false),
        Decision::Ask
    );
    let allowing = server(|_, policy| policy.approval = ApprovalDefault::Allow);
    assert_eq!(
        decide(&allowing, &target, None, HASH, false),
        Decision::Allow(Basis::ServerAllow)
    );

    // The server default also covers open-world read-only tools.
    let fetch = Target {
        open_world: true,
        ..read_only("fetch", &args)
    };
    assert_eq!(
        decide(&allowing, &fetch, None, HASH, false),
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
