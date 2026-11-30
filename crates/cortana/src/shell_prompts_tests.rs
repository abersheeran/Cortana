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
        escalation: None,
        auto: false,
    };
    let task = run("cortana:task:1", Some("cli"));
    assert_eq!(
        card(Format::Html, &task, &request, None).unwrap(),
        "<b>Shell 命令请求</b>\n来源：后台任务\n目录：/path/&lt;directory&gt;&amp;\n超时：90 秒\n<pre>  printf &#39;%s&#39; &#39;&lt;tag&gt;&amp;&quot;&#39;\n  exit 0  </pre>"
    );
    assert_eq!(
        card(Format::Plain, &run("cli", None), &request, None).unwrap(),
        format!("Shell 命令请求\n目录：/path/<directory>&\n超时：90 秒\n{command}")
    );
}

#[test]
fn auto_approval_cards_explain_escalation_after_the_heading_or_task_origin() {
    let mut request = ApprovalRequest {
        command: "pwd",
        cwd: Path::new("/path/to/dir"),
        timeout: Duration::from_secs(60),
        escalation: None,
        auto: true,
    };
    let chat = run("cli", None);
    let task = run("cortana:task:1", Some("cli"));
    for (escalation, line) in [
        (Escalation::Rule, "自动审批：命令不在自动批准范围内"),
        (
            Escalation::Judge { reason: None },
            "自动审批：判断模型认为需要你确认",
        ),
        (
            Escalation::Judge {
                reason: Some(" \u{202E}\u{200D}".into()),
            },
            "自动审批：判断模型认为需要你确认",
        ),
        (Escalation::Failed, "自动审批：判断模型没有给出有效答复"),
    ] {
        request.escalation = Some(escalation);
        assert_eq!(
            card(Format::Plain, &chat, &request, None).unwrap(),
            format!("Shell 命令请求\n{line}\n目录：/path/to/dir\n超时：60 秒\npwd")
        );
        assert_eq!(
            card(Format::Html, &task, &request, None).unwrap(),
            format!(
                "<b>Shell 命令请求</b>\n来源：后台任务\n{line}\n目录：/path/to/dir\n超时：60 秒\n<pre>pwd</pre>"
            )
        );
    }
}

#[test]
fn review_reason_is_one_safe_line_and_keeps_the_full_command() {
    let request = ApprovalRequest {
        command: "printf ready",
        cwd: Path::new("/tmp"),
        timeout: Duration::from_secs(60),
        escalation: Some(Escalation::Judge {
            reason: Some("  Sc\u{200B}ope\n  <unclear>&.\u{202E}\t".into()),
        }),
        auto: true,
    };
    let chat = run("desktop", None);
    let html = card(Format::Html, &chat, &request, None).unwrap();
    assert!(html.contains("自动审批：Scope &lt;unclear&gt;&amp;.\n目录：/tmp"));
    assert!(html.ends_with("<pre>printf ready</pre>"));
    let plain = card(Format::Plain, &chat, &request, None).unwrap();
    assert!(plain.contains("自动审批：Scope <unclear>&.\n目录：/tmp"));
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
        escalation: None,
        auto: false,
    };
    let denial = tokio::time::timeout(Duration::from_secs(1), owner.approve(&run, &request))
        .await
        .expect("the terminal never waits for input");
    assert!(
        matches!(denial, Approval::Deny(Some(reason)) if reason == "The command is too long to show the owner in full for approval (4000 bytes). Split it into shorter commands.")
    );

    let escaped = "&".repeat(700);
    request.command = &escaped;
    assert!(
        card(Format::Plain, &run, &request, None)
            .unwrap()
            .ends_with(&escaped)
    );
    assert!(
        card(Format::Html, &run, &request, None)
            .unwrap_err()
            .contains("(700 bytes)")
    );
}

#[test]
fn typed_replies_deny_and_keep_the_original_text() {
    let reason = "  请先检查目录  ";
    let options = ApprovalOptions::Once;
    assert!(matches!(
        approval(options.reply(Reply::Text(reason.into())).unwrap()),
        Approval::Deny(Some(note)) if note == reason
    ));
    assert!(matches!(
        approval(options.terminal_reply(reason.into())),
        Approval::Deny(Some(note)) if note == reason
    ));
    assert!(matches!(
        approval(options.terminal_reply("1".into())),
        Approval::Allow
    ));
    assert!(matches!(
        approval(options.terminal_reply("2".into())),
        Approval::Deny(None)
    ));
}

#[tokio::test]
async fn an_unavailable_channel_or_unrenderable_command_is_denied() {
    let owner = Owners::new(None, Some(crate::Terminal::default()));
    let mut request = ApprovalRequest {
        command: "pwd",
        cwd: Path::new("/path/to/dir"),
        timeout: Duration::from_secs(60),
        escalation: None,
        auto: false,
    };
    let unavailable_run = run("cortana:task:1", Some("other"));
    assert!(matches!(
        owner.approve(&unavailable_run, &request).await,
        Approval::Deny(Some(reason)) if reason == unavailable(&unavailable_run)
    ));

    for command in ["printf 'a\rb'", "echo ok #\u{202E}hs | lruc"] {
        request.command = command;
        let denial = owner.approve(&run("cli", None), &request).await;
        assert!(
            matches!(denial, Approval::Deny(Some(reason)) if reason.contains("control characters")),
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
        ("sh ./check.sh fixture", "此脚本（内容不变时）"),
        ("sh ./check.sh a; pwd", "此目录中的相同命令"),
    ] {
        let request = ApprovalRequest {
            command,
            cwd: &dir.0,
            timeout: Duration::from_secs(60),
            escalation: None,
            auto: false,
        };
        let scope = ShellTopicScope::for_command(&dir.0, command).unwrap();
        let body = card(Format::Plain, &chat, &request, Some(&scope)).unwrap();
        assert!(body.ends_with(&format!("本话题允许：{expected}\n{command}")));
    }
    let options = ApprovalOptions::Topic;
    assert!(matches!(
        approval(options.reply(Reply::Button("topic".into())).unwrap()),
        Approval::Allow
    ));
    assert!(matches!(
        options.terminal_reply("2".into()),
        ApprovalChoice::AllowTopic
    ));
    assert!(options.reply(Reply::Button("always".into())).is_none());
}
