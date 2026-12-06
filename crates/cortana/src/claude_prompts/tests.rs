use std::sync::Arc;

use cortana_claude_code::Choice;
use cortana_core::{InMemoryTapeStore, Tape};
use serde_json::{Map, Value, json};

use super::*;

fn session() -> SessionInfo {
    SessionInfo {
        id: "test".into(),
        title: "Fix <feature>".into(),
        cwd: "/tmp/a&b".into(),
    }
}

fn permission(tool: &str, input: Value) -> Permission {
    Permission {
        tool: tool.into(),
        input,
        description: None,
        blocked_path: None,
        can_always: true,
    }
}

fn question(multi_select: bool) -> Question {
    Question {
        question: "Which <option>?".into(),
        header: "A & B".into(),
        options: ["One", "Two", "Three"]
            .into_iter()
            .map(|label| Choice {
                label: label.into(),
                description: format!("Pick <{label}>"),
            })
            .collect(),
        multi_select,
    }
}

#[test]
fn shows_bash_description_command_and_blocked_path_with_html_escaping() {
    let mut request = permission("Bash", json!({"command":"echo \"a < b\" && pwd"}));
    request.description = Some("Display <output>".into());
    request.blocked_path = Some("/tmp/<blocked>".into());
    let html = format::permission(
        Format::Html,
        &session(),
        &request,
        &PromptContext::default(),
    );
    for part in [
        "<b>Claude Code 请求使用 Bash</b>",
        "会话：Fix &lt;feature&gt;",
        "目录：/tmp/a&amp;b",
        "受限路径：/tmp/&lt;blocked&gt;",
        "Display &lt;output&gt;",
        "<pre>echo &quot;a &lt; b&quot; &amp;&amp; pwd</pre>",
    ] {
        assert!(html.contains(part), "{html}");
    }
    let plain = format::permission(
        Format::Plain,
        &session(),
        &request,
        &PromptContext::default(),
    );
    assert!(
        plain.contains("Display <output>\necho \"a < b\" && pwd"),
        "{plain}"
    );
    assert!(!plain.contains("<pre>"));
}

#[test]
fn shows_edit_write_web_and_plan_details() {
    let edit = permission(
        "Edit",
        json!({"file_path":"/a<b.rs","old_string":"let a = 1;","new_string":"let a = 2;"}),
    );
    let html = format::permission(Format::Html, &session(), &edit, &PromptContext::default());
    assert!(
        html.contains("/a&lt;b.rs\n修改前\n<pre>let a = 1;</pre>\n修改后\n<pre>let a = 2;</pre>")
    );
    let multi = permission(
        "MultiEdit",
        json!({"file_path":"/a.rs","edits":[{"old_string":"a","new_string":"b"},{"old_string":"c","new_string":"d"}]}),
    );
    let html = format::permission(Format::Html, &session(), &multi, &PromptContext::default());
    assert!(html.contains("/a.rs\n修改前\n<pre>a</pre>\n修改后\n<pre>b</pre>\n另有 1 处修改"));
    let write = permission(
        "Write",
        json!({
            "file_path":"/out","content":"<new>\n2\n3\n4\n5\n6\n7\n8\n9"
        }),
    );
    let html = format::permission(Format::Html, &session(), &write, &PromptContext::default());
    assert!(html.contains("/out\n<pre>&lt;new&gt;\n2\n3\n4\n5\n6\n7\n8\n…</pre>"));
    assert!(!html.contains("\n9"));
    let notebook = permission(
        "NotebookEdit",
        json!({"notebook_path":"/out.ipynb","new_source":"print(\"Hi\")"}),
    );
    assert!(
        format::permission(
            Format::Html,
            &session(),
            &notebook,
            &PromptContext::default()
        )
        .contains("/out.ipynb\n<pre>print(&quot;Hi&quot;)</pre>")
    );
    let web = permission("WebFetch", json!({"url":"https://example.com/?a=1&b=2"}));
    assert!(
        format::permission(Format::Html, &session(), &web, &PromptContext::default())
            .contains("https://example.com/?a=1&amp;b=2")
    );
    let plan = permission("ExitPlanMode", json!({"plan":"# Plan\n1. Fix <code>"}));
    assert!(
        format::permission(Format::Html, &session(), &plan, &PromptContext::default())
            .contains("# Plan\n1. Fix &lt;code&gt;")
    );
    let fallback = permission("Other", json!({"nested":{"text":"<x>"}}));
    assert!(
        format::permission(
            Format::Html,
            &session(),
            &fallback,
            &PromptContext::default()
        )
        .contains("<pre>{\n  &quot;nested&quot;: {\n    &quot;text&quot;: &quot;&lt;x&gt;&quot;")
    );
}

