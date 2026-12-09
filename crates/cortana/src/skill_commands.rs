//! Owner commands and replies for installed skills.

use std::{fmt::Write, path::Path};

use cortana_skills::{
    EnableResult, FileStatus, Finding, InstallReport, Review, SkillList, SkillRecord, Skills,
};

use crate::{
    app::Conversation,
    mcp_prompts::{clip, one_line},
};

pub(super) const USAGE: &str = "用法：
/skill 查看已安装的 skill
/skill install <来源> [仓库内路径] 安装并检查 skill
/skill enable <名字> 确认后启用 skill
/skill remove <名字> 删除 skill";

pub(super) async fn respond(
    skills: &Skills,
    home: Option<&Path>,
    tape: &str,
    input: &str,
    conversation: Option<&dyn Conversation>,
) -> String {
    let Some(words) = shlex::split(input.trim()) else {
        return USAGE.into();
    };
    let words = words.iter().map(String::as_str).collect::<Vec<_>>();
    match words.as_slice() {
        [] => match skills.list().await {
            Ok(list) => listing(list),
            Err(error) => format!("无法查看 skill：{}", display(&error.to_string(), 2_000)),
        },
        ["install", source] | ["install", source, _] => {
            if let Some(conversation) = conversation
                && conversation
                    .send(None, "正在安装并检查 skill，可能需要几分钟。")
                    .await
                    .is_err()
            {
                tracing::warn!(
                    channel = crate::channels::origin_name(tape),
                    "Failed to send skill install acknowledgement"
                );
            }
            match skills.install(source, words.get(2).copied(), home).await {
                Ok(report) => installed(report),
                Err(error) => format!("安装 skill 失败：{}", display(&error.to_string(), 2_500)),
            }
        }
        ["enable", name] => {
            let label = display(name, 200);
            match skills.enable(name).await {
                Ok(EnableResult::Enabled) => format!("已按你的确认启用 {label}。"),
                Ok(EnableResult::AlreadyEnabled) => format!("{label} 已启用。"),
                Ok(EnableResult::Unknown) => format!("没有找到 skill {label}。"),
                Ok(EnableResult::ReinstallRequired) => {
                    format!("{label} 的内容已改动或文件缺失。请用 /skill install 重新安装。")
                }
                Err(error) => format!("启用 skill 失败：{}", display(&error.to_string(), 2_000)),
            }
        }
        ["remove", name] => {
            let label = display(name, 200);
            match skills.remove(name).await {
                Ok(true) => format!("已删除 {label}。"),
                Ok(false) => format!("没有找到 skill {label}。"),
                Err(error) => format!("删除 skill 失败：{}", display(&error.to_string(), 2_000)),
            }
        }
        _ => USAGE.into(),
    }
}

fn listing(list: SkillList) -> String {
    if list.installed.is_empty() && list.unrecorded.is_empty() {
        return "还没有安装 skill。发送 /skill install <来源> [仓库内路径] 安装。".into();
    }
    let mut reply = String::from("Skills");
    for (record, files) in list.installed {
        let status = match files {
            FileStatus::Changed => "内容已改动",
            FileStatus::Missing => "文件缺失",
            FileStatus::Matched if record.owner_enabled => match &record.review {
                Review::Failed { .. } => "检查未完成，由主人启用",
                _ => "检查发现可能的风险，由主人启用",
            },
            FileStatus::Matched if record.enabled => "已启用",
            FileStatus::Matched if matches!(record.review, Review::Failed { .. }) => {
                "未启用（检查未完成）"
            }
            FileStatus::Matched => "未启用（检查发现可能的风险）",
        };
        let source = source(&record);
        let description = display(&record.description, 160);
        let _ = write!(
            reply,
            "\n- {} · {status} · 来自 {source} · {description}",
            record.name
        );
    }
    for name in list.unrecorded {
        let _ = write!(reply, "\n- {} · 未经安装，未加载", display(&name, 200));
    }
    reply
}

fn installed(report: InstallReport) -> String {
    let record = report.record;
    let name = &record.name;
    let source = source(&record);
    let mut reply = format!("已安装 {name}（来自 {source}）");
    match &record.review {
        Review::Passed => reply.push_str("，检查未发现风险，已启用。"),
        Review::Flagged { findings } => {
            reply.push_str("，检查发现可能的风险，暂不启用：");
            append_findings(&mut reply, findings);
            let _ = write!(
                reply,
                "\n确认没问题后发送 /skill enable {name} 启用，或发送 /skill remove {name} 删除。"
            );
        }
        Review::Failed { error, findings } => {
            let _ = write!(
                reply,
                "，但检查没有完成（{}），暂不启用。",
                display(error, 500)
            );
            if !findings.is_empty() {
                reply.push_str("\n已发现的风险：");
                append_findings(&mut reply, findings);
            }
            let _ = write!(
                reply,
                "\n可以重新发送安装命令再检查一次，或确认后发送 /skill enable {name}。"
            );
        }
    }
    if !report.unreviewed.is_empty() {
        reply.push_str("\nCortana 不读取这些二进制文件，检查未覆盖：");
        for path in report.unreviewed {
            let _ = write!(reply, "\n- {}", display(&path, 240));
        }
    }
    reply
}

fn append_findings(reply: &mut String, findings: &[Finding]) {
    const LIMIT: usize = 30;
    for finding in findings.iter().take(LIMIT) {
        let path = display(&finding.file, 200);
        let line = finding
            .line
            .map_or_else(String::new, |line| format!(":{line}"));
        let text = display(&format!("{}：{}", finding.risk, finding.detail), 300);
        let _ = write!(reply, "\n- {path}{line} {text}");
    }
    if findings.len() > LIMIT {
        let _ = write!(reply, "\n另有 {} 条风险。", findings.len() - LIMIT);
    }
}

fn source(record: &SkillRecord) -> String {
    let mut source = display(&record.source, 500);
    if let Some(reference) = &record.git_ref {
        let _ = write!(source, " @ {}", display(reference, 160));
    }
    if let Some(path) = &record.subpath {
        let _ = write!(source, " / {}", display(path, 240));
    }
    source
}

fn display(text: &str, limit: usize) -> String {
    let text = clip(&one_line(text), limit);
    let mut output = String::new();
    for ch in text.chars() {
        if ch.is_control() {
            output.push('\u{fffd}');
        } else {
            if "\\\x60*_[\\]<>~".contains(ch) {
                output.push('\\');
            }
            output.push(ch);
        }
    }
    output
}
