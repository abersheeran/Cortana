//! File approvals in the conversation where the operation originated.

use std::{borrow::Cow, sync::Arc};

use async_trait::async_trait;
use cortana_core::RunContext;
use cortana_files::{
    ApprovalRequest, Approver, Authorization, DeferredApproval, FileAction, FileSnapshot,
};
use cortana_live::is_task;

use crate::policy::{ApprovalMode, LocalPolicy, Verdict, authorization, hidden_path};

use crate::approvals::{Card, FileTopicScope, Key, Pending, TopicScope, topic_options};
use crate::claude_prompts::{
    ApprovalChoice, Destination, Owners,
    format::{BODY_LIMIT, Body, Format},
    html_approval_with, terminal_approval, unavailable,
};

const TELEGRAM_HINT: &str = "回复这条消息：拒绝，并告诉 Cortana 应该怎么做。";
const TERMINAL_HINT: &str = "输入选项编号；或者输入文字，表示拒绝并告诉 Cortana 应该怎么做。";
const TOO_LONG: &str = "The file path is too long to show in full for approval.";

pub(crate) struct FileAuthorizer {
    pub(crate) owners: Arc<Owners>,
    pub(crate) policy: LocalPolicy,
}

#[async_trait]
impl Approver for FileAuthorizer {
    async fn authorize(&self, run: &RunContext, request: &ApprovalRequest<'_>) -> Authorization {
        let owners = &self.owners;
        if !owners.is_run_authorized(run).await {
            return Authorization::Deny(Some(
                "Telegram access is no longer authorized for this conversation.".into(),
            ));
        }
        if cortana_subagent::is_subagent(run) {
            if let Some(reason) = owners
                .active_denial(run, &authorization::file_key(request))
                .await
            {
                return Authorization::Deny(Some(reason));
            }
            if crate::subagents::files::private(run, request) {
                return Authorization::allow("private_scratch");
            }
        }
        if self.policy.file_mode == ApprovalMode::Allow {
            return Authorization::Allow {
                basis: "allow_all",
                snapshot: None,
            };
        }
        let denial_key = authorization::file_key(request);
        if let Some(reason) = owners.active_denial(run, &denial_key).await {
            return Authorization::Deny(Some(reason));
        }
        let decision = self
            .policy
            .file(request, || {
                request.path_resolved
                    && owners
                        .app()
                        .is_some_and(|app| app.approvals.file_allowed(run, request.resolved_path))
            })
            .await;
        if !owners.is_run_authorized(run).await {
            return Authorization::Deny(Some(
                "Telegram access is no longer authorized for this conversation.".into(),
            ));
        }
        match decision {
            Ok((Verdict::Allow(basis), snapshot)) => Authorization::Allow { basis, snapshot },
            Ok((Verdict::Ask { reason, once }, snapshot)) => {
                let scope = (!once && request.path_resolved)
                    .then(|| FileTopicScope::for_path(&self.policy.paths, request.resolved_path))
                    .flatten();
                owners
                    .ask_file(
                        run,
                        request,
                        &reason,
                        scope,
                        self.policy.file_mode == ApprovalMode::Auto,
                        snapshot,
                    )
                    .await
            }
            Err(error) => Authorization::Deny(Some(error.to_string())),
        }
    }
}

impl Owners {
    async fn ask_file(
        &self,
        run: &RunContext,
        request: &ApprovalRequest<'_>,
        reason: &str,
        mut scope: Option<FileTopicScope>,
        deferred: bool,
        snapshot: Option<FileSnapshot>,
    ) -> Authorization {
        let denial_key = authorization::file_key(request);
        let Some((channel, destination)) = self.resolve_destination_with_channel(run).await else {
            return Authorization::Deny(Some(unavailable(run)));
        };
        let format = match destination {
            Destination::Html(_) => Format::Html,
            Destination::Terminal(_) => Format::Plain,
        };
        let body = match card(format, run, request, reason, scope.as_ref()) {
            Ok(body) => body,
            Err(TOO_LONG) if scope.is_some() => {
                scope = None;
                match card(format, run, request, reason, None) {
                    Ok(body) => body,
                    Err(reason) => return Authorization::Deny(Some(reason.into())),
                }
            }
            Err(reason) => return Authorization::Deny(Some(reason.into())),
        };
        let options = topic_options(scope.as_ref());
        let topic_scope = scope.map(TopicScope::File);
        let decision = match destination {
            Destination::Html(surface) if deferred && !cortana_subagent::is_subagent(run) => {
                let Some(app) = self.app() else {
                    return Authorization::Deny(Some(unavailable(run)));
                };
                let action = match request.action {
                    FileAction::Read { .. } => "file_read",
                    FileAction::Write { .. } => "file_write",
                    FileAction::Edit { .. } => "file_edit",
                };
                let path = Format::Plain.excerpt(&request.resolved_path.to_string_lossy(), 600);
                let card = Card {
                    key: Key::file(request),
                    summary: format!("{action}: {path}"),
                    surface,
                    body,
                    hint: TELEGRAM_HINT,
                    options,
                    topic_scope,
                    context: self.prompt_context(run).await,
                };
                return match app.approvals.request(&app, run, card).await {
                    Ok(Pending::New {
                        id,
                        decision,
                        result,
                    }) => Authorization::Pending {
                        deferred: DeferredApproval {
                            id,
                            decision,
                            result,
                        },
                        snapshot,
                    },
                    Ok(Pending::Existing(id)) => Authorization::AlreadyPending(id),
                    Err(error) => Authorization::Deny(Some(error)),
                };
            }
            Destination::Html(surface) => {
                let context = self.prompt_context(run).await;
                let _wait = self.blocking_approval_guard(run);
                self.dedup_blocking(run, denial_key.clone(), || async {
                    html_approval_with(
                        self,
                        run,
                        surface,
                        &body,
                        TELEGRAM_HINT,
                        options,
                        &context,
                        |choice| {
                            self.record_topic_choice(run, &channel, choice, topic_scope);
                        },
                    )
                    .await
                    .map_err(|error| error.to_string())
                })
                .await
            }
            Destination::Terminal(terminal) => {
                let _wait = self.blocking_approval_guard(run);
                self.dedup_blocking(run, denial_key.clone(), || async {
                    let decision = terminal_approval(terminal, body, TERMINAL_HINT, options)
                        .await
                        .map_err(|error| error.to_string());
                    if let Ok(choice) = &decision {
                        self.record_topic_choice(run, &channel, choice, topic_scope);
                    }
                    decision
                })
                .await
            }
        };
        if let Ok(ApprovalChoice::Deny(note)) = &decision {
            self.record_denial(run, denial_key, note.as_deref()).await;
        }
        match decision {
            Ok(decision) => approval(decision, snapshot),
            Err(error) => Authorization::Deny(Some(format!(
                "Could not ask the owner for approval ({error})."
            ))),
        }
    }
}

