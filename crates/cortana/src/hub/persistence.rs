use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};

use cortana_channel_telegram::Client;
use cortana_core::{BoxError, EntryKind, Message, RunContext, Tape, TapeEntry};
use cortana_topic::TopicInfo;
use tokio::time;

use super::{
    CLEANUP_GRACE, Cancelled, Hub, QueuedTurn, ResumeMode, Surface, TopicSlot, default_topic,
    is_active_output_authorized_sync, now_ms,
};
use crate::{
    app::App,
    attachments,
    desktop::DESKTOP_TAPE,
    owner_scope::OWNER_SPACE,
    pending_work::{PendingTurn, PendingTurnKind, RESUME_SOURCE},
};

pub(super) struct ShutdownWork {
    running: Option<InterruptedTurn>,
    queued: Vec<Arc<QueuedTurn>>,
}

struct InterruptedTurn {
    trigger: Arc<QueuedTurn>,
    target: Arc<QueuedTurn>,
    absorbed: Vec<Arc<QueuedTurn>>,
    start_entry_id: u64,
}

impl ShutdownWork {
    pub(super) fn capture(slot: &TopicSlot, matches: &impl Fn(&str) -> bool) -> Option<Self> {
        let active = slot.running.as_ref().filter(|running| !running.cancelled);
        let running = active
            .filter(|running| !running.trigger.command && matches(&running.active_channel))
            .map(|running| InterruptedTurn {
                trigger: running.trigger.clone(),
                target: running
                    .absorbed
                    .iter()
                    .find(|job| {
                        job.channel == running.active_channel && job.id == running.active_turn_id
                    })
                    .unwrap_or(&running.trigger)
                    .clone(),
                absorbed: running.absorbed.clone(),
                start_entry_id: running.start_entry_id,
            });
        let queued: Vec<_> = active
            .into_iter()
            .flat_map(|running| &running.pending)
            .chain(&slot.inbox)
            .filter(|job| !job.command && matches(&job.channel))
            .cloned()
            .collect();
        (running.is_some() || !queued.is_empty()).then_some(Self { running, queued })
    }

    async fn save(
        self,
        app: &App,
        space: &str,
        items: &mut Vec<PendingTurn>,
    ) -> Result<(), BoxError> {
        let result = if let Some(running) = self.running {
            running.save(app, space, items).await
        } else {
            Ok(())
        };
        for job in self.queued {
            save_job(app, space, &job, queued_kind(&job), items);
        }
        result
    }
}

impl InterruptedTurn {
    async fn save(
        self,
        app: &App,
        space: &str,
        items: &mut Vec<PendingTurn>,
    ) -> Result<(), BoxError> {
        let tape = app.agent.tape(self.trigger.topic.tape.as_str());
        let entries = tape.entries().await?;
        let entries = entries
            .split_at(entries.partition_point(|entry| entry.id <= self.start_entry_id))
            .1;
        let messages = entries
            .iter()
            .filter(|entry| entry.meta["source"] != "task" && entry.meta["source"] != "retopic");
        let latest_assistant =
            entries
                .iter()
                .enumerate()
                .rev()
                .find_map(|(index, entry)| match &entry.kind {
                    EntryKind::Message(Message::Assistant(message))
                        if entry.meta["source"] != "task" =>
                    {
                        Some((index, message))
                    }
                    _ => None,
                });
        let final_written = latest_assistant.is_some_and(|(index, message)| {
            message.tool_calls.is_empty()
                && !entries[index + 1..].iter().any(|entry| {
                    matches!(&entry.kind, EntryKind::Event { name, data }
                        if name == "run" && (data["status"] == "error" || data["error"].is_string()))
                })
        });
        let initial_user = messages.clone().find(|entry| is_user(entry));
        if !final_written {
            let was_continuing =
                matches!(self.trigger.resume_mode, Some(ResumeMode::Continue { .. }));
            if initial_user.is_some() || was_continuing {
                let interrupted_tool = if messages
                    .clone()
                    .any(|entry| matches!(entry.kind, EntryKind::Message(_)))
                {
                    latest_assistant.is_some_and(|(index, message)| {
                        message.tool_calls.iter().any(|call| {
                            !entries[index + 1..].iter().any(|entry| {
                                matches!(&entry.kind, EntryKind::Message(Message::Tool(result))
                                    if result.call_id == call.id)
                            })
                        })
                    })
                } else {
                    matches!(
                        self.trigger.resume_mode,
                        Some(ResumeMode::Continue {
                            interrupted_tool: true
                        })
                    )
                };
                save_job(
                    app,
                    space,
                    &self.target,
                    PendingTurnKind::Continue { interrupted_tool },
                    items,
                );
            } else {
                save_job(app, space, &self.trigger, queued_kind(&self.trigger), items);
            }
        }
        let mut attachment_error = None;
        if let Some(entry) = initial_user
            && let Err(error) = finish_attachments(&tape, entries, entry, &self.trigger).await
        {
            attachment_error = Some(error);
        }
        // The step hook reserves an interjection before appending its user entry.
        // If that append was interrupted, the input still needs to be queued.
        for job in self.absorbed {
            if let Some(entry) = messages.clone().find(|entry| {
                is_user(entry)
                    && entry.meta["channel"] == job.channel
                    && entry.meta["message_id"] == job.id
            }) {
                if let Err(error) = finish_attachments(&tape, entries, entry, &job).await {
                    attachment_error.get_or_insert(error);
                }
            } else {
                save_job(app, space, &job, queued_kind(&job), items);
            }
        }
        attachment_error.map_or(Ok(()), Err)
    }
}

