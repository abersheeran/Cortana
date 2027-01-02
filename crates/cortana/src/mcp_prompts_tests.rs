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
        page_context: None,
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
        action_summary: None,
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
        action_summary: None,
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
        page_context: None,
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
        action_summary: None,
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
async fn selected_tab_rechecks_channel_and_isolation_even_with_bypass() {
    let mut isolated = run("cortana:subagent:1");
    isolated.state = Arc::new(Map::from_iter([(
        cortana_subagent::SUBAGENT_ID_KEY.into(),
        json!("1"),
    )]));
    let page = "https://app.example";
    let args = json!({"existing":true,"profile":"chrome","action":"new","url":page});
    let key =
        |arguments| mcp_tool_key("web", "browser_tabs", arguments, None, None, false).denial_key();
    let mut variant = args.clone();
    variant["background"] = json!(true);
    variant["url"] = json!("https://app.example/");
    assert_eq!(key(&args), key(&variant));
    let args = args.as_object().unwrap();
    for bypass in [false, true] {
        let owner = Owners::default().with_bypass(bypass);
        let current = run("desktop");
        assert!(owner.selected_tab_authorized(&current, "web", args).await);
        assert!(!owner.selected_tab_authorized(&isolated, "web", args).await);
        assert!(
            !owner
                .selected_tab_authorized(
                    &run(crate::owner_scope::BLOCKED_OWNER_DESTINATION),
                    "web",
                    args,
                )
                .await
        );
        // The reserved handle neither approves a legacy handoff nor a write.
        for (method, destination) in [
            ("EXISTING_READ", page),
            ("EXISTING_CONTROL", page),
            ("POST", "https://app.example/save"),
        ] {
            assert!(
                !owner
                    .approve_network(
                        &current,
                        page,
                        method,
                        &[destination.to_owned()],
                        None,
                        false
                    )
                    .await
            );
        }
    }
}

#[tokio::test]
async fn live_action_without_an_owner_never_uses_bypass_or_a_site_grant() {
    let page = "https://app.example";
    let preview = [page.into(), "发送".into(), "测试聊天".into()];
    let owner = Owners::default().with_bypass(true);
    let current = run("desktop");
    let selected = json!({"existing":true,"profile":"chrome","action":"new","url":page});
    assert!(
        owner
            .selected_tab_authorized(&current, "web", selected.as_object().unwrap())
            .await
    );
    for (tool, args) in [
        ("browser_click", json!({"tabId":"t1", "ref":"e1"})),
        (
            "browser_type",
            json!({"tabId":"t1", "ref":"e2", "text":"草稿"}),
        ),
    ] {
        assert!(
            !owner
                .approve_live_action(&current, "web", tool, args.as_object().unwrap(), &preview)
                .await
        );
    }
    assert!(current.tape.entries().await.unwrap().is_empty());
}

#[test]
fn live_action_card_quotes_untrusted_fields_and_redacts_input_before_clipping() {
    let card = |text| {
        live_action_card(
            Format::Html,
            "测试任务",
            "https://app.example",
            "发送 <b>测试</b>",
            "聊天 & 讨论\n新行",
            text,
        )
    };
    let click = card(None);
    for expected in [
        "原页操作确认",
        "测试任务",
        "https://app.example",
        "本次点击",
        "WebSocket",
        "发送 &lt;b&gt;测试&lt;/b&gt;",
        "聊天 &amp; 讨论 新行",
        "发送消息",
    ] {
        assert!(click.contains(expected), "{click}");
    }
    assert!(!click.contains("拟输入内容"));
    let input = card(Some("你好 <同事>"));
    assert!(input.contains("本次输入") && input.contains("点击发送仍需单独确认"));
    assert!(input.contains("你好 &lt;同事&gt;"));
    assert!(card(Some("")).contains("清空输入框"));
    for sensitive in ["token=private-example", "123456"] {
        let prompt = card(Some(sensitive));
        assert!(prompt.contains("已隐藏敏感内容") && !prompt.contains(sensitive));
    }
    let long = "文".repeat(2500);
    let clipped = card(Some(&long));
    assert!(clipped.len() <= BODY_LIMIT && clipped.contains('…'));
}

