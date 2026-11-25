use rmcp::model::{Resource, ResourceContents};
use serde_json::json;

use super::*;

#[test]
fn short_text_is_unchanged() {
    assert_eq!(truncate("hello", 10), "hello");
    assert_eq!(truncate("", 0), "");
}

#[test]
fn text_at_the_limit_is_unchanged() {
    let text = "a".repeat(100);
    assert_eq!(truncate(&text, 100), text);
}

#[test]
fn long_text_keeps_head_and_tail_within_the_limit() {
    let text = format!("{}{}{}", "h".repeat(500), "m".repeat(500), "t".repeat(500));
    let short = truncate(&text, 300);
    assert!(short.chars().count() <= 300, "{}", short.chars().count());
    let marker_at = short.find("\n…[truncated ").unwrap();
    let (head, rest) = short.split_at(marker_at);
    let tail = &rest[rest.find("]\n").unwrap() + 2..];
    assert!(head.chars().all(|c| c == 'h'));
    assert!(tail.chars().all(|c| c == 't'));
    let room = head.chars().count() + tail.chars().count();
    assert_eq!(head.chars().count(), room * 7 / 10);
    assert!(short.contains(&format!(
        "[truncated {} chars; narrow the query or paginate]",
        1_500 - room
    )));
}

#[test]
fn truncation_never_splits_a_character() {
    let text = "猫🐈é".repeat(400);
    for limit in [70, 71, 99, 250, 1_199] {
        let short = truncate(&text, limit);
        assert!(short.chars().count() <= limit, "limit {limit}");
        assert!(short.starts_with('猫'));
        assert!(short.ends_with('é'));
    }
}

#[test]
fn a_limit_below_the_marker_leaves_only_the_marker() {
    assert_eq!(
        truncate("abcdef", 3),
        "\n…[truncated 6 chars; narrow the query or paginate]\n"
    );
}

#[test]
fn text_blocks_are_joined_by_lines() {
    let blocks = [ContentBlock::text("one"), ContentBlock::text("two")];
    assert_eq!(content_blocks(&blocks), "one\ntwo");
    assert_eq!(content_blocks(&[]), "");
}

#[test]
fn media_becomes_a_placeholder() {
    let png = "A".repeat(65_536);
    let blocks = [
        ContentBlock::image(png, "image/png"),
        ContentBlock::audio("AAAA", "audio/wav"),
    ];
    assert_eq!(
        content_blocks(&blocks),
        "[image image/png, 48 KB — not shown]\n[audio audio/wav, 1 KB — not shown]"
    );
}

#[test]
fn embedded_text_resource_shows_its_body() {
    let block = ContentBlock::resource(ResourceContents::text("# Notes", "notes://weekly"));
    assert_eq!(content_blocks(&[block]), "# Notes");
}

#[test]
fn embedded_blob_resource_becomes_a_placeholder() {
    let pdf =
        ResourceContents::blob("A".repeat(4_096), "notes://scan").with_mime_type("application/pdf");
    let unknown = ResourceContents::blob("AAAA", "notes://raw");
    assert_eq!(
        content_blocks(&[ContentBlock::resource(pdf), ContentBlock::resource(unknown)]),
        "[resource notes://scan application/pdf, 3 KB — not shown]\n\
         [resource notes://raw application/octet-stream, 1 KB — not shown]"
    );
}

#[test]
fn resource_links_name_the_uri() {
    let link = ContentBlock::resource_link(Resource::new("file:///tmp/a.txt", "a.txt"));
    assert_eq!(
        content_blocks(&[link]),
        "[resource file:///tmp/a.txt a.txt]"
    );
}

#[test]
fn structured_content_is_used_only_without_text() {
    let mut only = CallToolResult::success(Vec::new());
    only.structured_content = Some(json!({"temp": 22.5, "unit": "C"}));
    assert_eq!(
        render_call_result(&only).unwrap(),
        r#"{"temp":22.5,"unit":"C"}"#
    );

    let mut with_image = CallToolResult::success(vec![ContentBlock::image("AAAA", "image/png")]);
    with_image.structured_content = Some(json!([1, 2]));
    assert_eq!(
        render_call_result(&with_image).unwrap(),
        "[image image/png, 1 KB — not shown]\n[1,2]"
    );

    let mut both = CallToolResult::structured(json!({"temp": 22.5}));
    both.content = vec![ContentBlock::text("22.5 °C")];
    assert_eq!(render_call_result(&both).unwrap(), "22.5 °C");
}

#[test]
fn is_error_maps_to_err() {
    let failed = CallToolResult::error(vec![ContentBlock::text("no such repo")]);
    assert_eq!(render_call_result(&failed), Err("no such repo".into()));

    let ok = CallToolResult::success(vec![ContentBlock::text("done")]);
    assert_eq!(render_call_result(&ok), Ok("done".into()));

    let mut unflagged = CallToolResult::success(vec![ContentBlock::text("done")]);
    unflagged.is_error = None;
    assert_eq!(render_call_result(&unflagged), Ok("done".into()));
}