fn is_user(entry: &TapeEntry) -> bool {
    matches!(entry.kind, EntryKind::Message(Message::User(_)))
}

async fn finish_attachments(
    tape: &Tape,
    entries: &[TapeEntry],
    user: &TapeEntry,
    job: &QueuedTurn,
) -> Result<(), BoxError> {
    if job.attachments.is_empty()
        || entries.iter().any(|entry| matches!(&entry.kind,
            EntryKind::Event { name, data } if name == attachments::EVENT && data["user_entry_id"] == user.id))
    {
        return Ok(());
    }
    let Some(run_id) = user.meta["run_id"].as_str() else {
        return Ok(());
    };
    let run = RunContext {
        tape: tape.clone(),
        run_id: run_id.to_owned(),
        state: Arc::default(),
        step: 1,
    };
    attachments::record(&run, user.id, &job.id, &job.caption, &job.attachments).await
}

fn queued_kind(job: &QueuedTurn) -> PendingTurnKind {
    if let Some(ResumeMode::Continue { interrupted_tool }) = job.resume_mode {
        return PendingTurnKind::Continue { interrupted_tool };
    }
    PendingTurnKind::Queued {
        text: job.text.clone(),
        caption: job.caption.clone(),
        display_text: job.display_text.clone(),
        display_attachments: job.display_attachments.clone(),
        attachments: job.attachments.clone(),
        internal_approval: job.internal_approval.clone(),
    }
}

fn save_job(
    app: &App,
    space: &str,
    job: &QueuedTurn,
    kind: PendingTurnKind,
    items: &mut Vec<PendingTurn>,
) {
    if (job.channel != DESKTOP_TAPE && !job.channel.starts_with("telegram:"))
        || job.conv.is_revoked()
        || !is_active_output_authorized_sync(
            &app.owner_scope,
            space,
            &job.channel,
            &job.surface,
            &job.conv,
        )
    {
        return;
    }
    let telegram_sender_id = match &job.surface {
        Surface::Telegram(telegram) => telegram.chat.sender_id(),
        _ => None,
    };
    items.push(PendingTurn {
        space: space.to_owned(),
        topic_id: job.topic_id(),
        tape: job.topic.tape.clone(),
        channel: job.channel.clone(),
        saved_at: now_ms(),
        kind,
        tg_message_id: job.tg_message_id,
        original_tg_message_id: job.original_tg_message_id,
        telegram_sender_id,
        reply_to: job.reply_to.clone(),
    });
}

impl Hub {
    /// Stop new work and keep the queued work available for the shutdown sweep.
    fn prepare_shutdown(&self, app: &App, matches: impl Fn(&str) -> bool) {
        for (name, conv) in self.0.channels.lock().unwrap().iter() {
            if matches(name) && !conv.preserving.swap(true, SeqCst) {
                conv.disconnect(app, name);
            }
        }
    }