#[test]
fn bounds_html_even_with_entities_and_unicode_while_showing_full_terminal_plans() {
    let heavy = "<&\"🙂".repeat(12_000);
    let session = SessionInfo {
        title: heavy.clone(),
        cwd: heavy.clone().into(),
        ..session()
    };
    let request = Permission {
        blocked_path: Some(heavy.clone()),
        ..permission("ExitPlanMode", json!({"plan":heavy}))
    };
    let html = format::permission(Format::Html, &session, &request, &PromptContext::default());
    assert!(html.len() <= 3300 && html.contains('…'));
    assert!(html.split('&').skip(1).all(|text| {
        ["lt;", "gt;", "amp;", "quot;", "#39;"]
            .iter()
            .any(|entity| text.starts_with(entity))
    }));
    let plain = format::permission(Format::Plain, &session, &request, &PromptContext::default());
    assert!(plain.ends_with(&heavy));

    let mut question = question(true);
    question.question = heavy.clone();
    question.header = heavy.clone();
    for option in &mut question.options {
        option.label = heavy.clone();
        option.description = heavy.clone();
    }
    assert!(
        format::question(Format::Html, &session, &question, &PromptContext::default()).len()
            <= 3300
    );
    assert!(Format::Html.excerpt(&heavy, 450).len() <= 450);
}

#[test]
fn shows_question_choices_and_joins_multiselect_labels_in_order() {
    let multi = question(true);
    let html = format::question(Format::Html, &session(), &multi, &PromptContext::default());
    assert!(html.contains("<b>A &amp; B</b>\nWhich &lt;option&gt;?"));
    assert!(html.contains("<b>One</b>\nPick &lt;One&gt;"));
    assert!(
        format::question(Format::Plain, &session(), &multi, &PromptContext::default())
            .contains("1. One\nPick <One>")
    );
    let buttons = question_buttons(&multi, &[false, true, false]);
    assert_eq!(buttons[0][0].label, "☐ One");
    assert_eq!(buttons[1][0].label, "☑ Two");
    assert_eq!(buttons[3][0].data, "submit");
    assert_eq!(buttons[3][1].data, "skip");
    assert_eq!(
        terminal_answer(&multi, " 3, 1, 3 ".into()).as_deref(),
        Some("One, Three")
    );
    assert_eq!(terminal_answer(&multi, "4".into()), None);
    assert_eq!(
        terminal_answer(&multi, "Custom, with a comma".into()).as_deref(),
        Some("Custom, with a comma")
    );
    assert_eq!(
        terminal_answer(&question(false), "2".into()).as_deref(),
        Some("Two")
    );
    assert_eq!(
        ApprovalOptions::Always.reply(Reply::Text("do this instead".into())),
        Some(ApprovalChoice::Deny(Some("do this instead".into())))
    );
    assert_eq!(
        ApprovalOptions::Once.reply(Reply::Button("always".into())),
        None
    );
    assert_eq!(
        ApprovalOptions::Once
            .buttons()
            .iter()
            .flatten()
            .map(|button| button.label.as_str())
            .collect::<Vec<_>>(),
        ["允许", "拒绝"]
    );
}

fn run(tape: &str, task_origin: Option<&str>) -> RunContext {
    let state = task_origin.map_or_else(Map::new, |origin| {
        Map::from_iter([("cortana.live.origin".into(), json!(origin))])
    });
    RunContext {
        run_id: "test".into(),
        tape: Tape::new(tape, Arc::new(InMemoryTapeStore::default())),
        state: Arc::new(state),
        step: 1,
    }
}

#[tokio::test]
async fn routes_direct_and_task_prompts_only_to_the_matching_channel() {
    let bot = Owners::default();
    let (channel, _api) = crate::channels::fake_telegram().await;
    bot.set_telegram(Some(channel));
    let terminal = Owners::new(None, Some(Terminal::default()));
    assert!(matches!(
        bot.resolve_destination(&run("telegram:-789", None)).await,
        Some(Destination::Html(HtmlSurface::Telegram(_, -789)))
    ));
    assert!(matches!(
        bot.resolve_destination(&run("cortana:task:4", Some("telegram:123")))
            .await,
        Some(Destination::Html(HtmlSurface::Telegram(_, 123)))
    ));
    assert!(matches!(
        terminal.resolve_destination(&run("cli", None)).await,
        Some(Destination::Terminal(_))
    ));
    assert!(matches!(
        terminal
            .resolve_destination(&run("cortana:task:4", Some("cli")))
            .await,
        Some(Destination::Terminal(_))
    ));
    for (owner, tape) in [
        (&bot, "cli"),
        (&bot, "telegram:invalid"),
        (&terminal, "telegram:123"),
        (&terminal, "unknown"),
    ] {
        let run = run(tape, None);
        assert_eq!(
            owner
                .approve(&run, &session(), &permission("Bash", json!({})))
                .await,
            Approval::Deny(Some(format!(
                "No owner prompt channel is available for {}.",
                crate::channels::origin_name(tape)
            )))
        );
        assert_eq!(owner.answer(&run, &session(), &question(false)).await, None);
    }
}

#[test]
fn background_cards_show_the_source_and_session() {
    let context = PromptContext {
        source: Some(crate::prompt_surface::PromptSource::Task(4)),
        reply_to: Some(17),
    };
    let body = format::question(Format::Plain, &session(), &question(false), &context);
    assert!(body.contains("来源：后台任务\n会话：Fix <feature>"));
    assert!(!body.contains("话题："));
}
