//! Telegram file delivery for conversation turns and tasks, including deferred approvals.

use std::{
    fs::{self, Metadata},
    io::Read,
    os::unix::fs::MetadataExt,
    sync::{Arc, Weak},
};

use async_trait::async_trait;
use cortana_channel_telegram::{OutboundMedia, SendMediaKind, SentMedia};
use cortana_core::{BoxError, RunContext, Tape, Tool, ToolSource, tool};
use cortana_files::{
    ApprovalMode, ApprovalReason, CheckedPath, Decision, DeferredApproval, DeferredResult,
    FilesConfig, check_read_path, shown_path,
};
use cortana_live::{is_task, origin, task_id, thread};
use cortana_topic::run_topic;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;

use crate::{
    app::{Conversation, Conversations},
    approvals::{Card, Key, Pending},
    attachments::{mime_for_name, open_regular},
    channels::chat_id,
    claude_prompts::{
        ApprovalChoice, ApprovalOptions, Destination, Owners,
        format::{Body, Format},
        html_approval, unavailable,
    },
};

const MAX_SEND_BYTES: u64 = 50 * 1024 * 1024;
const APPROVAL_HINT: &str = "回复这条消息：拒绝，并告诉 Cortana 应该怎么做。";
const PENDING_GUIDANCE: &str = "If the result says `Approval pending`, continue independent work or report progress. The file is sent automatically if approved. Do not wait or repeat the call.";

/// Provides the file delivery tool to runs that originated in Telegram.
pub(super) struct SendFile(Arc<dyn Tool>);

impl SendFile {
    pub(super) fn new(
        owners: Arc<Owners>,
        files: FilesConfig,
        conversations: Arc<Conversations>,
    ) -> Self {
        let mut description = "Send a local file to the Telegram conversation that requested the work. Attach a short optional Markdown caption. Set as_document to preserve the original file. Use only when the owner wants the file delivered to this chat.".to_owned();
        if files.approval == ApprovalMode::Auto {
            description.push(' ');
            description.push_str(PENDING_GUIDANCE);
        }
        let delivery = Arc::new(Delivery {
            owners,
            files,
            conversations,
        });
        Self(tool(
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
                    let args: Args =
                        serde_json::from_value(args).map_err(|_| "Invalid send_file arguments.")?;
                    let audit = Audit {
                        tape: ctx.run.tape.clone(),
                        data: Some(json!({
                            "call_id": ctx.call.id, "path": args.path, "kind": null, "bytes": null,
                            "basis": null, "message_id": null, "is_error": true, "interrupted": false,
                        })),
                    };
                    delivery.send(&ctx.run, args, audit).await
                }
            },
        ))
    }
}

#[async_trait]
impl ToolSource for SendFile {
    async fn tools(&self, run: &RunContext) -> Result<Vec<Arc<dyn Tool>>, BoxError> {
        Ok(if origin(run).starts_with("telegram:") {
            vec![self.0.clone()]
        } else {
            Vec::new()
        })
    }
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
    files: FilesConfig,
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
    origin: String,
    topic: Option<u64>,
    reply_to: Option<i64>,
    turn: Option<Weak<dyn Conversation>>,
}