    /// Freeze Telegram intake while the current workers receive their drain period.
    pub(crate) fn prepare_telegram_shutdown(&self, app: &App) {
        self.prepare_shutdown(app, |channel| channel.starts_with("telegram:"));
    }

    /// Cancel active Desktop turns and persist the work that can be resumed.
    pub(crate) async fn shutdown_conversation(
        &self,
        app: &App,
        channel: &str,
    ) -> Result<(), BoxError> {
        self.prepare_shutdown(app, |name| name == channel);
        self.finish_channels(app, |name| name == channel, true)
            .await
    }

    /// Give active turns time to finish before aborting the remainder.
    pub(crate) async fn drain_prefix(
        &self,
        app: &App,
        prefix: &str,
        timeout: Duration,
        save_pending: bool,
    ) -> Result<(), BoxError> {
        if save_pending {
            self.prepare_shutdown(app, |name| name.starts_with(prefix));
        } else {
            self.disconnect_prefix(app, prefix);
        }
        let spaces: Vec<_> = self.0.spaces.lock().unwrap().values().cloned().collect();
        let expired = time::timeout(timeout, async {
            for space in &spaces {
                space.wait_idle_for_prefix(prefix, save_pending).await;
            }
        })
        .await
        .is_err();
        if expired || save_pending {
            self.finish_channels(app, |channel| channel.starts_with(prefix), save_pending)
                .await?;
        }
        Ok(())
    }

    async fn finish_channels(
        &self,
        app: &App,
        matches: impl Fn(&str) -> bool,
        save_pending: bool,
    ) -> Result<(), BoxError> {
        let spaces: Vec<_> = self
            .0
            .spaces
            .lock()
            .unwrap()
            .iter()
            .map(|(name, space)| (name.clone(), space.clone()))
            .collect();
        let mut cancelled = Cancelled::default();
        let mut checkpoints = Vec::new();
        for (name, space) in &spaces {
            let result = space.cancel_channels(app, &matches, save_pending);
            cancelled.queued.extend(result.queued);
            cancelled.running.extend(result.running);
            checkpoints.extend(result.checkpoints.into_iter().map(|work| (name, work)));
        }
        self.finish_cancelled(app, cancelled).await;
        let mut items = Vec::new();
        let mut error = None;
        for (space, work) in checkpoints {
            if let Err(failure) = work.save(app, space, &mut items).await {
                error.get_or_insert(failure);
            }
        }
        app.pending_work.append(items).await?;
        error.map_or(Ok(()), Err)
    }

    /// Stop title generation before checkpointing the transcript database.
    pub(crate) async fn stop_titles(&self) {
        let mut titles = Vec::new();
        for space in self.0.spaces.lock().unwrap().values() {
            for slot in space.topics.lock().unwrap().values_mut() {
                if let Some(task) = slot.generating_title.take() {
                    task.abort();
                    titles.push(task);
                }
            }
        }
        let _ = time::timeout(CLEANUP_GRACE, async {
            for title in titles {
                let _ = title.await;
            }
        })
        .await;
    }

    /// Resume Desktop work once the backend can emit protocol frames.
    pub(crate) async fn resume_desktop(&self, app: &Arc<App>) -> Result<(), BoxError> {
        let items = app
            .pending_work
            .take_matching(|turn| turn.channel == DESKTOP_TAPE)
            .await?;
        self.restore_pending(app, items, None).await
    }

    /// Claim saved Telegram work only after the bot holds the channel lease.
    pub(crate) async fn resume_telegram(
        &self,
        app: &Arc<App>,
        client: &Client,
    ) -> Result<(), BoxError> {
        let items = app
            .pending_work
            .take_matching(|turn| turn.channel.starts_with("telegram:"))
            .await?;
        self.restore_pending(app, items, Some(client)).await
    }

