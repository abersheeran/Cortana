use std::sync::Arc;

use async_trait::async_trait;
use cortana_channel_telegram::{Chat, Handler, Incoming};
use cortana_core::BoxError;
use cortana_topic::RouteHint;

use crate::{
    app::App,
    attachments::{Attachment, MAX_ATTACHMENTS_PER_MESSAGE, MAX_INLINE_BYTES},
    hub::{External, StopTarget, Submission, Surface},
};

pub(super) struct TelegramHandler {
    app: Arc<App>,
}

impl TelegramHandler {
    pub(super) fn new(app: Arc<App>) -> Self {
        Self { app }
    }

    async fn receive(&self, message: Incoming, chat: Chat) -> Result<Option<String>, BoxError> {
        let name = format!("telegram:{}", chat.id());
        let app = &self.app;
        app.hub
            .attach(&name, Surface::telegram(chat.clone(), message.is_private));
        let seq = app.hub.conversation(&name).owner_message();
        if message.attachments.is_empty() && message.text.trim() == "/stop" {
            let (target, idle) = if let Some(quoted) = message.reply_to {
                let idle = "这条消息已经处理完了。";
                let Some(id) = app
                    .topics
                    .lookup_external_message(&name, quoted.message_id)
                    .await?
                else {
                    return Ok(Some(idle.into()));
                };
                (StopTarget::Topic(id), idle)
            } else {
                (StopTarget::All, "当前没有在进行的回复。")
            };
            let stopped = app.hub.stop(app, &name, target).await;
            return Ok(Some(
                if stopped.is_empty() {
                    idle
                } else {
                    "已停止当前回复。"
                }
                .into(),
            ));
        }
        let mut submission = Submission::new(
            message.message_id.to_string(),
            message.text,
            RouteHint::Auto,
        );
        if !message.attachments.is_empty()
            && app
                .topics
                .lookup_routed_message(&name, &submission.id)
                .await?
                .is_some()
        {
            return Ok(None);
        }
        let mut failure = None;
        let mut saved = 0;
        for attachment in message
            .attachments
            .into_iter()
            .take(MAX_ATTACHMENTS_PER_MESSAGE)
        {
            let result = match chat.download(&attachment.file_id, MAX_INLINE_BYTES).await {
                Ok(file) => app
                    .attachments
                    .telegram(&attachment, file.bytes)
                    .await
                    .map_err(|error| {
                        tracing::warn!(%error, "Could not save Telegram attachment");
                        "Could not save attachment on disk.".to_owned()
                    }),
                Err(error) => Err(error.to_string()),
            };
            submission.attachments.push(match result {
                Ok(attachment) => {
                    saved += 1;
                    attachment
                }
                Err(note) => {
                    failure.get_or_insert_with(|| note.clone());
                    Attachment::failed(&attachment, note)
                }
            });
        }
        if saved == 0
            && submission.caption.trim().is_empty()
            && let Some(failure) = failure
        {
            return Ok(Some(format!("附件未能处理。{failure}")));
        }
        submission.external = Some(External {
            message_id: message.message_id,
            owner_seq: seq,
            quoted: message.reply_to,
        });
        app.hub.submit(app, &name, submission).await?;
        Ok(None)
    }
}

#[async_trait]
impl Handler for TelegramHandler {
    async fn handle(&self, message: Incoming, chat: Chat) -> Option<String> {
        self.receive(message, chat)
            .await
            .unwrap_or_else(|error| Some(format!("Error: {error}")))
    }
}
