use std::sync::Arc;

use async_trait::async_trait;
use cortana_channel_telegram::{Chat, Handler, Incoming};
use cortana_core::BoxError;
use cortana_topic::{ExternalMatch, RouteHint};

use crate::{
    app::App,
    attachments::{Attachment, MAX_ATTACHMENTS_PER_MESSAGE, MAX_INLINE_BYTES},
    hub::{External, StopTarget, Submission, Surface},
    owner_scope::OWNER_SPACE,
};

pub(super) struct TelegramHandler {
    app: Arc<App>,
}

impl TelegramHandler {
    pub(super) fn new(app: Arc<App>) -> Self {
        Self { app }
    }

    async fn receive(&self, message: Incoming, chat: Chat) -> Result<Option<String>, BoxError> {
        if !chat.is_authorized() {
            return Ok(None);
        }
        let name = format!("telegram:{}", chat.id());
        let app = &self.app;
        let attached_chat = if message.is_private {
            chat.clone()
        } else {
            chat.without_sender()
        };
        app.hub
            .attach(&name, Surface::telegram(attached_chat, message.is_private));
        if !chat.is_authorized() {
            return Ok(None);
        }
        let seq = app.hub.conversation(&name).owner_message();
        let mut scope = app
            .owner_scope
            .resolve_telegram(&app.topics, chat.id(), message.user_id, message.is_private)
            .await?;
        if !chat.is_authorized() {
            return Ok(None);
        }
        if message.attachments.is_empty() && message.text.trim() == "/stop" {
            let (target_space, target, idle) = if let Some(quoted) = message.reply_to {
                let idle = "这条消息已经处理完了。";
                let mut lookup_spaces = vec![scope.space.clone()];
                if scope.space == OWNER_SPACE && scope.channel.starts_with("telegram:") {
                    lookup_spaces.push(format!("{}~isolated", scope.channel));
                    lookup_spaces.push(scope.channel.clone());
                }
                let mut matched = None;
                for candidate_space in lookup_spaces {
                    if let Some(hit) = app
                        .topics
                        .lookup_external_message_in(
                            &candidate_space,
                            &scope.channel,
                            quoted.message_id,
                        )
                        .await?
                    {
                        matched = Some((candidate_space, hit));
                        break;
                    }
                }
                if !chat.is_authorized() {
                    return Ok(None);
                }
                match matched {
                    Some((matched_space, ExternalMatch::Topic(id))) => {
                        (matched_space, StopTarget::Topic(id), idle)
                    }
                    Some((matched_space, ExternalMatch::Clarification(clar_id))) => {
                        let cancelled = app
                            .hub
                            .cancel_clarification(app, &scope.channel, &matched_space, &clar_id)
                            .await?;
                        if !chat.is_authorized() {
                            return Ok(None);
                        }
                        return Ok(Some(
                            if cancelled {
                                "已取消刚才的操作。"
                            } else {
                                idle
                            }
                            .into(),
                        ));
                    }
                    None => return Ok(Some(idle.into())),
                }
            } else {
                (
                    scope.space.clone(),
                    StopTarget::All,
                    "当前没有在进行的回复。",
                )
            };
            let stopped = app
                .hub
                .stop_in_exact_space(app, &scope.channel, &target_space, target)
                .await;
            if !chat.is_authorized() {
                return Ok(None);
            }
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
                .is_message_handled_in(&scope.space, &scope.channel, &submission.id)
                .await?
        {
            return Ok(None);
        }
        let had_attachments = !message.attachments.is_empty();
        let mut failure = None;
        let mut saved = 0;
        for attachment in message
            .attachments
            .into_iter()
            .take(MAX_ATTACHMENTS_PER_MESSAGE)
        {
            if !chat.is_authorized() {
                return Ok(None);
            }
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
        if !chat.is_authorized() {
            return Ok(None);
        }
        if saved == 0
            && submission.caption.trim().is_empty()
            && let Some(failure) = failure
        {
            return Ok(Some(format!("附件未能处理。{failure}")));
        }
        if had_attachments {
            scope = app
                .owner_scope
                .resolve_telegram(&app.topics, chat.id(), message.user_id, message.is_private)
                .await?;
            if !chat.is_authorized() {
                return Ok(None);
            }
            if app
                .topics
                .is_message_handled_in(&scope.space, &scope.channel, &submission.id)
                .await?
            {
                return Ok(None);
            }
        }
        submission.external = Some(External {
            message_id: message.message_id,
            owner_seq: seq,
            quoted: message.reply_to,
            surface: Some(Surface::telegram(chat, message.is_private)),
        });
        app.hub.submit_in_scope(app, scope, submission).await?;
        Ok(None)
    }
}

#[async_trait]
impl Handler for TelegramHandler {
    async fn handle(&self, message: Incoming, chat: Chat) -> Option<String> {
        let reply_chat = chat.clone();
        self.receive(message, chat).await.unwrap_or_else(|error| {
            reply_chat
                .is_authorized()
                .then(|| format!("Error: {error}"))
        })
    }
}
