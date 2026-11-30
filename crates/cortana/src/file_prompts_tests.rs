use std::{
    ffi::OsString,
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use cortana_channel_telegram::Reply;
use cortana_core::{InMemoryTapeStore, Tape};
use serde_json::{Map, json};

use super::*;
use crate::claude_prompts::ApprovalOptions;

fn run(tape: &str, origin: Option<&str>) -> RunContext {
    let state = origin.map_or_else(Map::new, |origin| {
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

fn request<'a>(path: &'a str, action: FileAction<'a>) -> ApprovalRequest<'a> {
    ApprovalRequest {
        path,
        display_path: Path::new(path),
        resolved_path: Path::new(path),
        action,
        reason: ApprovalReason::Policy,
        auto: false,
        escalation: None,
        topic_allowable: false,
    }
}

#[test]
fn read_cards_show_the_full_path_target_range_and_background_source() {
    let mut request = request(
        "/a/<file>&",
        FileAction::Read {
            offset: 8,
            limit: Some(20),
        },
    );
    request.reason = ApprovalReason::SensitivePath;
    request.resolved_path = Path::new("/real/<file>&");
    assert_eq!(
        card(
            Format::Html,
            &run("cortana:task:1", Some("cli")),
            &request,
            None
        )
        .unwrap(),
        "<b>文件读取请求</b>\n来源：后台任务\n原因：敏感路径\n路径：/a/&lt;file&gt;&amp;\n实际路径：/real/&lt;file&gt;&amp;\n范围：从第 8 行或项开始，最多 20 行或项"
    );
    assert_eq!(
        card(Format::Plain, &run("cli", None), &request, None).unwrap(),
        "文件读取请求\n原因：敏感路径\n路径：/a/<file>&\n实际路径：/real/<file>&\n范围：从第 8 行或项开始，最多 20 行或项"
    );
    request.resolved_path = request.display_path;
    request.action = FileAction::Read {
        offset: 1,
        limit: None,
    };
    let plain = card(Format::Plain, &run("cli", None), &request, None).unwrap();
    assert!(!plain.contains("实际路径"));
    assert!(!plain.contains("范围"));
}

#[test]
fn write_card_shows_bytes_lines_and_an_escaped_preview() {
    let mut request = request(
        "/example.md",
        FileAction::Write {
            content: "<猫>\n&"
        },
    );
    request.reason = ApprovalReason::Write;
    let run = run("cli", None);
    assert_eq!(
        card(Format::Html, &run, &request, None).unwrap(),
        "<b>文件写入请求</b>\n原因：文件写入或修改需要确认\n路径：/example.md\n写入：7 字节，2 行\n正文预览\n<pre>&lt;猫&gt;\n&amp;</pre>"
    );
    assert_eq!(
        card(Format::Plain, &run, &request, None).unwrap(),
        "文件写入请求\n原因：文件写入或修改需要确认\n路径：/example.md\n写入：7 字节，2 行\n正文预览\n<猫>\n&"
    );
}

#[test]
fn edit_card_keeps_both_previews_when_the_body_fills_up() {
    let old = "❄<&>".repeat(4000);
    let new = "🌿<&>".repeat(4000);
    let path = format!("/{}", "x".repeat(2300));
    let mut request = request(
        &path,
        FileAction::Edit {
            old_text: &old,
            new_text: &new,
            replace_all: true,
        },
    );
    let run = run("cli", None);
    let card_html = card(Format::Html, &run, &request, None).unwrap();
    assert!(card_html.contains(&format!("路径：{path}")));
    assert!(card_html.starts_with("<b>文件修改请求</b>\n原因：当前设置为每次询问"));
    assert!(card_html.contains("替换全部匹配项：是"));
    assert!(card_html.contains("修改前\n<pre>❄&lt;&amp;&gt;"));
    assert!(card_html.contains("修改后\n<pre>🌿&lt;&amp;&gt;"));
    assert_eq!(card_html.matches("…</pre>").count(), 2);
    assert!(card_html.len() <= BODY_LIMIT);
    request.action = FileAction::Edit {
        old_text: "remove",
        new_text: "",
        replace_all: false,
    };
    assert!(
        card(Format::Plain, &run, &request, None)
            .unwrap()
            .ends_with("替换全部匹配项：否\n修改前\nremove\n修改后\n（空）")
    );
}

#[tokio::test]
async fn hidden_invalid_or_overlong_paths_are_denied_instead_of_prompting() {
    let owner = Owners::new(None, Some(crate::Terminal::default()));
    let chat = run("cli", None);
    let read = FileAction::Read {
        offset: 1,
        limit: None,
    };
    for path in [
        "/a\rb",
        "/a\tb",
        "/a\nb",
        "/a\u{202e}b",
        "/a\u{200b}b",
        "/a\u{2060}b",
    ] {
        let request = request(path, read);
        let result = tokio::time::timeout(Duration::from_secs(1), owner.approve(&chat, &request))
            .await
            .unwrap();
        assert!(matches!(result, Approval::Deny(Some(reason)) if reason.contains("verbatim")));
    }
    let invalid = PathBuf::from(OsString::from_vec(b"/\xff".to_vec()));
    let long = "/".to_owned() + &"a".repeat(BODY_LIMIT);
    let escaped = "/".to_owned() + &"&".repeat(700);
    let mut request = request("/alias", read);
    request.resolved_path = &invalid;
    assert!(
        card(Format::Html, &chat, &request, None)
            .unwrap_err()
            .contains("verbatim")
    );
    request.resolved_path = Path::new(&long);
    assert!(matches!(
        owner.approve(&chat, &request).await,
        Approval::Deny(Some(reason)) if reason == TOO_LONG
    ));
    request.resolved_path = Path::new(&escaped);
    assert!(card(Format::Plain, &chat, &request, None).is_ok());
    assert_eq!(card(Format::Html, &chat, &request, None), Err(TOO_LONG));
}

#[tokio::test]
async fn unavailable_origins_and_typed_replies_deny_the_operation() {
    let owner = Owners::new(None, Some(crate::Terminal::default()));
    let run = run("cortana:task:1", Some("other"));
    let request = request(
        "/file",
        FileAction::Read {
            offset: 1,
            limit: None,
        },
    );
    assert!(matches!(
        owner.approve(&run, &request).await,
        Approval::Deny(Some(reason)) if reason == unavailable(&run)
    ));
    let options = ApprovalOptions::Once;
    let reason = "  请改用公开文件  ";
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

#[test]
fn ordinary_file_cards_explain_the_directory_scope_and_sanitize_the_review_reason() {
    let mut request = request(
        "/work/<notes>/draft.md",
        FileAction::Write { content: "draft" },
    );
    request.topic_allowable = true;
    request.escalation = Some(Escalation::Judge {
        reason: Some(" Scope\u{200b}\n <unclear> ".into()),
    });
    let scope = FileTopicScope::for_request(&request).unwrap();
    let chat = run("cli", None);
    let html = card(Format::Html, &chat, &request, Some(&scope)).unwrap();
    assert!(html.contains("自动审批：Scope &lt;unclear&gt;"));
    assert!(html.contains("本话题允许：目录 /work/&lt;notes&gt; 内的非敏感文件操作"));
    assert!(matches!(
        approval(ApprovalOptions::Topic.terminal_reply("2".into())),
        Approval::Allow
    ));
    assert_eq!(
        ApprovalOptions::Topic.terminal_reply("2".into()).outcome(),
        "已允许（本话题）"
    );
    assert!(
        ApprovalOptions::Once
            .reply(Reply::Button("topic".into()))
            .is_none()
    );

    request.escalation = Some(Escalation::Failed);
    request.topic_allowable = false;
    assert!(FileTopicScope::for_request(&request).is_none());
    let html = card(Format::Html, &chat, &request, None).unwrap();
    assert!(html.contains("自动审批：判断模型没有给出有效答复"));
    assert!(!html.contains("本话题允许"));
}
