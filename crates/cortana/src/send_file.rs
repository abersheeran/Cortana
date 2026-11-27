//! Telegram file delivery for conversation turns and tasks.

use std::{
    fs::{self, Metadata},
    io::Read,
    os::unix::fs::MetadataExt,
    sync::Arc,
};

use async_trait::async_trait;
use cortana_channel_telegram::{OutboundMedia, SendMediaKind, SentMedia};
use cortana_core::{BoxError, RunContext, Tape, Tool, ToolSource, tool};
use cortana_files::{
    ApprovalMode, ApprovalReason, CheckedPath, FilesConfig, check_read_path, shown_path,
};
use cortana_live::{is_task, origin, task_id, thread};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::{
    app::Conversations,
    attachments::{mime_for_name, open_regular},
    channels::chat_id,
    claude_prompts::{
        ApprovalChoice, ApprovalOptions, Destination, Owners,
        format::{Body, Format},
        html_approval, unavailable,
    },
};

const MAX_SEND_BYTES: u64 = 50 * 1024 * 1024;

/// Provides the file delivery tool to runs that originated in Telegram.
pub(super) struct SendFile(Arc<dyn Tool>);

impl SendFile {
    pub(super) fn new(
        owners: Arc<Owners>,
        files: FilesConfig,
        conversations: Arc<Conversations>,
    ) -> Self {
        let delivery = Arc::new(Delivery {
            owners,
            files,
            conversations,
        });
        Self(tool(
            "send_file",
            "Send a local file to the Telegram conversation that requested the work. Attach a short optional Markdown caption. Set as_document to preserve the original file. Use only when the owner wants the file delivered to this chat.",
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
                    let mut audit = Audit {
                        tape: ctx.run.tape.clone(),
                        data: Some(json!({
                            "call_id": ctx.call.id, "path": args.path, "kind": null, "bytes": null,
                            "basis": null, "message_id": null, "is_error": true, "interrupted": false,
                        })),
                    };
                    let result = delivery
                        .send(&ctx.run, args, audit.data.as_mut().unwrap())
                        .await;
                    if let Some(write) = audit.write(false) {
                        let _ = write.await;
                    }
                    result.map(|sent| {
                        format!(
                            "Sent as {} (Telegram message {}).",
                            kind_info(sent.kind).0,
                            sent.message_id
                        )
                    })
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

impl Delivery {
    async fn send(
        &self,
        run: &RunContext,
        args: Args,
        audit: &mut Value,
    ) -> Result<SentMedia, BoxError> {
        let chat = chat_id(origin(run))
            .filter(|&id| id != 0)
            .ok_or("Invalid Telegram conversation")?;
        let config = self.files.clone();
        let file = tokio::task::spawn_blocking(move || {
            CheckedFile::inspect(&config, &args.path, args.as_document)
        })
        .await??;
        audit["path"] = json!(shown_path(&file.path.display));
        audit["kind"] = json!(kind_info(file.kind).0);
        audit["bytes"] = json!(file.metadata.len());
        if let Some(reason) = reason(self.files.approval, file.path.approval, chat) {
            audit["basis"] = json!("denied");
            self.approve(run, &file, reason, args.caption.as_deref())
                .await?;
            audit["basis"] = json!("owner");
        } else {
            audit["basis"] = json!(if self.files.approval == ApprovalMode::Allow {
                "allow_all"
            } else {
                "auto"
            });
        }
        let media = tokio::task::spawn_blocking(move || file.read(args.caption)).await??;
        let sent = if is_task(run) {
            self.task_file(run, &media).await?
        } else {
            self.conversations
                .get(run.tape.name())
                .ok_or("File delivery is unavailable in this conversation.")?
                .send_file(&media)
                .await?
        };
        audit["kind"] = json!(kind_info(sent.kind).0);
        audit["message_id"] = json!(sent.message_id);
        audit["is_error"] = json!(false);
        Ok(sent)
    }

    async fn approve(
        &self,
        run: &RunContext,
        file: &CheckedFile,
        reason: &str,
        caption: Option<&str>,
    ) -> Result<(), BoxError> {
        let Some(Destination::Html(surface)) = self.owners.destination(run) else {
            return Err(unavailable(run).into());
        };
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
        let decision = html_approval(
            surface,
            &body.text,
            "回复这条消息：拒绝，并告诉 Cortana 应该怎么做。",
            ApprovalOptions::Once,
            &context,
        )
        .await?;
        match decision {
            ApprovalChoice::Allow => Ok(()),
            ApprovalChoice::Deny(Some(guidance)) => {
                Err(format!("File send denied by owner. {guidance}").into())
            }
            _ => Err("File send denied by owner.".into()),
        }
    }

    async fn task_file(
        &self,
        run: &RunContext,
        media: &OutboundMedia,
    ) -> Result<SentMedia, BoxError> {
        let origin = origin(run);
        let channel = self
            .owners
            .telegram()
            .filter(|channel| channel.owns(origin))
            .ok_or("The origin channel is unavailable")?;
        let (topics, hub) = self
            .owners
            .topic_services()
            .ok_or("The origin conversation is unavailable")?;
        let topic = topics
            .find_by_tape(origin, thread(run))
            .await?
            .map(|topic| topic.id);
        let trigger = match topic {
            Some(id) => {
                topics
                    .lookup_task_trigger(origin, task_id(run).unwrap_or(0), id)
                    .await?
            }
            None => None,
        };
        let sent = hub
            .conversation(origin)
            .send_task_file(topic, channel.deliver_file(origin, media, trigger))
            .await?;
        if let Some(id) = topic
            && let Err(error) = topics
                .record_reply(origin, id, &[sent.message_id], trigger)
                .await
        {
            tracing::warn!(%error, "Could not record Telegram task file message ID");
        }
        Ok(sent)
    }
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
