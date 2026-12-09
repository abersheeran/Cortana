//! Telegram file delivery for conversation turns and tasks, including deferred approvals.

use std::{
    fs::{self, Metadata},
    io::Read,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, Weak},
};

use async_trait::async_trait;
use cortana_channel_telegram::{OutboundMedia, SendMediaKind, SentMedia};
use cortana_core::{BoxError, RunContext, Tape, Tool, ToolContext, ToolSource, tool};
use cortana_files::{
    CheckedPath, Decision, DeferredApproval, DeferredResult, check_path, shown_path,
};
use cortana_live::{is_task, task_id, thread};
use cortana_topic::run_topic;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;

use crate::{
    app::{Conversation, Conversations, run_space},
    approvals::{Card, FileTopicScope, Key, Pending, TopicScope, topic_options},
    attachments::{mime_for_name, open_regular},
    channels::chat_id,
    claude_prompts::{
        ApprovalChoice, Destination, Owners,
        format::{Body, Format},
        html_approval_with, unavailable,
    },
    owner_scope::{OWNER_SPACE, TapeTopic},
    policy::{LocalPolicy, Verdict},
    reply_context::{self, SentTarget, SentTool},
};

const MAX_SEND_BYTES: u64 = 50 * 1024 * 1024;
const APPROVAL_HINT: &str = "回复这条消息：拒绝，并告诉 Cortana 应该怎么做。";
const PENDING_GUIDANCE: &str = "If the result says `Approval pending`, continue independent work or report progress. The file is sent automatically if approved. Do not wait or repeat the call.";

/// Provides the file delivery tool to runs currently targeting Telegram.
pub(super) struct SendFile {
    tool: Arc<dyn Tool>,
    owners: Arc<Owners>,
}

impl SendFile {
    pub(super) fn new(
        owners: Arc<Owners>,
        policy: LocalPolicy,
        conversations: Arc<Conversations>,
    ) -> Self {
        let mut description = "Send a local file to the Telegram conversation that requested the work. Attach a short optional Markdown caption. Set as_document to preserve the original file. Use only when the owner wants the file delivered to this chat.".to_owned();
        if policy.send_deferred() {
            description.push(' ');
            description.push_str(PENDING_GUIDANCE);
        }
        let delivery = Arc::new(Delivery {
            owners: owners.clone(),
            policy,
            conversations,
        });
        Self {
            tool: tool(
                "send_file",
                description,
                json!({"type": "object", "additionalProperties": false, "required": ["path"], "properties": {
                    "path": {"type": "string", "description": "Absolute local path, or a path starting with ~/."},
                    "caption": {"type": "string"},
                    "as_document": {"type": "boolean"}
                }}),
                move |ctx, args| {
                    let delivery = delivery.clone();
                    async move {
                        let args: Args = serde_json::from_value(args)
                            .map_err(|_| "Invalid send_file arguments.")?;
                        let audit = Audit {
                            tape: ctx.run.tape.clone(),
                            data: Some(json!({
                                "call_id": ctx.call.id, "path": args.path, "kind": null, "bytes": null,
                                "basis": null, "message_id": null, "is_error": true, "interrupted": false,
                            })),
                        };
                        delivery.send(&ctx, args, audit).await
                    }
                },
            ),
            owners,
        }
    }
}

#[async_trait]
impl ToolSource for SendFile {
    async fn tools(&self, run: &RunContext) -> Result<Vec<Arc<dyn Tool>>, BoxError> {
        let target = self.owners.resolve_origin(run).await;
        if target.starts_with("telegram:")
            && verify_telegram_authorized(&self.owners, run, &target)
                .await
                .unwrap_or(false)
        {
            Ok(vec![self.tool.clone()])
        } else {
            Ok(Vec::new())
        }
    }
}