    async fn restore_pending(
        &self,
        app: &Arc<App>,
        items: Vec<PendingTurn>,
        telegram: Option<&Client>,
    ) -> Result<(), BoxError> {
        let mut retry = Vec::new();
        for (index, item) in items.into_iter().enumerate() {
            let result = self.restore_route(app, &item, telegram).await;
            let (space_name, topic, surface) = match result {
                Ok(Some(route)) => route,
                Ok(None) => continue,
                Err(_) => {
                    retry.push(item);
                    continue;
                }
            };
            let saved = item.clone();
            let conv = self.conversation(&item.channel);
            let space = self.space(&space_name);
            let id = item.tg_message_id.map_or_else(
                || format!("resume-{}-{index}", item.saved_at),
                |id| id.to_string(),
            );
            let mut job = QueuedTurn {
                id,
                channel: item.channel,
                conv: conv.clone(),
                text: String::new(),
                caption: String::new(),
                display_text: None,
                display_attachments: None,
                attachments: Vec::new(),
                topic,
                tg_message_id: item.tg_message_id,
                original_tg_message_id: item.original_tg_message_id,
                reply_to: item.reply_to,
                trigger_seq: conv.owner_seq.load(SeqCst),
                arrival_reply_epoch: conv.reply_seq.load(SeqCst),
                surface,
                command: false,
                internal_approval: None,
                resume_mode: Some(ResumeMode::Queued),
                interjected_emitted: AtomicBool::new(false),
            };
            match item.kind {
                PendingTurnKind::Continue { interrupted_tool } => {
                    job.resume_mode = Some(ResumeMode::Continue { interrupted_tool });
                }
                PendingTurnKind::Queued {
                    text,
                    caption,
                    display_text,
                    display_attachments,
                    attachments,
                    internal_approval,
                } => {
                    job.text = text;
                    job.caption = caption;
                    job.display_text = display_text;
                    job.display_attachments = display_attachments;
                    job.attachments = attachments;
                    job.internal_approval = internal_approval;
                }
            }
            if telegram.is_some() {
                self.attach(&job.channel, job.surface.clone());
            }
            if !self.enqueue(app, &space_name, &space, Arc::new(job))
                && conv.preserving.load(SeqCst)
            {
                retry.push(saved);
            }
        }
        if !retry.is_empty() {
            tracing::warn!("Could not read the route for some pending conversation work");
            app.pending_work.append(retry).await?;
        }
        Ok(())
    }

    async fn restore_route(
        &self,
        app: &App,
        item: &PendingTurn,
        telegram: Option<&Client>,
    ) -> Result<Option<(String, TopicInfo, Surface)>, BoxError> {
        let (space, surface) = if let Some(client) = telegram {
            let Some((chat, sender)) = item.telegram_route() else {
                return Ok(None);
            };
            if !client.allows_chat(chat) || !client.is_allowed(sender) {
                return Ok(None);
            }
            let scope = app
                .owner_scope
                .resolve_telegram(&app.topics, chat, sender, chat > 0)
                .await?;
            if scope.space != item.space || scope.channel != item.channel {
                return Ok(None);
            }
            (
                scope.space,
                Surface::telegram(client.chat_for_sender(chat, sender), chat > 0),
            )
        } else {
            if item.space != DESKTOP_TAPE && item.space != OWNER_SPACE {
                return Ok(None);
            }
            let scope = app
                .owner_scope
                .resolve_desktop(&app.topics, app.store.as_ref())
                .await?;
            (scope.space, self.conversation(DESKTOP_TAPE).surface()?)
        };
        let topic = if space == item.space {
            app.topics.get(&space, item.topic_id).await?
        } else if item.space == DESKTOP_TAPE && space == OWNER_SPACE {
            app.topics.find_by_tape_readonly(&space, &item.tape).await?
        } else {
            return Ok(None);
        };
        let missing_topic = topic.is_none();
        let topic = match topic {
            Some(topic) if topic.tape == item.tape => topic,
            None if space == item.space && item.topic_id == 1 && item.tape == item.channel => {
                default_topic(&item.channel)
            }
            _ => return Ok(None),
        };
        let approval = match &item.kind {
            PendingTurnKind::Continue { .. } => {
                let entries = app.store.read(&topic.tape).await?;
                let Some(user) = entries
                    .iter()
                    .rev()
                    .find(|entry| is_user(entry) && entry.meta["source"] != RESUME_SOURCE)
                else {
                    return Ok(None);
                };
                user.meta["source"] == crate::approvals::SOURCE
            }
            PendingTurnKind::Queued {
                internal_approval, ..
            } => internal_approval.is_some(),
        };
        if missing_topic && !approval {
            return Ok(None);
        }
        Ok(Some((space, topic, surface)))
    }
}
