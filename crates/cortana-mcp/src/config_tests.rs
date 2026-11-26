use super::*;

fn filter(include: &[&str], exclude: &[&str]) -> ToolFilter {
    ToolFilter {
        include: include.iter().map(|&glob| glob.into()).collect(),
        exclude: exclude.iter().map(|&glob| glob.into()).collect(),
        ..ToolFilter::default()
    }
}

fn stdio() -> Transport {
    Transport::Stdio {
        command: "/opt/homebrew/bin/github-mcp-server".into(),
        args: vec!["stdio".into()],
        env: BTreeMap::from([("GITHUB_TOKEN".into(), "ghp_secret".into())]),
        cwd: None,
    }
}

#[test]
fn empty_filter_allows_every_tool() {
    let filter = ToolFilter::default();
    assert!(filter.allows("create_issue"));
    assert!(filter.allows(""));
    assert_eq!(filter.max_tools, 100);
}

#[test]
fn include_keeps_only_matching_tools() {
    let included = filter(&["list_*", "get_issue"], &[]);
    assert!(included.allows("list_issues"));
    assert!(included.allows("get_issue"));
    assert!(!included.allows("create_issue"));
}

#[test]
fn exclude_wins_over_include() {
    let narrowed = filter(&["*_issue"], &["delete_*"]);
    assert!(narrowed.allows("create_issue"));
    assert!(!narrowed.allows("delete_issue"));

    let excluded = filter(&[], &["delete_*"]);
    assert!(excluded.allows("create_issue"));
    assert!(!excluded.allows("delete_repo"));
}

#[test]
fn defaults_follow_the_design() {
    let policy = ServerPolicy::default();
    assert_eq!(policy.approval, ApprovalDefault::Ask);
    assert!(policy.trust_read_only);
    assert!(policy.allow.is_empty() && policy.ask.is_empty());

    let server = ServerConfig::new("github".parse().unwrap(), stdio());
    assert_eq!(server.filter, ToolFilter::default());
    assert_eq!(server.policy, policy);
    assert!(server.resources && server.prompts && !server.mount);
    assert!(!server.sites);
    assert_eq!(server.startup_timeout, Duration::from_secs(30));
    assert_eq!(server.call_timeout, Duration::from_secs(300));
    assert_eq!(server.idle_timeout, Some(Duration::from_secs(600)));

    let config = McpConfig::default();
    assert!(config.servers.is_empty());
    assert_eq!(config.catalog_path, PathBuf::from("mcp-catalog.json"));
    assert_eq!(config.approvals_path, PathBuf::from("mcp-approvals.json"));
    assert_eq!(config.images_dir, PathBuf::from("mcp-images"));
    assert_eq!(config.max_result_chars, 20_000);
    assert_eq!(config.max_mounted, 16);
    assert_eq!(config.max_images, 3);
}

#[test]
fn debug_hides_environment_values() {
    let printed = format!("{:?}", stdio());
    assert!(printed.contains("GITHUB_TOKEN"), "{printed}");
    assert!(!printed.contains("ghp_secret"), "{printed}");
    assert!(printed.contains("github-mcp-server"), "{printed}");
}

#[test]
fn debug_hides_header_values() {
    let transport = Transport::Http {
        url: "https://mcp.example.com/mcp".into(),
        headers: BTreeMap::from([("Authorization".into(), "Bearer hass_secret".into())]),
        auth: HttpAuth::OAuth {
            client_id: Some("cortana".into()),
            redirect_uri: None,
        },
    };
    let printed = format!("{transport:?}");
    assert!(printed.contains("Authorization"), "{printed}");
    assert!(!printed.contains("hass_secret"), "{printed}");
    assert!(printed.contains("https://mcp.example.com/mcp"), "{printed}");
    assert!(printed.contains("cortana"), "{printed}");
}