async fn verify_telegram_authorized(
    owners: &Owners,
    run: &RunContext,
    target: &str,
) -> Result<bool, BoxError> {
    let Some(chat) = chat_id(target).filter(|&id| id != 0) else {
        return Ok(false);
    };
    if owners.telegram().is_some_and(|ch| !ch.owns(target)) {
        return Ok(false);
    }
    let Some(app) = owners.app() else {
        return Ok(true);
    };
    if app.hub.is_channel_revoked(target) {
        return Ok(false);
    }
    if !cortana_live::is_task(run)
        && let Some(conv) = app.conversations.get(run.tape.name())
        && !conv.is_surface_authorized()
    {
        return Ok(false);
    }
    if run_space(run) == OWNER_SPACE
        && !app
            .owner_scope
            .can_share_telegram(&app.topics, chat)
            .await?
    {
        return Ok(false);
    }
    Ok(!matches!(
        app.owner_scope
            .resolve_tape_topic(&app.topics, target, thread(run))
            .await?,
        TapeTopic::Forbidden
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    caption: Option<String>,
    #[serde(default)]
    as_document: bool,
}

struct Delivery {
    owners: Arc<Owners>,
    policy: LocalPolicy,
    conversations: Arc<Conversations>,
}

struct Operation {
    args: Args,
    file: CheckedFile,
}

enum Approval {
    Allow,
    Existing(String),
    Pending(DeferredApproval, Route),
}

struct Route {
    space: String,
    origin: String,
    thread: String,
    topic: Option<u64>,
    reply_to: Option<i64>,
    turn: Option<Weak<dyn Conversation>>,
}

impl Delivery {
    async fn send(
        self: &Arc<Self>,
        ctx: &ToolContext,
        args: Args,
        mut audit: Audit,
    ) -> Result<String, BoxError> {
        let run = &ctx.run;
        let plan = self.prepare(run, args, &mut audit).await;
        let result = match plan {
            Ok((operation, Approval::Allow)) => {
                let source = SentTool::new(ctx).await;
                self.execute(run, operation, &mut audit, &source, None)
                    .await
            }
            Ok((_, Approval::Existing(id))) => {
                audit.data = None;
                return Ok(pending_message(&id, true));
            }
            Ok((operation, Approval::Pending(deferred, route))) => {
                let message = pending_message(&deferred.id, false);
                let (delivery, run) = (self.clone(), run.clone());
                let source = SentTool::new(ctx).await;
                tokio::spawn(async move {
                    let Ok(decision) = deferred.decision.await else {
                        return;
                    };
                    let (approved, owner_note, result) = match decision {
                        Decision::Allow => {
                            audit.data()["basis"] = json!("owner");
                            (
                                true,
                                None,
                                delivery
                                    .execute(&run, operation, &mut audit, &source, Some(route))
                                    .await,
                            )
                        }
                        Decision::Deny(note) => {
                            (false, note, Err("File send denied by owner.".into()))
                        }
                    };
                    audit.finish().await;
                    let _ = deferred.result.send(DeferredResult {
                        approved,
                        owner_note,
                        is_error: result.is_err(),
                        output: result.unwrap_or_else(|error| error.to_string()),
                    });
                });
                return Ok(message);
            }
            Err(error) => Err(error),
        };
        audit.finish().await;
        result
    }

    async fn prepare(
        &self,
        run: &RunContext,
        args: Args,
        audit: &mut Audit,
    ) -> Result<(Operation, Approval), BoxError> {
        let target = self.owners.resolve_origin(run).await;
        let chat = chat_id(&target)
            .filter(|&id| id != 0)
            .ok_or("Invalid Telegram conversation")?;
        if !verify_telegram_authorized(&self.owners, run, &target).await? {
            return Err("Telegram file delivery is no longer authorized for this chat.".into());
        }
        let home = self.policy.paths.home.clone();
        let operation = tokio::task::spawn_blocking(move || {
            let file = CheckedFile::inspect(home.as_deref(), &args.path, args.as_document)?;
            Ok::<_, BoxError>(Operation { file, args })
        })
        .await??;
        let file = &operation.file;
        let data = audit.data();
        data["path"] = json!(shown_path(&file.path.display));
        data["kind"] = json!(kind_info(file.kind).0);
        data["bytes"] = json!(file.metadata.len());
        let approval = match self
            .policy
            .send(&file.path.display, &file.path.resolved, chat, || {
                self.owners
                    .app()
                    .is_some_and(|app| app.approvals.send_file_allowed(run, &file.path.resolved))
            }) {
            Verdict::Allow(basis) => {
                data["basis"] = json!(basis);
                Approval::Allow
            }
            Verdict::Ask { reason, once } => {
                data["basis"] = json!("denied");
                let scope = (!once)
                    .then(|| FileTopicScope::for_path(&self.policy.paths, &file.path.resolved))
                    .flatten();
                let approval = self.approve(run, &operation, &reason, scope).await?;
                if matches!(approval, Approval::Allow) {
                    data["basis"] = json!("owner");
                }
                approval
            }
        };
        Ok((operation, approval))
    }

    async fn execute(
        &self,
        run: &RunContext,
        operation: Operation,
        audit: &mut Audit,
        source: &SentTool,
        route: Option<Route>,
    ) -> Result<String, BoxError> {
        let media = tokio::task::spawn_blocking(move || {
            let Operation { args, file } = operation;
            file.read(args.caption)
        })
        .await??;
        let task = is_task(run);
        let active = (!task)
            .then(|| self.conversations.get(run.tape.name()))
            .flatten();
        let active = active.filter(|active| {
            route.as_ref().is_none_or(|route| {
                route
                    .turn
                    .as_ref()
                    .is_some_and(|original| original.ptr_eq(&Arc::downgrade(active)))
                    && active.active_origin().as_deref() == Some(route.origin.as_str())
            })
        });
        let sent = if let Some(active) = active {
            let active_target = active
                .active_origin()
                .unwrap_or_else(|| self.owners.active_origin(run));
            if !verify_telegram_authorized(&self.owners, run, &active_target).await? {
                return Err("Telegram file delivery is no longer authorized for this chat.".into());
            }
            active.send_file(source, &media).await?
        } else if let Some(route) = route {
            self.deliver_file(route, source, &media).await?
        } else if task {
            let context = self.owners.prompt_context(run).await;
            let route = self.route(run, context.reply_to).await?;
            self.deliver_file(route, source, &media).await?
        } else {
            return Err("File delivery is unavailable in this conversation.".into());
        };
        let data = audit.data();
        data["kind"] = json!(kind_info(sent.kind).0);
        data["message_id"] = json!(sent.message_id);
        data["is_error"] = json!(false);
        Ok(format!(
            "Sent as {} (Telegram message {}).",
            kind_info(sent.kind).0,
            sent.message_id
        ))
    }

    async fn approve(
        &self,
        run: &RunContext,
        operation: &Operation,
        reason: &str,
        mut scope: Option<FileTopicScope>,
    ) -> Result<Approval, BoxError> {
        let Some((channel, Destination::Html(surface))) =
            self.owners.resolve_destination_with_channel(run).await
        else {
            return Err(unavailable(run).into());
        };
        let file = &operation.file;
        let caption = operation.args.caption.as_deref();
        let mut body = Body::start(Format::Html, "文件发送请求");
        body.line(&format!("原因：{reason}"), 200);
        if let Some(id) = task_id(run) {
            body.line(&format!("任务 #{id}"), 80);
        }
        body.line(&format!("大小：{} 字节", file.metadata.len()), 80);
        body.line(&format!("发送方式：{}", kind_info(file.kind).1), 100);
        if !body.line_whole(&format!("路径：{}", shown_path(&file.path.display)))
            || (file.path.display != file.path.resolved
                && !body.line_whole(&format!("实际路径：{}", shown_path(&file.path.resolved))))
        {
            return Err("The file path is too long to show in full for approval.".into());
        }
        if let Some(caption) = caption.filter(|caption| !caption.trim().is_empty()) {
            body.line("说明预览", 80);
            body.code(caption, 400);
        }
        if let Some(grant) = &scope
            && !body.line_whole(&format!("{}的 Telegram 文件发送", grant.description()))
        {
            scope = None;
        }
        let options = topic_options(scope.as_ref());
        let topic_scope = scope.map(TopicScope::SendFile);
        let context = self.owners.prompt_context(run).await;
        if self.policy.send_deferred()
            && let Some(app) = self.owners.app()
        {
            let route = self.route(run, context.reply_to).await?;
            let card = Card {
                key: Key::SendFile {
                    resolved: file.path.resolved.clone(),
                    as_document: operation.args.as_document,
                    caption_hash: Sha256::digest(caption.unwrap_or_default()).into(),
                },
                summary: format!(
                    "send_file: {}",
                    Format::Plain.excerpt(&shown_path(&file.path.display), 600)
                ),
                surface,
                body: body.text,
                hint: APPROVAL_HINT,
                options,
                topic_scope,
                context,
            };
            return Ok(match app.approvals.request(&app, run, card).await? {
                Pending::New {
                    id,
                    decision,
                    result,
                } => Approval::Pending(
                    DeferredApproval {
                        id,
                        decision,
                        result,
                    },
                    route,
                ),
                Pending::Existing(id) => Approval::Existing(id),
            });
        }
        let _wait = self.owners.blocking_approval_guard(run);
        match html_approval_with(
            &self.owners,
            run,
            surface,
            &body.text,
            APPROVAL_HINT,
            options,
            &context,
            |choice| {
                self.owners
                    .record_topic_choice(run, &channel, choice, topic_scope);
            },
        )
        .await?
        {
            ApprovalChoice::Allow | ApprovalChoice::AllowTopic => Ok(Approval::Allow),
            ApprovalChoice::Deny(Some(guidance)) => {
                Err(format!("File send denied by owner. {guidance}").into())
            }
            _ => Err("File send denied by owner.".into()),
        }
    }

    async fn route(&self, run: &RunContext, reply_to: Option<i64>) -> Result<Route, BoxError> {
        let target = self.owners.resolve_origin(run).await;
        if !target.starts_with("telegram:") {
            return Err("File delivery is unavailable in this conversation.".into());
        }
        let turn = if is_task(run) {
            None
        } else {
            self.conversations
                .get(run.tape.name())
                .as_ref()
                .map(Arc::downgrade)
        };
        let (space, topic) = if let Some(topic) = run_topic(run) {
            let space = run_space(run);
            if space == OWNER_SPACE
                && let (Some(app), Some(uid)) = (self.owners.app(), chat_id(&target))
                && !app.owner_scope.can_share_telegram(&app.topics, uid).await?
            {
                return Err("Telegram file delivery is no longer authorized for this chat.".into());
            }
            (space.to_owned(), Some(topic.id))
        } else {
            let (topics, _) = self
                .owners
                .topic_services()
                .ok_or("The origin conversation is unavailable")?;
            if let Some(app) = self.owners.app() {
                match app
                    .owner_scope
                    .resolve_tape_topic(topics, &target, thread(run))
                    .await?
                {
                    TapeTopic::Found { space, topic } => (space, Some(topic.id)),
                    TapeTopic::Forbidden => {
                        return Err(
                            "Telegram file delivery is no longer authorized for this chat.".into(),
                        );
                    }
                    TapeTopic::NotFound => (
                        app.owner_scope
                            .lookup_space_readonly(topics, app.store.as_ref(), &target)
                            .await?,
                        None,
                    ),
                }
            } else {
                let topic = topics
                    .find_by_tape_readonly(&target, thread(run))
                    .await?
                    .map(|topic| topic.id);
                (target.clone(), topic)
            }
        };
        Ok(Route {
            space,
            origin: target,
            thread: thread(run).to_owned(),
            topic,
            reply_to,
            turn,
        })
    }

    async fn deliver_file(
        &self,
        route: Route,
        source: &SentTool,
        media: &OutboundMedia,
    ) -> Result<SentMedia, BoxError> {
        let Route {
            space,
            origin,
            thread,
            topic,
            reply_to,
            ..
        } = route;
        if let Some(app) = self.owners.app() {
            if app.hub.is_channel_revoked(&origin) {
                return Err("Telegram file delivery is no longer authorized for this chat.".into());
            }
            let Some(uid) = chat_id(&origin) else {
                return Err("Invalid Telegram conversation".into());
            };
            if space == OWNER_SPACE && !app.owner_scope.can_share_telegram(&app.topics, uid).await?
            {
                return Err("Telegram file delivery is no longer authorized for this chat.".into());
            }
            if matches!(
                app.owner_scope
                    .resolve_tape_topic(&app.topics, &origin, &thread)
                    .await?,
                TapeTopic::Forbidden
            ) {
                return Err("Telegram file delivery is no longer authorized for this chat.".into());
            }
        }
        let _channel = self
            .owners
            .telegram()
            .filter(|channel| channel.owns(&origin))
            .ok_or("The origin channel is unavailable")?;
        let (topics, hub) = self
            .owners
            .topic_services()
            .ok_or("The origin conversation is unavailable")?;
        let owners = self.owners.clone();
        let origin_check = origin.clone();
        let space_check = space.clone();
        let sent = hub
            .conversation(&origin)
            .send_task_file(topic, async move {
                let live_channel = owners
                    .telegram()
                    .filter(|ch| ch.owns(&origin_check))
                    .ok_or("The origin channel is unavailable")?;
                if let Some(app) = owners.app() {
                    if app.hub.is_channel_revoked(&origin_check) {
                        return Err(
                            "Telegram file delivery is no longer authorized for this chat.".into(),
                        );
                    }
                    if space_check == OWNER_SPACE
                        && !chat_id(&origin_check)
                            .is_some_and(|uid| app.owner_scope.can_share_telegram_sync(uid))
                    {
                        return Err(
                            "Telegram file delivery is no longer authorized for this chat.".into(),
                        );
                    }
                }
                live_channel
                    .deliver_file(&origin_check, media, reply_to)
                    .await
            })
            .await?;
        if let Some(app) = self.owners.app() {
            reply_context::record_sent(
                &app.agent.tape(thread),
                &origin,
                &[sent.message_id],
                SentTarget::Tool(source),
            )
            .await;
        }
        if let Some(id) = topic
            && let Err(error) = topics
                .record_reply_in(&space, &origin, id, &[sent.message_id], reply_to)
                .await
        {
            tracing::warn!(%error, "Could not record Telegram file message ID");
        }
        Ok(sent)
    }
}

fn pending_message(id: &str, duplicate: bool) -> String {
    let status = if duplicate {
        "Same request is already pending."
    } else {
        "The owner has been asked."
    };
    format!("Approval pending ({id}) for send_file. {status} {PENDING_GUIDANCE}")
}

struct CheckedFile {
    path: CheckedPath,
    metadata: Metadata,
    name: String,
    mime_type: &'static str,
    kind: SendMediaKind,
}

impl CheckedFile {
    fn inspect(home: Option<&Path>, raw: &str, as_document: bool) -> Result<Self, BoxError> {
        let path = check_path(raw, home)?;
        let metadata = fs::symlink_metadata(&path.resolved)?;
        if !metadata.is_file() || !(1..=MAX_SEND_BYTES).contains(&metadata.len()) {
            return Err("Expected a nonempty regular file of at most 50 MiB.".into());
        }
        let name = path
            .display
            .file_name()
            .ok_or("Expected a filename")?
            .to_string_lossy()
            .into_owned();
        let mime_type = mime_for_name(&name);
        let kind = if as_document {
            SendMediaKind::Document
        } else {
            send_kind(mime_type)
        };
        Ok(Self {
            path,
            metadata,
            name,
            mime_type,
            kind,
        })
    }

    fn read(self, caption: Option<String>) -> Result<OutboundMedia, BoxError> {
        let changed = || "The file changed before delivery. Request it again.";
        self.check_path().map_err(|_| changed())?;
        let file = open_regular(&self.path.resolved)?;
        if !self.matches_metadata(&file.metadata()?) {
            return Err(changed().into());
        }
        let mut bytes = Vec::with_capacity(self.metadata.len() as usize);
        (&file).take(MAX_SEND_BYTES + 1).read_to_end(&mut bytes)?;
        self.check_path().map_err(|_| changed())?;
        if bytes.len() as u64 != self.metadata.len() || !self.matches_metadata(&file.metadata()?) {
            return Err(changed().into());
        }
        Ok(OutboundMedia {
            kind: self.kind,
            file_name: self.name,
            mime_type: self.mime_type.into(),
            bytes,
            caption,
            fallback_to_document: self.kind == SendMediaKind::Photo,
        })
    }

    fn check_path(&self) -> Result<(), BoxError> {
        if self.path.display.canonicalize()? != self.path.resolved
            || !self.matches_metadata(&fs::symlink_metadata(&self.path.resolved)?)
        {
            return Err("File path or metadata changed".into());
        }
        Ok(())
    }

    fn matches_metadata(&self, current: &Metadata) -> bool {
        current.is_file()
            && current.dev() == self.metadata.dev()
            && current.ino() == self.metadata.ino()
            && current.len() == self.metadata.len()
            && current.mtime() == self.metadata.mtime()
            && current.mtime_nsec() == self.metadata.mtime_nsec()
            && current.ctime() == self.metadata.ctime()
            && current.ctime_nsec() == self.metadata.ctime_nsec()
    }
}

fn send_kind(mime: &str) -> SendMediaKind {
    match mime {
        "image/png" | "image/jpeg" | "image/webp" => SendMediaKind::Photo,
        "image/gif" => SendMediaKind::Animation,
        "audio/ogg" => SendMediaKind::Voice,
        mime if mime.starts_with("audio/") => SendMediaKind::Audio,
        mime if mime.starts_with("video/") => SendMediaKind::Video,
        _ => SendMediaKind::Document,
    }
}

fn kind_info(kind: SendMediaKind) -> (&'static str, &'static str) {
    match kind {
        SendMediaKind::Photo => ("photo", "照片（必要时以普通文件发送）"),
        SendMediaKind::Animation => ("animation", "动画"),
        SendMediaKind::Audio => ("audio", "音频"),
        SendMediaKind::Voice => ("voice", "语音"),
        SendMediaKind::Video => ("video", "视频"),
        SendMediaKind::Document => ("document", "普通文件"),
    }
}

struct Audit {
    tape: Tape,
    data: Option<Value>,
}

impl Audit {
    fn data(&mut self) -> &mut Value {
        self.data.as_mut().expect("audit has not been written")
    }

    async fn finish(&mut self) {
        if let Some(write) = self.write(false) {
            let _ = write.await;
        }
    }

    fn write(&mut self, interrupted: bool) -> Option<JoinHandle<()>> {
        let mut data = self.data.take()?;
        data["interrupted"] = json!(interrupted);
        let tape = self.tape.clone();
        Some(tokio::spawn(async move {
            if let Err(error) = tape.event("file_send", data).await {
                tracing::warn!(%error, "Could not record the file send audit event");
            }
        }))
    }
}

impl Drop for Audit {
    fn drop(&mut self) {
        drop(self.write(true));
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::test_support::Temp;

    #[test]
    fn delivery_uses_shared_boundaries_even_with_the_file_tools_disabled() {
        use crate::policy::ApprovalMode;

        let dir = Temp::new();
        let mut policy = crate::test_support::local_policy(&dir.0);
        for name in [
            ".env",
            "notes.txt",
            "hidden\u{200b}.txt",
            ".cortana/config.toml",
            ".cortana/mcp-credentials.json",
            ".cortana/notes.txt",
            ".zshrc",
        ] {
            let path = dir.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"fixture").unwrap();
            let file = CheckedFile::inspect(Some(&dir.0), &format!("~/{name}"), false).unwrap();
            let decide = |policy: &LocalPolicy, chat| {
                policy.send(&file.path.display, &file.path.resolved, chat, || false)
            };
            let hard = matches!(
                name,
                ".env"
                    | "hidden\u{200b}.txt"
                    | ".cortana/config.toml"
                    | ".cortana/mcp-credentials.json"
            );
            assert_eq!(
                matches!(decide(&policy, 12), Verdict::Ask { once: true, .. }),
                hard
            );
            assert_eq!(matches!(decide(&policy, 12), Verdict::Allow("auto")), !hard);
            assert!(matches!(decide(&policy, -12), Verdict::Ask { .. }));

            policy.files_enabled = false;
            policy.file_mode = ApprovalMode::Allow;
            assert!(matches!(
                decide(&policy, 12),
                Verdict::Ask { once: true, .. }
            ));
            assert!(policy.send_deferred());
            policy.files_enabled = true;
            assert_eq!(decide(&policy, -12), Verdict::Allow("allow_all"));
            policy.file_mode = ApprovalMode::Auto;
        }
    }

    #[test]
    fn group_delivery_requires_once_only_approval_before_rules_or_topic_grants() {
        use crate::policy::{ApprovalMode, FilePattern};

        let dir = Temp::new();
        let mut policy = crate::test_support::local_policy(&dir.0);
        let path = dir.0.join("work/notes.txt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "fixture").unwrap();
        let file = CheckedFile::inspect(Some(&dir.0), "~/work/notes.txt", false).unwrap();
        let display = &file.path.display;
        let resolved = &file.path.resolved;
        policy
            .file_rules
            .allow
            .push(FilePattern::parse("~/work/**", Some(&dir.0)).unwrap());

        for mode in [ApprovalMode::Auto, ApprovalMode::Ask] {
            policy.file_mode = mode;
            assert_eq!(
                policy.send(display, resolved, 12, || false),
                Verdict::Allow("allow_rule")
            );
            assert_eq!(
                policy.send(display, resolved, -12, || true),
                Verdict::Ask {
                    reason: "文件将发送到群聊".into(),
                    once: true
                }
            );
        }
        policy.file_rules.allow.clear();
        assert_eq!(
            policy.send(display, resolved, 12, || true),
            Verdict::Allow("owner_topic")
        );
        assert!(matches!(
            policy.send(display, resolved, -12, || panic!(
                "a group send cannot consult topic grants"
            )),
            Verdict::Ask { once: true, .. }
        ));

        policy.file_mode = ApprovalMode::Allow;
        assert_eq!(
            policy.send(display, resolved, -12, || false),
            Verdict::Allow("allow_all")
        );
        policy.files_enabled = false;
        assert!(matches!(
            policy.send(display, resolved, -12, || false),
            Verdict::Ask { once: true, .. }
        ));
    }

    #[test]
    fn a_retargeted_symlink_or_replaced_file_invalidates_approval() {
        let dir = Temp::new();
        let source = dir.0.join("source.png");
        let other = dir.0.join("other.png");
        let path = dir.0.join("attachment.png");
        fs::write(&source, b"first").unwrap();
        fs::write(&other, b"other").unwrap();
        symlink(&source, &path).unwrap();
        let checked = CheckedFile::inspect(None, path.to_str().unwrap(), false).unwrap();
        assert_eq!(checked.kind, SendMediaKind::Photo);
        fs::remove_file(&path).unwrap();
        symlink(&other, &path).unwrap();
        assert!(
            checked
                .read(None)
                .unwrap_err()
                .to_string()
                .contains("changed")
        );
        let checked = CheckedFile::inspect(None, path.to_str().unwrap(), true).unwrap();
        assert_eq!(checked.kind, SendMediaKind::Document);
        fs::rename(&source, &other).unwrap();
        assert!(
            checked
                .read(None)
                .unwrap_err()
                .to_string()
                .contains("changed")
        );
    }
}