impl Delivery {
    async fn send(
        self: &Arc<Self>,
        run: &RunContext,
        args: Args,
        mut audit: Audit,
    ) -> Result<String, BoxError> {
        let plan = self.prepare(run, args, &mut audit).await;
        let result = match plan {
            Ok((operation, Approval::Allow)) => {
                self.execute(run, operation, &mut audit, None).await
            }
            Ok((_, Approval::Existing(id))) => {
                audit.data = None;
                return Ok(pending_message(&id, true));
            }
            Ok((operation, Approval::Pending(deferred, route))) => {
                let message = pending_message(&deferred.id, false);
                let (delivery, run) = (self.clone(), run.clone());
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
                                    .execute(&run, operation, &mut audit, Some(route))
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
        let chat = chat_id(origin(run))
            .filter(|&id| id != 0)
            .ok_or("Invalid Telegram conversation")?;
        let config = self.files.clone();
        let operation = tokio::task::spawn_blocking(move || {
            let file = CheckedFile::inspect(&config, &args.path, args.as_document)?;
            Ok::<_, BoxError>(Operation { file, args })
        })
        .await??;
        let file = &operation.file;
        let data = audit.data();
        data["path"] = json!(shown_path(&file.path.display));
        data["kind"] = json!(kind_info(file.kind).0);
        data["bytes"] = json!(file.metadata.len());
        let approval = if let Some(reason) = reason(self.files.approval, file.path.approval, chat) {
            data["basis"] = json!("denied");
            let approval = self.approve(run, &operation, reason).await?;
            if matches!(approval, Approval::Allow) {
                data["basis"] = json!("owner");
            }
            approval
        } else {
            data["basis"] = json!(if self.files.approval == ApprovalMode::Allow {
                "allow_all"
            } else {
                "auto"
            });
            Approval::Allow
        };
        Ok((operation, approval))
    }

    async fn execute(
        &self,
        run: &RunContext,
        operation: Operation,
        audit: &mut Audit,
        route: Option<Route>,
    ) -> Result<String, BoxError> {
        let deferred = route.is_some();
        let config = self.files.clone();
        let media = tokio::task::spawn_blocking(move || {
            let Operation { args, file } = operation;
            if deferred
                && check_read_path(&config, &args.path)
                    .ok()
                    .is_none_or(|current| current.resolved != file.path.resolved)
            {
                return Err("The file changed before delivery. Request it again.".into());
            }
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
            })
        });
        let sent = if let Some(active) = active {
            active.send_file(&media).await?
        } else if let Some(route) = route {
            self.deliver_file(route, &media).await?
        } else if task {
            let context = self.owners.prompt_context(run).await;
            let route = self.route(run, context.reply_to).await?;
            self.deliver_file(route, &media).await?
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
    ) -> Result<Approval, BoxError> {
        let Some(Destination::Html(surface)) = self.owners.destination(run) else {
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
        let context = self.owners.prompt_context(run).await;
        let options = ApprovalOptions::Once;
        if self.files.approval == ApprovalMode::Auto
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
                topic_scope: None,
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
        match html_approval(surface, &body.text, APPROVAL_HINT, options, &context).await? {
            ApprovalChoice::Allow => Ok(Approval::Allow),
            ApprovalChoice::Deny(Some(guidance)) => {
                Err(format!("File send denied by owner. {guidance}").into())
            }
            _ => Err("File send denied by owner.".into()),
        }
    }

    async fn route(&self, run: &RunContext, reply_to: Option<i64>) -> Result<Route, BoxError> {
        let origin = origin(run);
        let turn = if is_task(run) {
            None
        } else {
            self.conversations
                .get(run.tape.name())
                .as_ref()
                .map(Arc::downgrade)
        };
        let topic = if let Some(topic) = run_topic(run) {
            Some(topic.id)
        } else {
            let (topics, _) = self
                .owners
                .topic_services()
                .ok_or("The origin conversation is unavailable")?;
            topics
                .find_by_tape(origin, thread(run))
                .await?
                .map(|topic| topic.id)
        };
        Ok(Route {
            origin: origin.to_owned(),
            topic,
            reply_to,
            turn,
        })
    }

    async fn deliver_file(
        &self,
        route: Route,
        media: &OutboundMedia,
    ) -> Result<SentMedia, BoxError> {
        let Route {
            origin,
            topic,
            reply_to,
            ..
        } = route;
        let channel = self
            .owners
            .telegram()
            .filter(|channel| channel.owns(&origin))
            .ok_or("The origin channel is unavailable")?;
        let (topics, hub) = self
            .owners
            .topic_services()
            .ok_or("The origin conversation is unavailable")?;
        let sent = hub
            .conversation(&origin)
            .send_task_file(topic, channel.deliver_file(&origin, media, reply_to))
            .await?;
        if let Some(id) = topic
            && let Err(error) = topics
                .record_reply(&origin, id, &[sent.message_id], reply_to)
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

fn reason(mode: ApprovalMode, path: Option<ApprovalReason>, chat: i64) -> Option<&'static str> {
    match path {
        Some(ApprovalReason::SensitivePath) => Some("敏感路径"),
        Some(ApprovalReason::HiddenChars) => Some("路径中有不可见字符"),
        Some(ApprovalReason::Policy | ApprovalReason::Write) => Some("当前设置要求主人审批"),
        None if mode == ApprovalMode::Auto && chat < 0 => Some("文件将发送到群聊"),
        None => None,
    }
}

struct CheckedFile {
    path: CheckedPath,
    metadata: Metadata,
    name: String,
    mime_type: &'static str,
    kind: SendMediaKind,
}

impl CheckedFile {
    fn inspect(config: &FilesConfig, raw: &str, as_document: bool) -> Result<Self, BoxError> {
        let path = check_read_path(config, raw)?;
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
    fn shared_read_policy_identifies_sensitive_and_invisible_paths_and_group_delivery() {
        let dir = Temp::new();
        let config = FilesConfig {
            home: Some(dir.0.clone()),
            ..Default::default()
        };
        for (name, approval) in [
            ("note.txt", None),
            (".env", Some(ApprovalReason::SensitivePath)),
            ("hidden\u{200b}.txt", Some(ApprovalReason::HiddenChars)),
        ] {
            fs::write(dir.0.join(name), b"file").unwrap();
            let file = CheckedFile::inspect(&config, &format!("~/{name}"), false).unwrap();
            assert_eq!(file.path.approval, approval);
            assert_eq!(
                reason(config.approval, approval, 12).is_some(),
                approval.is_some()
            );
        }
        assert!(reason(ApprovalMode::Auto, None, -12).is_some());
        assert!(reason(ApprovalMode::Allow, None, -12).is_none());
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
        let config = FilesConfig {
            approval: ApprovalMode::Ask,
            ..Default::default()
        };
        let checked = CheckedFile::inspect(&config, path.to_str().unwrap(), false).unwrap();
        assert_eq!(checked.kind, SendMediaKind::Photo);
        assert_eq!(checked.path.approval, Some(ApprovalReason::Policy));
        fs::remove_file(&path).unwrap();
        symlink(&other, &path).unwrap();
        assert!(
            checked
                .read(None)
                .unwrap_err()
                .to_string()
                .contains("changed")
        );
        let checked = CheckedFile::inspect(&config, path.to_str().unwrap(), true).unwrap();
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