fn line<'a>(name: &'a str, description: Option<&'a str>, names: &'a [String]) -> CatalogLine<'a> {
    CatalogLine {
        name,
        description,
        tool_count: names.len(),
        tool_names: names,
        has_resources: false,
        discovered: true,
    }
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|&name| name.to_owned()).collect()
}

const HINT: &str = "Tools on these servers are not loaded. Find them with mcp_search, then call \
                    them with mcp_call as server__tool.";

#[test]
fn no_servers_no_section() {
    assert_eq!(catalog_section(&[]), None);
}

#[test]
fn one_server() {
    let tools = names(&["create_issue", "list_issues"]);
    let section = catalog_section(&[line("github", Some("The owner's GitHub."), &tools)]);
    assert_eq!(
        section.unwrap(),
        format!(
            "## MCP servers\n{HINT}\n- github: The owner's GitHub. 2 tools: create_issue, \
             list_issues."
        )
    );
}

#[test]
fn three_servers_with_every_kind_of_line() {
    let github = names(&["add_issue_comment", "create_issue"]);
    let notes = names(&["append_note"]);
    let home = Vec::new();
    let mut lines = [
        line("github", Some("主人的 GitHub 仓库、issue 和 PR"), &github),
        line("notes", None, &notes),
        line("home", Some("家里的灯\n和空调。"), &home),
    ];
    lines[0].tool_count = 41;
    lines[1].has_resources = true;
    lines[2].discovered = false;
    assert_eq!(
        catalog_section(&lines).unwrap(),
        format!(
            "## MCP servers\n{HINT} Read resources with mcp_read.\n\
             - github: 主人的 GitHub 仓库、issue 和 PR. 41 tools: add_issue_comment, \
             create_issue, …\n\
             - notes: 1 tool: append_note; resources.\n\
             - home: 家里的灯 和空调. Tools not discovered yet."
        )
    );
}

#[test]
fn the_mcp_read_hint_needs_resources() {
    let tools = names(&["fetch"]);
    let plain = catalog_section(&[line("fetch", None, &tools)]).unwrap();
    assert!(!plain.contains("mcp_read"));
    assert!(!plain.contains("resources"));

    let mut with = line("fetch", None, &tools);
    with.has_resources = true;
    let marked = catalog_section(&[with]).unwrap();
    assert!(marked.contains("Read resources with mcp_read."));
    assert!(marked.ends_with("1 tool: fetch; resources."));
}

#[test]
fn an_empty_description_is_skipped() {
    let tools = names(&["fetch"]);
    let section = catalog_section(&[line("fetch", Some("  \n "), &tools)]).unwrap();
    assert!(section.ends_with("\n- fetch: 1 tool: fetch."));
}

#[test]
fn an_oversized_section_drops_tool_names() {
    let tools = (0..300)
        .map(|index| format!("tool_with_a_long_name_{index:03}"))
        .collect::<Vec<_>>();
    let few = names(&["fetch"]);
    let mut home = line("home", None, &[]);
    home.discovered = false;
    let lines = [
        line("big", Some("Many tools"), &tools),
        line("fetch", None, &few),
        home,
    ];
    assert_eq!(
        catalog_section(&lines).unwrap(),
        format!(
            "## MCP servers\n{HINT}\n- big: Many tools. 300 tools.\n- fetch: 1 tool.\n\
             - home: Tools not discovered yet."
        )
    );
}

#[test]
fn a_section_at_the_budget_keeps_tool_names() {
    let tool = |len: usize| vec!["x".repeat(len)];
    let base = catalog_section(&[line("s", None, &tool(1))]).unwrap();
    let fill = tool(1 + CATALOG_BUDGET - base.chars().count());
    let exact = catalog_section(&[line("s", None, &fill)]).unwrap();
    assert_eq!(exact.chars().count(), CATALOG_BUDGET);
    assert!(exact.contains("- s: 1 tool: xx"));
    let over = tool(2 + CATALOG_BUDGET - base.chars().count());
    let degraded = catalog_section(&[line("s", None, &over)]).unwrap();
    assert!(degraded.ends_with("- s: 1 tool."));
}

#[test]
fn clip_cuts_whole_characters() {
    assert_eq!(clip("hello", 5), "hello");
    assert_eq!(clip("hello", 3), "hel…");
    assert_eq!(clip("猫🐈é", 2), "猫🐈…");
    assert_eq!(clip("", 0), "");
}

#[test]
fn one_line_collapses_whitespace_and_controls() {
    assert_eq!(one_line("  a\n\tb \u{1b}[31m c  "), "a b [31m c");
    assert_eq!(one_line(""), "");
}
