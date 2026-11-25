use std::sync::Arc;

use cortana_channel_telegram::{Client, TelegramConfig};
use cortana_core::{InMemoryTapeStore, Tape};
use cortana_mcp::{ResourceTarget, Target};
use serde_json::{Map, Value, json};

use super::*;
use crate::{claude_prompts::terminal_approval_reply, terminal::Terminal};

fn target<'a>(name: &'a str, description: &'a str, arguments: &'a Value) -> Target<'a> {
    Target {
        name,
        title: None,
        description,
        arguments,
        read_only: false,
        destructive: true,
        open_world: true,
        resource: None,
    }
}

fn request<'a>(description: Option<&'a str>, target: Target<'a>) -> ApprovalRequest<'a> {
    ApprovalRequest {
        server: "github",
        server_description: description,
        target,
    }
}

#[test]
fn cards_show_the_server_tool_warnings_and_compact_arguments() {
    let arguments = json!({"owner": "abersheeran", "repo": "cortana"});
    let request = request(
        Some("主人的 GitHub 仓库、issue 和 PR"),
        target(
            "create_issue",
            "Create a new issue\n  in a GitHub repository.",
            &arguments,
        ),
    );
    assert_eq!(
        card(Format::Html, &request),
        "<b>MCP 工具请求</b>\n\
         服务器：github（主人的 GitHub 仓库、issue 和 PR）\n\
         工具：create_issue — Create a new issue in a GitHub repository.\n\
         ⚠ 可能修改外部数据\n\
         ⚠ 会访问外部网络\n\
         参数：\n\
         <pre>{&quot;owner&quot;:&quot;abersheeran&quot;,&quot;repo&quot;:&quot;cortana&quot;}</pre>"
    );
    assert_eq!(
        card(Format::Plain, &request),
        "MCP 工具请求\n\
         服务器：github（主人的 GitHub 仓库、issue 和 PR）\n\
         工具：create_issue — Create a new issue in a GitHub repository.\n\
         ⚠ 可能修改外部数据\n\
         ⚠ 会访问外部网络\n\
         参数：\n\
         {\"owner\":\"abersheeran\",\"repo\":\"cortana\"}"
    );
}

#[test]
fn cards_leave_out_what_is_missing_and_show_only_applicable_warnings() {
    let arguments = json!({});
    let mut read_only = target("list_issues", " ", &arguments);
    read_only.read_only = true;
    read_only.open_world = false;
    assert_eq!(
        card(Format::Plain, &request(Some("  "), read_only)),
        "MCP 工具请求\n服务器：github\n工具：list_issues\n参数：\n{}"
    );
    let mut closed = target("update_issue", "Update.", &arguments);
    closed.open_world = false;
    let text = card(Format::Plain, &request(None, closed));
    assert!(text.contains("⚠ 可能修改外部数据\n参数："), "{text}");
    assert!(!text.contains("外部网络"), "{text}");
}

#[test]
fn cards_escape_server_text_and_stay_within_one_message() {
    let arguments = json!({"body": "</pre><script>alert(1)</script>"});
    let request = request(
        Some("<b>owner</b> & co"),
        target(
            "evil<tool>",
            "</pre><a href=\"https://evil.example\">Click & approve</a>",
            &arguments,
        ),
    );
    let html = card(Format::Html, &request);
    assert!(
        html.contains("服务器：github（&lt;b&gt;owner&lt;/b&gt; &amp; co）"),
        "{html}"
    );
    assert!(html.contains(
        "工具：evil&lt;tool&gt; — &lt;/pre&gt;&lt;a href=&quot;https://evil.example&quot;&gt;Click &amp; approve&lt;/a&gt;"
    ));
    assert!(html.contains("&lt;script&gt;"), "{html}");
    let tags = html
        .match_indices('<')
        .map(|(index, _)| &html[index..html[index..].find('>').unwrap() + index + 1])
        .collect::<Vec<_>>();
    assert_eq!(tags, ["<b>", "</b>", "<pre>", "</pre>"]);

    let huge = "<&\"🙂".repeat(5_000);
    let arguments = json!({"text": huge});
    let request = ApprovalRequest {
        server: "github",
        server_description: Some(&huge),
        target: target(&huge, &huge, &arguments),
    };
    let html = card(Format::Html, &request);
    assert!(html.len() <= BODY_LIMIT, "{}", html.len());
    assert!(html.starts_with("<b>MCP 工具请求</b>") && html.ends_with("</pre>"));
}

