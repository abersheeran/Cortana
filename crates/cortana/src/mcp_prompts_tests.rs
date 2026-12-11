use std::sync::Arc;

use cortana_core::{InMemoryTapeStore, Tape};
use serde_json::{Map, Value, json};

use super::*;
use crate::terminal::Terminal;

fn card(format: Format, request: &ApprovalRequest<'_>) -> String {
    let (_, scope) = approval_options(request);
    super::card(format, request, scope.as_ref())
}

fn target<'a>(name: &'a str, description: &'a str, arguments: &'a Value) -> Target<'a> {
    Target {
        name,
        title: None,
        description,
        arguments,
        site: None,
        page: None,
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
        sites: false,
        can_remember: true,
        reason: None,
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
fn cards_show_a_site_and_clip_the_current_page_when_present() {
    let arguments = json!({});
    let mut click = target("browser_click", "Click the button.", &arguments);
    click.site = Some("x.com:3000");
    let html = card(Format::Html, &request(None, click));
    assert!(html.contains("\n网站：x.com:3000\n"), "{html}");
    assert!(!html.contains("当前页面"), "{html}");

    let page = format!("https://www.x.com:3000/a?b=1&long={}", "x".repeat(1_000));
    click.page = Some(&page);
    let html = card(Format::Html, &request(None, click));
    assert!(html.contains("网站：x.com:3000\n当前页面：https://www.x.com:3000/a?b=1&amp;long="));
    let plain = card(Format::Plain, &request(None, click));
    let line = plain
        .lines()
        .find(|line| line.starts_with("当前页面："))
        .unwrap();
    assert!(line.starts_with("当前页面：https://www.x.com:3000/a?b=1&long="));
    assert!(line.len() <= 500 && line.ends_with('…'), "{line}");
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
        sites: false,
        can_remember: true,
        reason: None,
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
        site: None,
        page: None,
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
        sites: false,
        can_remember: true,
        reason: None,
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
    let decide = |line: &str| approval(ApprovalOptions::Always.terminal_reply(line.into()));
    assert!(matches!(decide("1"), Approval::Allow));
    assert!(matches!(decide(" 2 "), Approval::AllowAlways));
    for line in ["3", "", "   "] {
        assert!(matches!(decide(line), Approval::Deny(None)));
    }
    for line in ["Use the other repo", "4"] {
        assert!(matches!(decide(line), Approval::Deny(Some(note)) if note == line));
    }
}

#[test]
fn site_choices_use_two_telegram_rows_and_number_the_terminal_choices_in_order() {
    let site = ApprovalOptions::Site("x.com".into());
    let buttons = site.buttons();
    let rows = buttons
        .iter()
        .map(|row| {
            row.iter()
                .map(|button| (button.label.as_str(), button.data.as_str()))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        [
            vec![("允许", "session"), ("始终允许此网站", "site")],
            vec![("拒绝", "deny")]
        ]
    );
    for data in ["allow", "session", "topic"] {
        assert_eq!(
            site.reply(Reply::Button(data.into())),
            Some(ApprovalChoice::AllowTopic)
        );
    }
    assert_eq!(
        site.reply(Reply::Button("site".into())),
        Some(ApprovalChoice::AllowSite("x.com".into()))
    );
    assert_eq!(
        ApprovalOptions::Always.reply(Reply::Button("site".into())),
        None
    );
    let buttons = ApprovalOptions::Always.buttons();
    assert_eq!(buttons.len(), 1);
    assert_eq!(
        buttons[0]
            .iter()
            .map(|button| button.data.as_str())
            .collect::<Vec<_>>(),
        ["allow", "always", "deny"]
    );

    let body = site.terminal_prompt("MCP 工具请求".into(), TERMINAL_HINT);
    assert_eq!(
        body,
        format!("MCP 工具请求\n1. 允许\n2. 始终允许此网站\n3. 拒绝\n{TERMINAL_HINT}")
    );
    assert_eq!(site.terminal_reply("1".into()), ApprovalChoice::AllowTopic);
    assert_eq!(
        site.terminal_reply(" 2 ".into()).outcome(),
        "已始终允许此网站：x.com"
    );
    assert!(matches!(
        approval(site.terminal_reply("2".into())),
        Approval::AllowSite
    ));
    assert!(matches!(
        approval(site.terminal_reply("3".into())),
        Approval::Deny(None)
    ));
    assert!(
        matches!(approval(site.terminal_reply("请用另一个页面".into())), Approval::Deny(Some(note)) if note == "请用另一个页面")
    );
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
    let bot = Owners::default();
    let (channel, _api) = crate::channels::fake_telegram().await;
    bot.set_telegram(Some(channel));
    let terminal = Owners::new(None, Some(Terminal::default()));
    let arguments = json!({});
    for (owner, tape) in [
        (&bot, "cli"),
        (&bot, "telegram:invalid"),
        (&terminal, "telegram:123"),
        (&terminal, "cortana:task:1"),
    ] {
        let run = run(tape);
        let reason = format!(
            "No owner prompt channel is available for {}.",
            crate::channels::origin_name(tape)
        );
        assert!(matches!(
            owner.approve(&run, &request(None, target("create_issue", "", &arguments))).await,
            Approval::Deny(Some(note)) if note == reason
        ));
        assert_eq!(
            owner
                .notify(&run, "Open the link")
                .await
                .unwrap_err()
                .to_string(),
            reason
        );
        let asked = owner
            .ask(
                tape,
                "运行 notes / standup 需要参数 team",
                &PromptContext::default(),
            )
            .await;
        assert_eq!(asked.unwrap_err().to_string(), reason);
    }
}

#[tokio::test]
async fn telegram_mcp_approval_quotes_the_turn_and_notices_have_plain_text() {
    let owners = Owners::default();
    let (channel, api) = crate::channels::fake_telegram().await;
    owners.set_telegram(Some(channel));
    let origin = format!("telegram:{}", crate::test_support::USER);
    let mut run = run(&format!("{origin}~t2"));
    run.state = Arc::new(Map::from_iter([
        (cortana_live::ORIGIN.into(), json!(&origin)),
        (
            cortana_topic::TOPIC_STATE_KEY.into(),
            json!(cortana_topic::TopicState {
                id: 2,
                title: "审批话题".into(),
                tape: format!("{origin}~t2"),
                reply_to: Some(17),
            }),
        ),
    ]));
    {
        let arguments = json!({});
        let request = request(None, target("create_issue", "", &arguments));
        let work = owners.approve(&run, &request);
        tokio::pin!(work);
        tokio::select! {
            result = &mut work => panic!("approval ended before it was answered: {result:?}"),
            () = api.wait("sendMessage", |call| {
                call.body["reply_parameters"]["message_id"] == 17
                    && call.body["text"].as_str().unwrap().contains("MCP 工具请求")
                    && !call.body["text"].as_str().unwrap().contains("审批话题")
            }) => (),
        }
    }
    owners.notify(&run, "Check complete").await.unwrap();
    assert_eq!(
        api.matching("sendMessage", |call| call.body["text"] == "Check complete"),
        1
    );
}

#[test]
fn site_and_explicit_ask_cards_offer_only_the_applicable_choices() {
    let arguments = json!({});
    let mut request = request(None, target("browser_evaluate", "", &arguments));
    request.sites = true;
    request.target.site = Some("example.test:8443");

    for (site, can_remember, site_known, choices) in [
        (true, true, true, &["session", "site", "deny"][..]),
        (true, true, false, &["allow", "deny"][..]),
        (true, false, true, &["allow", "deny"][..]),
        (false, true, false, &["allow", "always", "deny"][..]),
        (false, false, false, &["allow", "deny"][..]),
    ] {
        request.sites = site;
        request.can_remember = can_remember;
        request.target.site = site_known.then_some("example.test:8443");
        let (options, _) = approval_options(&request);
        assert_eq!(
            options
                .buttons()
                .into_iter()
                .flatten()
                .map(|button| button.data)
                .collect::<Vec<_>>(),
            choices
        );
        let text = card(Format::Html, &request);
        if site {
            assert_browser_card(&text);
        }
        assert!(!text.contains("话题"));
        assert!(!text.contains("本次会话"));
        assert_eq!(text.contains("原因：规则要求每次询问"), !can_remember);
        assert_eq!(
            text.contains(
                "允许：在当前上下文或该后台任务内放行 example.test:8443 及其子域名上的常规浏览与交互（提交敏感信息、修改数据或上传文件时仍会询问）"
            ),
            site && can_remember && site_known
        );
        if !can_remember {
            assert!(options.reply(Reply::Button("session".into())).is_none());
            assert!(options.reply(Reply::Button("topic".into())).is_none());
            assert!(options.reply(Reply::Button("site".into())).is_none());
            assert!(options.reply(Reply::Button("always".into())).is_none());
        }
    }

    request.target = resource("notes://fixture", None, None);
    request.can_remember = false;
    assert!(card(Format::Html, &request).contains("原因：规则要求每次询问"));
    request.can_remember = true;
    assert!(matches!(
        approval_options(&request),
        (ApprovalOptions::Always, None)
    ));
    assert!(
        ApprovalOptions::Site("example.test".into())
            .reply(Reply::Button("always".into()))
            .is_none()
    );
}

fn assert_browser_card(html: &str) {
    for generic in ["MCP 工具请求", "工具：", "⚠"] {
        assert!(!html.contains(generic), "{html}");
    }
    assert!(html.len() <= BODY_LIMIT, "{}", html.len());
}

#[test]
fn website_access_cards_show_the_destination_and_only_nontrivial_arguments() {
    let url = "https://example.test/?a=<value>&b=2";
    for (tool, arguments, pure) in [
        ("browser_navigate", json!({"url":url}), true),
        ("browser_tabs", json!({"action":"new", "url":url}), true),
        (
            "browser_tabs",
            json!({"action":"new", "url":url, "unused":null}),
            true,
        ),
        (
            "browser_tabs",
            json!({"action":"new", "url":url, "ref":"target"}),
            false,
        ),
        ("browser_navigate", json!({"url":url, "flag":false}), false),
        ("browser_tabs", json!({"action":"select", "url":url}), false),
    ] {
        let mut request = request(
            Some("Browser <profile>"),
            target(tool, "description", &arguments),
        );
        request.sites = true;
        request.reason = Some("访问 <新网站>");
        request.target.site = Some("example.test");
        let html = card(Format::Html, &request);
        assert_browser_card(&html);
        assert!(
            html.starts_with(concat!(
                "<b>网站访问请求</b>\n网站：example.test\n",
                "目标地址：https://example.test/?a=&lt;value&gt;&amp;b=2\n",
                "服务器：github（Browser &lt;profile&gt;）\n原因：访问 &lt;新网站&gt;\n允许："
            )),
            "{html}"
        );
        assert_eq!(html.contains("参数：\n<pre>"), !pure, "{html}");
        assert_eq!(html.ends_with("</pre>"), !pure);
    }

    let arguments = json!({"function":"() => document.querySelector('<table>')", "url":url});
    let mut request = request(
        None,
        target("browser_evaluate", "Evaluate JavaScript", &arguments),
    );
    request.sites = true;
    request.target.site = Some("example.test");
    request.target.page = Some("https://example.test/home?x=1&y=2");
    let html = card(Format::Html, &request);
    assert_browser_card(&html);
    assert!(html.contains("当前页面：https://example.test/home?x=1&amp;y=2"));
    assert!(!html.contains("目标地址："));
    assert!(html.contains("参数：\n<pre>") && html.contains("&lt;table&gt;"));
}

#[test]
fn browser_confirmation_cards_explain_the_specific_risk_or_ask_rule() {
    let arguments = json!({"element":"<submit>&"});
    for (tool, reason, expected) in [
        (
            "browser_evaluate",
            Some("  将保存\n <资料>  "),
            "将保存 &lt;资料&gt;",
        ),
        ("browser_file_upload", None, "向网页上传本地文件"),
        ("browser_drop", Some(" \n\t "), "向网页上传本地文件"),
        ("browser_click", None, "规则要求每次询问"),
    ] {
        let mut request = request(None, target(tool, "Description", &arguments));
        request.sites = true;
        request.can_remember = false;
        request.reason = reason;
        request.target.site = Some("example.test");
        request.target.page = Some("https://example.test/account");
        let html = card(Format::Html, &request);
        assert_browser_card(&html);
        assert_eq!(
            html,
            format!(
                "<b>网站敏感操作确认</b>\n网站：example.test\n当前页面：https://example.test/account\n原因：{expected}\n服务器：github\n参数：\n<pre>{{&quot;element&quot;:&quot;&lt;submit&gt;&amp;&quot;}}</pre>"
            )
        );
    }

    let arguments = json!({"url":"chrome://settings/?x=<local>"});
    let mut request = request(None, target("browser_navigate", "Description", &arguments));
    request.sites = true;
    request.reason = Some("无法识别网站");
    let html = card(Format::Html, &request);
    assert_browser_card(&html);
    assert!(
        html.starts_with(
            "<b>浏览器操作确认</b>\n服务器：github\n原因：无法识别网站\n参数：\n<pre>"
        )
    );
    assert!(html.contains("&lt;local&gt;"));

    request.can_remember = false;
    request.reason = None;
    let html = card(Format::Html, &request);
    assert_browser_card(&html);
    assert!(
        html.starts_with(concat!(
            "<b>浏览器操作确认</b>\n目标地址：chrome://settings/?x=&lt;local&gt;\n",
            "原因：规则要求每次询问\n服务器：github\n参数：\n<pre>"
        )),
        "{html}"
    );
}

#[test]
fn browser_cards_clip_escaped_fields_and_keep_the_argument_block() {
    let huge = "<&\"🙂".repeat(5_000);
    let arguments = json!({"function": huge});
    let request = ApprovalRequest {
        server: &huge,
        server_description: Some(&huge),
        sites: true,
        can_remember: false,
        reason: Some(&huge),
        target: Target {
            site: Some(&huge),
            page: Some(&huge),
            ..target("browser_evaluate", &huge, &arguments)
        },
    };
    let html = card(Format::Html, &request);
    assert_browser_card(&html);
    let tags = html
        .match_indices('<')
        .map(|(index, _)| &html[index..html[index..].find('>').unwrap() + index + 1])
        .collect::<Vec<_>>();
    assert_eq!(tags, ["<b>", "</b>", "<pre>", "</pre>"]);
    for line in ["网站：", "当前页面：", "原因：", "服务器："] {
        assert!(html.contains(&format!("\n{line}&lt;&amp;&quot;")), "{html}");
    }
    let plain = card(Format::Plain, &request);
    assert_eq!(
        plain
            .lines()
            .find(|line| line.starts_with("原因："))
            .unwrap()
            .chars()
            .count(),
        240
    );
    assert!(html.ends_with("…</pre>"));
}

#[test]
fn custom_approval_reason_replaces_the_default_and_is_escaped_and_clipped() {
    let arguments = json!({});
    let mut request = request(None, target("browser_click", "", &arguments));
    request.can_remember = false;
    request.reason = Some("  可能保存\n\t <修改>  ");
    let html = card(Format::Html, &request);
    assert!(html.contains("\n原因：可能保存 &lt;修改&gt;\n"), "{html}");
    assert!(!html.contains("规则要求每次询问"), "{html}");

    request.reason = Some(" \t\n ");
    assert!(card(Format::Plain, &request).contains("原因：规则要求每次询问"));

    let long = "修改网站数据".repeat(100);
    request.reason = Some(&long);
    request.can_remember = true;
    let text = card(Format::Plain, &request);
    let reason = text
        .lines()
        .find(|line| line.starts_with("原因："))
        .unwrap();
    assert_eq!(reason.chars().count(), 240);
    assert!(reason.ends_with('…'));
}