#[tokio::test]
async fn network_bypass_applies_only_to_reviewable_script_reads() {
    let owners = Owners::default().with_bypass(true);
    let run = run("desktop");
    let page = "https://example.test";
    let dest = &["https://cdn.example.test".to_owned()];
    assert!(
        owners
            .approve_network(&run, page, "READ", dest, Some("Script"), true)
            .await
    );
    for (method, kind, auto) in [
        ("READ", None, true),
        ("READ", Some("api"), true),
        ("READ", Some("Image"), true),
        ("READ", Some("Script"), false),
        ("EXISTING_READ", None, true),
        ("EXISTING_CONTROL", None, true),
        ("POST", Some("Script"), true),
        ("PATCH", None, true),
        ("PUT", None, true),
        ("DELETE", None, true),
    ] {
        assert!(
            !owners
                .approve_network(&run, page, method, dest, kind, auto)
                .await
        );
    }
    assert_eq!(run.tape.entries().await.unwrap().len(), 1);
}

#[test]
fn network_cards_describe_the_pending_choice_and_its_exact_scope() {
    let page = "https://site.example";
    let origin = "https://assets.example";
    let script = network_card(page, "READ", origin, Some("Script"));
    assert!(script.contains("第三方脚本") && script.contains(page) && script.contains(origin));
    assert!(!script.contains("只读 API"));
    let read = network_card(page, "EXISTING_READ", page, None);
    let control = network_card(page, "EXISTING_CONTROL", page, None);
    assert!(read.contains("只读，不刷新") && !read.contains("允许点击"));
    assert!(control.contains("未保存内容可能丢失") && control.contains("写入仍需逐次确认"));
    assert!(TELEGRAM_HINT.contains("等待你的选择") && !TELEGRAM_HINT.contains("消息：拒绝"));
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
                "允许：在当前上下文或该后台任务内访问 example.test:8443 及其子域名。为完成你的明确要求，可直接填写并提交必要信息。超出范围、涉及凭据或上传本地文件时仍会询问。"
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

#[tokio::test]
async fn subagent_peekaboo_is_disabled_and_parent_peekaboo_passes_when_no_leases_exist() {
    let owners = Owners::default();
    let _ = owners.peekaboo.set(vec!["peekaboo".into()]);
    assert!(!owners.allows_subagent_server("peekaboo"));

    // Parent Peekaboo calls with hotkeys / app / clipboard pass pre-gates when no subagent holds leases.
    let parent_ctx = ToolContext {
        run: run("cli"),
        call: cortana_core::ToolCall {
            id: "c1".into(),
            name: "mcp_call".into(),
            arguments: json!({}),
        },
    };
    let mut args: Map<String, Value> = serde_json::from_value(json!({
        "keys": "cmd+c",
        "app": "Safari",
        "foreground": true
    }))
    .unwrap();
    owners
        .pre_authorize_gate(&parent_ctx, "peekaboo", "hotkey", &args)
        .await
        .unwrap();
    owners
        .pre_call_gate(&parent_ctx, "peekaboo", "hotkey", &mut args)
        .await
        .unwrap();

    // Subagent browser mode detection & approval card tagging.
    let mut iso_run = run("cortana:subagent:1");
    iso_run.state = Arc::new(Map::from_iter([
        (cortana_subagent::SUBAGENT_ID_KEY.into(), json!("1")),
        (cortana_subagent::SUBAGENT_LABEL_KEY.into(), json!("查资料")),
        (
            cortana_subagent::SUBAGENT_BROWSER_MODE_KEY.into(),
            json!("isolated"),
        ),
    ]));
    assert!(owners.use_isolated_browser(&iso_run));
    assert!(tagged(&iso_run, true, Format::Plain, "body".into()).contains("独立隔离浏览器"));

    let mut shared_run = run("cortana:subagent:2");
    shared_run.state = Arc::new(Map::from_iter([
        (cortana_subagent::SUBAGENT_ID_KEY.into(), json!("2")),
        (
            cortana_subagent::SUBAGENT_LABEL_KEY.into(),
            json!("看登录页"),
        ),
        (
            cortana_subagent::SUBAGENT_BROWSER_MODE_KEY.into(),
            json!("shared"),
        ),
    ]));
    assert!(!owners.use_isolated_browser(&shared_run));
    assert!(tagged(&shared_run, true, Format::Plain, "body".into()).contains("共享已登录浏览器"));
}

fn assert_browser_card(html: &str) {
    for generic in [
        "MCP 工具请求",
        "工具：",
        "⚠",
        "参数：",
        "<pre>",
        "browser_evaluate",
        "document.",
    ] {
        assert!(!html.contains(generic), "{html}");
    }
    assert!(html.len() <= BODY_LIMIT, "{}", html.len());
}

#[test]
fn website_access_cards_show_the_destination_and_never_raw_arguments() {
    let url = "https://example.test/?a=<value>&b=2";
    for (tool, arguments, pure) in [
        ("browser_navigate", json!({"url":url}), true),
        ("browser_navigate", json!({"tabId":"t1", "url":url}), true),
        (
            "browser_tabs",
            json!({"action":"new", "url":url, "background":true}),
            true,
        ),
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
            )),
            "{html}"
        );
        assert!(html.contains("来源：github（Browser &lt;profile&gt;）"));
        assert!(html.contains("需确认原因：访问 &lt;新网站&gt;"));
        assert!(html.contains("允许："));
        assert_eq!(html.contains("操作目标："), !pure, "{html}");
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
    assert!(html.contains("执行脚本") && !html.contains("&lt;table&gt;"));
}

