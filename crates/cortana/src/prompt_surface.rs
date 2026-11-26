use cortana_channel_telegram::{Asking, Client, Prompt, Reply, escape_html};
use cortana_core::BoxError;
use serde::Serialize;

use crate::desktop::{Desktop, DesktopPrompt};

/// User-visible source of an owner prompt.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PromptSource {
    Turn(String),
    Task(u64),
}

/// Topic and channel metadata that follows a prompt through its entire lifetime.
#[derive(Clone, Default, Debug)]
pub(super) struct PromptContext {
    pub topic: Option<u64>,
    pub topic_title: Option<String>,
    pub source: Option<PromptSource>,
    pub reply_to: Option<i64>,
}

impl PromptContext {
    pub(super) fn background(&self) -> bool {
        matches!(self.source, Some(PromptSource::Task(_)))
    }
}

pub(super) fn topic_label(title: &str, separator: &str, text: &str) -> String {
    format!("〔{title}〕{separator}{text}")
}

/// A conversation that can display HTML cards and accept button or text replies.
pub(super) enum HtmlSurface<'a> {
    Telegram(Client, i64),
    Desktop(&'a Desktop),
}

pub(super) enum HtmlAsking {
    Telegram(Asking),
    Desktop(DesktopPrompt),
}

impl HtmlSurface<'_> {
    pub(super) async fn ask(
        self,
        prompt: &Prompt,
        hint: &str,
        context: &PromptContext,
    ) -> Result<HtmlAsking, BoxError> {
        Ok(match self {
            Self::Telegram(client, chat_id) => HtmlAsking::Telegram(
                client
                    .ask_with_reply(chat_id, &with_hint(prompt, hint), context.reply_to)
                    .await?,
            ),
            Self::Desktop(desktop) => HtmlAsking::Desktop(desktop.ask(prompt, hint, context)?),
        })
    }

    pub(super) async fn notice(self, text: &str, context: &PromptContext) -> Result<(), BoxError> {
        match self {
            Self::Telegram(client, chat_id) => {
                let tagged = context
                    .topic_title
                    .as_ref()
                    .map(|title| topic_label(title, " ", text));
                client
                    .send(chat_id, tagged.as_deref().unwrap_or(text), None)
                    .await?;
                Ok(())
            }
            Self::Desktop(desktop) => desktop.notice(text, context.topic),
        }
    }
}

impl HtmlAsking {
    pub(super) fn channel(&self) -> &'static str {
        match self {
            Self::Telegram(_) => "telegram",
            Self::Desktop(_) => "desktop",
        }
    }

    pub(super) async fn reply(&mut self) -> Result<Reply, BoxError> {
        match self {
            Self::Telegram(asking) => asking
                .reply()
                .await
                .ok_or_else(|| "Telegram approvals are unavailable".into()),
            Self::Desktop(asking) => Ok(asking.reply().await),
        }
    }

    pub(super) async fn edit(&mut self, prompt: &Prompt, hint: &str) -> Result<(), BoxError> {
        match self {
            Self::Telegram(asking) => asking.edit(&with_hint(prompt, hint)).await,
            Self::Desktop(asking) => asking.edit(prompt),
        }
    }

    pub(super) async fn close(self, html: &str) -> Result<(), BoxError> {
        match self {
            Self::Telegram(asking) => asking.close(html).await,
            Self::Desktop(asking) => asking.close(html),
        }
    }
}

fn with_hint(prompt: &Prompt, hint: &str) -> Prompt {
    Prompt {
        html: format!("{}\n\n<i>{}</i>", prompt.html, escape_html(hint)),
        buttons: prompt.buttons.clone(),
    }
}
