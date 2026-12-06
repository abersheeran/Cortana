//! Channel hosting and origin-based delivery for the application.

mod lease;
mod processes;
mod supervisor;
mod telegram_handler;

use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use cortana_channel_telegram::{
    Client, ConflictPolicy, Identity, OutboundMedia, PollError, PollStatus, SentMedia,
    run_identified,
};
use cortana_core::BoxError;
use cortana_live::Outbox;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::{
    CLI_TAPE, app::App, claude_prompts::Owners, desktop::DESKTOP_TAPE, hub::task_reply_id,
    prompt_surface::HtmlSurface, terminal,
};

pub(super) use supervisor::Channels;
use telegram_handler::TelegramHandler;

/// Who owns a channel lease, including older pollers discovered by process listing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Host {
    /// Desktop backend.
    Desktop,
    /// Standalone Telegram command.
    Cli,
    /// An older Telegram command detected without a lease.
    Legacy,
}

type Observer = Box<dyn Fn(PollStatus) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// A channel that can run under either application host.
#[async_trait]
pub(super) trait Channel: Send + Sync {
    /// Stable channel name used for routing, leases and protocol state.
    fn name(&self) -> &'static str;
    /// Whether the channel serves this conversation tape.
    fn owns(&self, tape: &str) -> bool;
    /// Owner prompt surface for this conversation, when it belongs to this channel.
    fn html_surface(&self, tape: &str) -> Option<HtmlSurface<'static>>;
    /// Deliver Markdown to an origin this channel serves.
    async fn deliver(
        &self,
        tape: &str,
        text: &str,
        reply_to: Option<i64>,
    ) -> Result<Vec<i64>, BoxError>;
    /// Upload a file to an origin this channel serves.
    async fn deliver_file(
        &self,
        tape: &str,
        media: &OutboundMedia,
        reply_to: Option<i64>,
    ) -> Result<SentMedia, BoxError>;
    /// Poll until stopped or until the transport returns an error.
    async fn run(
        &self,
        app: Arc<App>,
        host: Host,
        observe: Observer,
        stop: oneshot::Receiver<()>,
    ) -> Result<(), PollError>;
}

const TELEGRAM: &str = "telegram";

struct Telegram {
    client: Client,
    identity: Identity,
}

#[async_trait]
impl Channel for Telegram {
    fn name(&self) -> &'static str {
        TELEGRAM
    }

    fn owns(&self, tape: &str) -> bool {
        chat_id(tape).is_some()
    }

    fn html_surface(&self, tape: &str) -> Option<HtmlSurface<'static>> {
        Some(HtmlSurface::Telegram(self.client.clone(), chat_id(tape)?))
    }

    async fn deliver(
        &self,
        tape: &str,
        text: &str,
        reply_to: Option<i64>,
    ) -> Result<Vec<i64>, BoxError> {
        self.client
            .send(
                chat_id(tape).ok_or("Invalid Telegram conversation")?,
                text,
                reply_to,
            )
            .await
    }

    async fn deliver_file(
        &self,
        tape: &str,
        media: &OutboundMedia,
        reply_to: Option<i64>,
    ) -> Result<SentMedia, BoxError> {
        Ok(self
            .client
            .send_media(
                chat_id(tape).ok_or("Invalid Telegram conversation")?,
                media,
                reply_to,
            )
            .await?)
    }

    async fn run(
        &self,
        app: Arc<App>,
        host: Host,
        observe: Observer,
        stop: oneshot::Receiver<()>,
    ) -> Result<(), PollError> {
        let policy = match host {
            Host::Desktop => ConflictPolicy::Managed,
            Host::Cli => ConflictPolicy::Standalone,
            Host::Legacy => unreachable!("only current hosts can run a channel"),
        };
        run_identified(
            self.client.clone(),
            self.identity.clone(),
            Arc::new(TelegramHandler::new(app)),
            policy,
            observe,
            async {
                let _ = stop.await;
            },
        )
        .await
    }
}

/// Telegram's subset of the application's origin names.
pub(super) fn chat_id(tape: &str) -> Option<i64> {
    tape.strip_prefix("telegram:")?.parse().ok()
}

/// Channel label for logs and diagnostics. It never includes a conversation ID.
pub(super) fn origin_name(tape: &str) -> &'static str {
    match tape {
        DESKTOP_TAPE => "desktop",
        CLI_TAPE => "cli",
        _ if tape.starts_with("telegram:") => TELEGRAM,
        _ => "unknown",
    }
}

/// Sends task replies through the same mounted routes as approvals.
pub(super) struct RouterOutbox(pub Arc<Owners>);

#[async_trait]
impl Outbox for RouterOutbox {
    fn accepts(&self, tape: &str) -> bool {
        match tape {
            DESKTOP_TAPE => self.0.desktop.is_some(),
            CLI_TAPE => self.0.terminal.is_some(),
            _ => self.0.telegram().is_some_and(|channel| channel.owns(tape)),
        }
    }

    async fn send(&self, origin: &str, thread: &str, text: &str) -> Result<(), BoxError> {
        let task_id = task_reply_id(text);
        match origin {
            DESKTOP_TAPE if let Some(desktop) = &self.0.desktop => {
                let reply_id = task_id.and_then(|id| {
                    self.0
                        .app()
                        .and_then(|app| app.task_progress.latest_reply(id))
                });
                desktop.task_message(text, task_id, reply_id)
            }
            CLI_TAPE if self.0.terminal.is_some() => terminal::print_message(text),
            _ => {
                let channel = self
                    .0
                    .telegram()
                    .filter(|channel| channel.owns(origin))
                    .ok_or("The origin channel is unavailable")?;
                if let Some((topics, hub)) = self.0.topic_services() {
                    let id = topics
                        .find_by_tape(origin, thread)
                        .await?
                        .map(|topic| topic.id);
                    let trigger = match id {
                        Some(id) => {
                            topics
                                .lookup_task_trigger(origin, task_id.unwrap_or(0), id)
                                .await?
                        }
                        None => None,
                    };
                    let sent = hub
                        .conversation(origin)
                        .send_task_result(id, channel.deliver(origin, text, trigger))
                        .await?;
                    if let Some(id) = id
                        && let Err(error) = topics.record_reply(origin, id, &sent, trigger).await
                    {
                        tracing::warn!(%error, "Could not record Telegram task reply IDs");
                    }
                } else {
                    channel.deliver(origin, text, None).await?;
                }
                Ok(())
            }
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod topic_tests;

#[cfg(test)]
pub(super) async fn fake_telegram() -> (Arc<dyn Channel>, crate::test_support::BotApi) {
    use crate::test_support::{BotApi, BotReply, TOKEN};
    use cortana_channel_telegram::TelegramConfig;

    let api = BotApi::start(|call| Some(BotReply::normal(call))).await;
    let mut config = TelegramConfig::new(TOKEN, Default::default());
    config.api_base = api.base.clone();
    let client = Client::new(&config).unwrap();
    let identity = client.get_me().await.unwrap();
    (Arc::new(Telegram { client, identity }), api)
}