#[test]
fn browser_focus_card_warns_about_foreground_without_claiming_a_visit() {
    let args = json!({"action":"focus","tabId":"t2","url":"https://ignored.test/"});
    let mut req = request(None, target("browser_tabs", "", &args));
    req.sites = true;
    for format in [Format::Html, Format::Plain] {
        let body = card(format, &req);
        assert!(body.contains("浏览器操作确认"), "{body}");
        assert!(body.contains("前置显示标签页"), "{body}");
        assert!(body.contains("该标签页将被切到浏览器前台"), "{body}");
        assert!(!body.contains("ignored.test"), "{body}");
    }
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
        assert!(html.starts_with(
            "<b>网站敏感操作确认</b>\n网站：example.test\n当前页面：https://example.test/account"
        ));
        for label in [
            "操作目标：",
            "操作目的：",
            "预计后果：",
            "需确认原因：",
            "来源：github",
            expected,
        ] {
            assert!(html.contains(label), "{html}");
        }
    }

    let arguments = json!({"url":"chrome://settings/?x=<local>"});
    let mut request = request(None, target("browser_navigate", "Description", &arguments));
    request.sites = true;
    request.reason = Some("无法识别网站");
    let html = card(Format::Html, &request);
    assert_browser_card(&html);
    assert!(html.starts_with("<b>浏览器操作确认</b>"));
    assert!(html.contains("需确认原因：无法识别网站"));
    assert!(html.contains("&lt;local&gt;"));

    request.can_remember = false;
    request.reason = None;
    let html = card(Format::Html, &request);
    assert_browser_card(&html);
    assert!(html.contains("目标地址：chrome://settings/?x=&lt;local&gt;"));
    assert!(html.contains("需确认原因：规则要求每次询问"));
}