fn approval(decision: ApprovalChoice, snapshot: Option<FileSnapshot>) -> Authorization {
    match decision {
        ApprovalChoice::Allow | ApprovalChoice::AllowTopic => Authorization::Allow {
            basis: "owner",
            snapshot,
        },
        ApprovalChoice::Deny(reason) => Authorization::Deny(reason),
        ApprovalChoice::AllowAlways | ApprovalChoice::AllowSite(_) => Authorization::Deny(None),
    }
}

fn card(
    format: Format,
    run: &RunContext,
    request: &ApprovalRequest<'_>,
    reason: &str,
    scope: Option<&FileTopicScope>,
) -> Result<String, &'static str> {
    if hidden_path(request.display_path) || hidden_path(request.resolved_path) {
        return Err(
            "The file path contains characters that cannot be shown verbatim for approval.",
        );
    }
    let title = match request.action {
        FileAction::Read { .. } => "文件读取请求",
        FileAction::Write { .. } => "文件写入请求",
        FileAction::Edit { .. } => "文件修改请求",
    };
    let mut body = Body::start(format, &crate::subagents::title(run, title));
    if is_task(run) {
        body.line("来源：后台任务", 80);
    }
    body.line(&format!("原因：{reason}"), 900);
    if !body.line_whole(&format!("路径：{}", request.display_path.display()))
        || (request.display_path != request.resolved_path
            && !body.line_whole(&format!("实际路径：{}", request.resolved_path.display())))
    {
        return Err(TOO_LONG);
    }
    if let Some(scope) = scope
        && !body.line_whole(&scope.description())
    {
        return Err(TOO_LONG);
    }
    match request.action {
        FileAction::Read { offset, limit } => {
            if offset != 1 || limit.is_some() {
                let range = match limit {
                    Some(limit) => format!("范围：从第 {offset} 行或项开始，最多 {limit} 行或项"),
                    None => format!("范围：从第 {offset} 行或项开始"),
                };
                if !body.line_whole(&range) {
                    return Err(TOO_LONG);
                }
            }
        }
        FileAction::Write { content } => {
            if !body.line_whole(&format!(
                "写入：{} 字节，{} 行",
                content.len(),
                content.lines().count()
            )) {
                return Err(TOO_LONG);
            }
            let budget = preview_budget(&body, &["正文预览"])?;
            preview(&mut body, "正文预览", content, budget);
        }
        FileAction::Edit {
            old_text,
            new_text,
            replace_all,
        } => {
            let line = if replace_all {
                "替换全部匹配项：是"
            } else {
                "替换全部匹配项：否"
            };
            if !body.line_whole(line) {
                return Err(TOO_LONG);
            }
            let budget = preview_budget(&body, &["修改前", "修改后"])?;
            preview(&mut body, "修改前", old_text, budget);
            preview(&mut body, "修改后", new_text, budget);
        }
    }
    Ok(body.text)
}

fn preview_budget(body: &Body, labels: &[&str]) -> Result<usize, &'static str> {
    let overhead = labels
        .iter()
        .map(|label| label.len() + 2 + "<pre></pre>".len())
        .sum::<usize>();
    let budget = BODY_LIMIT.saturating_sub(body.text.len() + overhead) / labels.len();
    if budget < "（空）".len() {
        return Err(TOO_LONG);
    }
    Ok(budget)
}

fn preview(body: &mut Body, label: &str, text: &str, budget: usize) {
    let excerpt = if text.is_empty() {
        Cow::Borrowed("（空）")
    } else if text.len() > budget {
        let end = text.floor_char_boundary(budget - '…'.len_utf8());
        Cow::Owned(format!("{}…", &text[..end]))
    } else {
        Cow::Borrowed(text)
    };
    body.line(label, label.len());
    body.code(&excerpt, budget);
}

#[cfg(test)]
#[path = "file_prompts_tests.rs"]
mod tests;
