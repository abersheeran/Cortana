use cortana_channel_telegram::{Asking, Client, Prompt, Reply, escape_html};
use cortana_core::BoxError;

use crate::desktop::{Desktop, DesktopPrompt};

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
    pub(super) async fn ask(self, prompt: &Prompt, hint: &str) -> Result<HtmlAsking, BoxError> {
        Ok(match self {
            Self::Telegram(client, chat_id) => {
                HtmlAsking::Telegram(client.ask(chat_id, &with_hint(prompt, hint)).await?)
            }
            Self::Desktop(desktop) => HtmlAsking::Desktop(desktop.ask(prompt, hint)?),
        })
    }

    pub(super) async fn notice(self, text: &str) -> Result<(), BoxError> {
        match self {
            Self::Telegram(client, chat_id) => client.send(chat_id, text).await,
            Self::Desktop(desktop) => desktop.notice(text),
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