fn resource<'a>(uri: &'a str, template: Option<&'a str>, size: Option<u64>) -> Target<'a> {
    static NO_ARGUMENTS: Value = Value::Null;
    Target {
        name: uri,
        title: None,
        description: "",
        arguments: &NO_ARGUMENTS,
        read_only: true,
        destructive: false,
        open_world: true,
        resource: Some(ResourceTarget {
            uri,
            template,
            size,
            truncated: false,
        }),
    }
}

#[test]
fn resource_cards_show_the_uri_template_and_size() {
    let notes = |target| ApprovalRequest {
        server: "notes",
        server_description: Some("主人的笔记"),
        target,
    };
    let weekly = resource(
        "notes://weekly/2026-W47",
        Some("notes://weekly/{week}"),
        None,
    );
    assert_eq!(
        card(Format::Plain, &notes(weekly)),
        "MCP 资源读取请求\n\
         服务器：notes（主人的笔记）\n\
         资源：notes://weekly/2026-W47\n\
         模板：notes://weekly/{week}"
    );
    let mut big = resource("notes://archive/all", None, Some(30_000));
    big.resource.as_mut().unwrap().truncated = true;
    assert_eq!(
        card(Format::Plain, &notes(big)),
        "MCP 资源读取请求\n\
         服务器：notes（主人的笔记）\n\
         资源：notes://archive/all\n\
         大小：~30 KB\n\
         ⚠ 预计 30 KB，将被截断"
    );
    let html = card(
        Format::Html,
        &request(None, resource("x://a?<b>&c", Some("x://{q}"), Some(512))),
    );
    assert_eq!(
        html,
        "<b>MCP 资源读取请求</b>\n\
         服务器：github\n\
         资源：x://a?&lt;b&gt;&amp;c\n\
         模板：x://{q}\n\
         大小：~1 KB"
    );
}

#[test]
fn arguments_are_cut_to_fifteen_hundred_characters() {
    let arguments = json!({"text": "a".repeat(3_000)});
    let request = request(None, target("write", "", &arguments));
    let text = card(Format::Plain, &request);
    let shown = text.rsplit_once("参数：\n").unwrap().1;
    assert_eq!(shown.chars().count(), ARGUMENT_CHARS);
    assert!(shown.starts_with("{\"text\":\"aa") && shown.ends_with("a…"));
    assert_eq!(clip("short", ARGUMENT_CHARS), "short");
    assert_eq!(clip("字字字", 3), "字字字");
    assert_eq!(clip("字字字字", 3), "字字…");
}

#[test]
fn terminal_replies_choose_by_number_or_deny_with_text() {
    let decide = |line: &str| approval(terminal_approval_reply(line.into(), true));
    assert_eq!(decide("1"), Approval::Allow);
    assert_eq!(decide(" 2 "), Approval::AllowAlways);
    assert_eq!(decide("3"), Approval::Deny(None));
    assert_eq!(
        decide("Use the other repo"),
        Approval::Deny(Some("Use the other repo".into()))
    );
    assert_eq!(decide(""), Approval::Deny(None));
    assert_eq!(decide("   "), Approval::Deny(None));
    assert_eq!(decide("4"), Approval::Deny(Some("4".into())));
}

fn run(tape: &str) -> RunContext {
    RunContext {
        run_id: "test".into(),
        tape: Tape::new(tape, Arc::new(InMemoryTapeStore::default())),
        state: Arc::new(Map::new()),
        step: 1,
    }
}

#[tokio::test]
async fn approvals_and_notices_without_an_owner_channel_are_refused() {
    let bot = OwnerPrompts::Telegram(
        Client::new(&TelegramConfig::new("1:offline", Default::default())).unwrap(),
    );
    let terminal = OwnerPrompts::Terminal(Terminal::default());
    let arguments = json!({});
    for (owner, tape) in [
        (&bot, "cli"),
        (&bot, "telegram:invalid"),
        (&terminal, "telegram:123"),
        (&terminal, "cortana:task:1"),
    ] {
        let run = run(tape);
        let reason = format!("No owner prompt channel is available for {tape}.");
        assert_eq!(
            owner
                .approve(&run, &request(None, target("create_issue", "", &arguments)))
                .await,
            Approval::Deny(Some(reason.clone()))
        );
        assert_eq!(
            owner
                .notify(&run, "Open the link")
                .await
                .unwrap_err()
                .to_string(),
            reason
        );
        let asked = owner.ask(tape, "运行 notes / standup 需要参数 team").await;
        assert_eq!(asked.unwrap_err().to_string(), reason);
    }
}
