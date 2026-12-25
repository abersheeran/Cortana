use super::*;
use crate::{
    approvals::{DenialKey, TopicScope},
    claude_prompts::{
        ApprovalChoice, ApprovalOptions, Destination, Owners,
        format::{Body, Format},
        html_approval_with, terminal_approval,
    },
};

pub(super) async fn authorize(
    owners: &Owners,
    run: &RunContext,
    w: &Window,
    action: &str,
) -> Result<(), String> {
    if !owners.is_run_authorized(run).await {
        return Err("Authorization revoked.".into());
    }
    let key = DenialKey::Application(w.pid, w.app_name.clone());
    if let Some(reason) = owners.active_denial(run, &key).await {
        return Err(reason);
    }
    if owners
        .app()
        .is_some_and(|app| app.approvals.app_allowed(run, w.pid, &w.app_name))
    {
        return Ok(());
    }
    let (channel, destination) = owners
        .resolve_destination_with_channel(run)
        .await
        .ok_or("Owner unavailable.")?;
    let format = match &destination {
        Destination::Html(_) => Format::Html,
        Destination::Terminal(_) => Format::Plain,
    };
    let mut body = Body::start(format, &crate::subagents::title(run, "后台窗口操作请求"));
    body.line(&format!("应用 {}（PID {}）", w.app_name, w.pid), 500);
    body.line(&format!("窗口 {} · {}", w.window_id, w.title), 600);
    body.line(&format!("操作 {action}"), 180);
    body.line(
        "本话题允许此应用将允许当前话题或任务继续操作该进程的窗口。",
        300,
    );
    let context = owners.prompt_context(run).await;
    let _guard = owners.blocking_approval_guard(run);
    let decision = owners
        .dedup_blocking(run, key.clone(), || async {
            let options = ApprovalOptions::Application;
            match destination {
                Destination::Html(surface) => {
                    html_approval_with(
                        owners,
                        run,
                        surface,
                        &body.text,
                        "回复文字以拒绝。",
                        options,
                        &context,
                        |_| {},
                    )
                    .await
                }
                Destination::Terminal(t) => {
                    terminal_approval(t, body.text, "输入编号或回复文字拒绝。", options).await
                }
            }
            .map_err(|e| e.to_string())
        })
        .await?;
    match &decision {
        ApprovalChoice::Deny(note) => {
            owners.record_denial(run, key, note.as_deref()).await;
            return Err("Owner denied this application.".into());
        }
        ApprovalChoice::Allow | ApprovalChoice::AllowTopic => owners.record_topic_choice(
            run,
            &channel,
            &decision,
            Some(TopicScope::Application(w.pid, w.app_name.clone())),
        ),
        _ => return Err("Invalid application grant.".into()),
    }
    if !owners.is_run_authorized(run).await {
        return Err("Authorization revoked.".into());
    }
    Ok(())
}
