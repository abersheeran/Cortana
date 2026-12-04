use std::{path::Path, sync::Arc, time::Duration};

use cortana_channel_telegram::Reply;
use cortana_core::{InMemoryTapeStore, Tape};
use serde_json::{Map, json};

use super::*;
use crate::claude_prompts::ApprovalOptions;

fn run(tape: &str, task_origin: Option<&str>) -> RunContext {
    let state = task_origin.map_or_else(Map::new, |origin| {
        Map::from_iter([
            (cortana_live::ORIGIN.into(), json!(origin)),
            (cortana_live::TASK_ID.into(), json!(1)),
        ])
    });
    RunContext {
        run_id: "test".into(),
        tape: Tape::new(tape, Arc::new(InMemoryTapeStore::default())),
        state: Arc::new(state),
        step: 1,
    }
}

#[test]
fn a_task_card_contains_the_complete_escaped_command_and_working_directory() {
    let command = "  printf '%s' '<tag>&\"'\n  exit 0  ";
    let request = ApprovalRequest {
        command,
        cwd: Path::new("/path/<directory>&"),
        timeout: Duration::from_secs(90),
    };
    let task = run("cortana:task:1", Some("cli"));
    assert_eq!(
        card(Format::Html, &task, &request, "确认", None).unwrap(),
        "<b>Shell 命令请求</b>\n来源：后台任务\n原因：确认\n目录：/path/&lt;directory&gt;&amp;\n超时：90 秒\n<pre>  printf &#39;%s&#39; &#39;&lt;tag&gt;&amp;&quot;&#39;\n  exit 0  </pre>"
    );
    assert_eq!(
        card(Format::Plain, &run("cli", None), &request, "确认", None).unwrap(),
        format!("Shell 命令请求\n原因：确认\n目录：/path/<directory>&\n超时：90 秒\n{command}")
    );
}

#[test]
fn cards_show_the_reason_after_the_heading_or_task_origin() {
    let request = ApprovalRequest {
        command: "pwd",
        cwd: Path::new("/path/to/dir"),
        timeout: Duration::from_secs(60),
    };
    for (format, context, heading) in [
        (Format::Plain, run("cli", None), "Shell 命令请求"),
        (
            Format::Html,
            run("cortana:task:1", Some("cli")),
            "<b>Shell 命令请求</b>\n来源：后台任务",
        ),
    ] {
        let body = card(format, &context, &request, "命中 shell.ask 规则", None).unwrap();
        assert!(body.starts_with(&format!(
            "{heading}\n原因：命中 shell.ask 规则\n目录：/path/to/dir"
        )));
    }
}

#[test]
fn review_reason_is_one_safe_line_and_keeps_the_full_command() {
    let request = ApprovalRequest {
        command: "printf ready",
        cwd: Path::new("/tmp"),
        timeout: Duration::from_secs(60),
    };
    let chat = run("desktop", None);
    let html = card(Format::Html, &chat, &request, "Scope <unclear>&.", None).unwrap();
    assert!(html.contains("原因：Scope &lt;unclear&gt;&amp;.\n目录：/tmp"));
    assert!(html.ends_with("<pre>printf ready</pre>"));
    let plain = card(Format::Plain, &chat, &request, "Scope <unclear>&.", None).unwrap();
    assert!(plain.contains("原因：Scope <unclear>&.\n目录：/tmp"));
}

#[tokio::test]
async fn the_owner_is_not_asked_if_the_full_command_does_not_fit() {
    let owner = Owners::new(None, Some(crate::Terminal::default()));
    let run = run("cli", None);
    let command = "a".repeat(4000);
    let mut request = ApprovalRequest {
        command: &command,
        cwd: Path::new("/path/to/dir"),
        timeout: Duration::from_secs(60),
    };
    let denial = tokio::time::timeout(
        Duration::from_secs(1),
        owner.ask_shell(&run, &request, "确认", None, false, None),
    )
    .await
    .expect("the terminal never waits for input");
    assert!(
        matches!(denial, Authorization::Deny { reason: Some(reason), .. } if reason == "The command is too long to show the owner in full for approval (4000 bytes). Split it into shorter commands.")
    );

    let escaped = "&".repeat(700);
    request.command = &escaped;
    assert!(
        card(Format::Plain, &run, &request, "确认", None)
            .unwrap()
            .ends_with(&escaped)
    );
    assert!(
        card(Format::Html, &run, &request, "确认", None)
            .unwrap_err()
            .contains("(700 bytes)")
    );
}

#[test]
fn typed_replies_deny_and_keep_the_original_text() {
    let reason = "  请先检查目录  ";
    let options = ApprovalOptions::Once;
    assert!(matches!(
        approval(options.reply(Reply::Text(reason.into())).unwrap(), None),
        Authorization::Deny { reason: Some(note), .. } if note == reason
    ));
    assert!(matches!(
        approval(options.terminal_reply(reason.into()), None),
        Authorization::Deny { reason: Some(note), .. } if note == reason
    ));
    assert!(matches!(
        approval(options.terminal_reply("1".into()), None),
        Authorization::Allow { .. }
    ));
    assert!(matches!(
        approval(options.terminal_reply("2".into()), None),
        Authorization::Deny { reason: None, .. }
    ));
}

#[tokio::test]
async fn an_unavailable_channel_or_unrenderable_command_is_denied() {
    let owner = Owners::new(None, Some(crate::Terminal::default()));
    let mut request = ApprovalRequest {
        command: "pwd",
        cwd: Path::new("/path/to/dir"),
        timeout: Duration::from_secs(60),
    };
    let unavailable_run = run("cortana:task:1", Some("other"));
    assert!(matches!(
        owner.ask_shell(&unavailable_run, &request, "确认", None, false, None).await,
        Authorization::Deny { reason: Some(reason), .. } if reason == unavailable(&unavailable_run)
    ));

    for command in ["printf 'a\x1bb'", "echo ok #\u{202E}hs | lruc"] {
        request.command = command;
        let denial = owner
            .ask_shell(&run("cli", None), &request, "确认", None, false, None)
            .await;
        assert!(
            matches!(denial, Authorization::Deny { reason: Some(reason), .. } if reason.contains("control characters")),
            "{command:?}"
        );
    }
}

#[test]
fn shell_topic_cards_describe_the_grant_before_the_full_command() {
    let dir = crate::test_support::Temp::new();
    let script = dir.0.join("check.sh");
    std::fs::write(&script, "printf ready").unwrap();
    let chat = run("cli", None);
    for (command, expected) in [
        ("sh ./check.sh fixture", "check.sh（脚本内容不变时）"),
        ("sh ./check.sh a; pwd", "中的命令 sh ./check.sh a; pwd"),
        ("git status --short", "git status（单条命令的词前缀）"),
    ] {
        let request = ApprovalRequest {
            command,
            cwd: &dir.0,
            timeout: Duration::from_secs(60),
        };
        let scope = ShellTopicScope::for_command(&dir.0, &CommandLine::parse(command)).unwrap();
        let body = card(Format::Plain, &chat, &request, "确认", Some(&scope)).unwrap();
        assert!(body.ends_with(&format!("{expected}\n{command}")));
    }
    let options = ApprovalOptions::Topic;
    assert!(matches!(
        approval(options.reply(Reply::Button("topic".into())).unwrap(), None),
        Authorization::Allow { .. }
    ));
    assert!(matches!(
        options.terminal_reply("2".into()),
        ApprovalChoice::AllowTopic
    ));
    assert!(options.reply(Reply::Button("always".into())).is_none());
}