#[test]
fn browser_cards_clip_escaped_fields_and_omit_code() {
    let huge = "<&\"🙂".repeat(5_000);
    let arguments = json!({"function": huge});
    let request = ApprovalRequest {
        server: &huge,
        server_description: Some(&huge),
        sites: true,
        can_remember: false,
        reason: Some(&huge),
        action_summary: None,
        target: Target {
            site: Some(&huge),
            page: Some(&huge),
            ..target("browser_evaluate", &huge, &arguments)
        },
    };
    for format in [Format::Html, Format::Plain] {
        let text = card(format, &request);
        assert_browser_card(&text);
        for label in ["网站：", "当前页面：", "需确认原因：", "来源："] {
            assert!(text.contains(label), "{text}");
        }
        assert!(text.contains('…'));
        if matches!(format, Format::Html) {
            assert!(text.contains("&lt;&amp;&quot;"));
            assert_eq!(text.matches('<').count(), 2);
        }
    }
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

#[test]
fn browser_fallback_cards_explain_controls_and_consequences_without_private_values() {
    let page = cortana_mcp::BrowserPageContext {
        source: "cache".into(),
        page_title: Some("项目 <团队>".into()),
        elements: vec![cortana_mcp::InspectedElement {
            reference: "e1219".into(),
            role: "button".into(),
            name: "更新".into(),
            found: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    for (tool, action) in [
        ("browser_click", "点击"),
        ("browser_type", "填写"),
        ("browser_fill_form", "填写表单"),
        ("browser_select_option", "更改选项"),
        ("browser_hover", "指针"),
        ("browser_drag", "拖动"),
        ("browser_press_key", "回车键"),
        ("browser_handle_dialog", "确认弹窗"),
        ("browser_file_upload", "上传本地文件"),
        ("browser_drop", "上传本地文件"),
        ("browser_evaluate", "执行脚本"),
        ("other", "执行浏览器操作"),
    ] {
        let args = json!({"target":"e1219","element":"验证码：654321","text":"p4ssword","key":"Enter","accept":true,"function":"() => fetch('/private', {body:document.cookie, method:'POST'})"});
        let mut req = request(None, target(tool, "", &args));
        req.sites = true;
        req.target.page_context = Some(&page);
        req.target.site = Some("example.test");
        req.target.page = Some("https://example.test/?token=actualSecret");
        req.can_remember = false;
        for reason in [None, Some(BROWSER_REVIEW_FAILED)] {
            req.reason = reason;
            for format in [Format::Html, Format::Plain] {
                let body = card(format, &req);
                assert_browser_card(&body);
                assert!(
                    body.contains("「更新」按钮") && body.contains(action),
                    "{body}"
                );
                assert!(body.contains(if matches!(format, Format::Html) {
                    "项目 &lt;团队&gt;"
                } else {
                    "项目 <团队>"
                }));
                for private in [
                    "actualSecret",
                    "654321",
                    "p4ssword",
                    "e1219",
                    "/private",
                    "target",
                    "function",
                ] {
                    assert!(!body.contains(private), "{body}");
                }
                if tool == "browser_evaluate" {
                    assert!(body.contains("Cookie") && body.contains("网络请求"));
                }
                if let Some(reason) = reason {
                    assert!(body.contains(reason));
                }
            }
        }
    }
}

#[test]
fn unknown_elements_are_disclosed_even_with_a_reviewer_summary() {
    let args = json!({"target":"e1","element":"查看"});
    let summary = cortana_mcp::SiteActionSummary {
        element: Some("未核实的假按钮".into()),
        purpose: Some("填写验证码：456789".into()),
        ..Default::default()
    };
    for source in ["unavailable", "snapshot"] {
        let ctx = cortana_mcp::BrowserPageContext {
            source: source.into(),
            elements: vec![Default::default()],
            ..Default::default()
        };
        let mut req = request(None, target("browser_click", "", &args));
        req.sites = true;
        req.action_summary = Some(&summary);
        req.target.page_context = Some(&ctx);
        let html = card(Format::Html, &req);
        assert!(html.contains("未能读取到该目标元素") && html.contains("无法确认具体操作对象"));
        assert!(!html.contains("假按钮") && !html.contains("456789"));
    }
}

#[test]
fn browser_card_urls_keep_document_paths_and_redact_secrets() {
    let url = "https://example.test/document.pdf?token=secretVal";
    let args = json!({"url":url});
    let mut req = request(None, target("browser_navigate", "", &args));
    req.sites = true;
    req.target.site = Some("example.test");
    for page in [None, Some(url)] {
        req.target.page = page;
        let html = card(Format::Html, &req);
        assert!(html.contains("网站：example.test"));
        assert!(html.contains("https://example.test/document.pdf"), "{html}");
        assert!(
            !html.contains("secretVal") && !html.contains("已隐藏代码或原始参数"),
            "{html}"
        );
    }
    req.target.site = Some("document.example.test");
    req.target.page = Some("https://document.example.test/a=>b");
    let plain = card(Format::Plain, &req);
    assert!(plain.contains("网站：document.example.test"));
    assert!(plain.contains("当前页面：https://document.example.test/a=>b"));
    assert!(plain.contains("访问 document.example.test 及其子域名"));
    assert!(!plain.contains("已隐藏代码或原始参数"));
}

#[test]
fn browser_script_fallback_flags_dynamic_code_and_websockets() {
    for (function, risk) in [
        ("() => new Function('return 1')()", "混淆"),
        ("() => new WebSocket('wss://example.test')", "网络请求"),
    ] {
        let args = json!({"function":function});
        let mut req = request(None, target("browser_evaluate", "", &args));
        req.sites = true;
        req.can_remember = false;
        let text = card(Format::Plain, &req);
        assert!(text.contains(risk), "{text}");
        assert!(!text.contains("new ") && !text.contains("wss://"));
    }
}
