//! Deferred shell and file approvals and delivery to their originating run or topic.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
};

use async_trait::async_trait;
use cortana_channel_telegram::Prompt;
use cortana_core::{BoxError, EntryKind, Error, Hook, Message, RunContext, RunOutput, Tape};
use cortana_files::{ApprovalRequest, FileAction};
use cortana_live::{origin, task_id, thread};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{oneshot, watch};

use crate::{
    app::App,
    claude_prompts::{ApprovalChoice, ApprovalOptions, close},
    hub::TURN_STATE_KEY,
    mcp_prompts::clip,
    prompt_surface::{HtmlAsking, HtmlSurface, PromptContext},
};

const MAX_PENDING_PER_CONVERSATION: usize = 8;
pub(super) const SOURCE: &str = "approval";

#[derive(Clone, Default)]
pub(super) struct PendingApprovals(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    next: u64,
    active: HashMap<String, ActiveRun>,
    open: HashMap<String, OpenApproval>,
}

#[derive(Clone, PartialEq, Eq)]
enum RunSource {
    Turn(String),
    Task { id: u64, run_id: String },
}

impl RunSource {
    fn from_run(run: &RunContext) -> Option<Self> {
        if let Some(id) = task_id(run) {
            return Some(Self::Task {
                id,
                run_id: run.run_id.clone(),
            });
        }
        let turn = run.state.get(TURN_STATE_KEY)?.as_str()?;
        Some(Self::Turn(turn.to_owned()))
    }
}

struct ActiveRun {
    conversation: String,
    source: RunSource,
    updates: Vec<Delivery>,
}

struct OpenApproval {
    conversation: String,
    source: RunSource,
    tape: String,
    key: Key,
    shown: watch::Receiver<bool>,
    // Present until the owner responds. Dropping the sender closes the unanswered card.
    cancel: Option<oneshot::Sender<()>>,
}

#[derive(PartialEq, Eq)]
pub(super) enum Key {
    Shell { cwd: PathBuf, command: String },
    File { resolved: PathBuf, action: FileKey },
}

#[derive(PartialEq, Eq)]
pub(super) enum FileKey {
    Read {
        offset: usize,
        limit: Option<usize>,
    },
    Write([u8; 32]),
    Edit {
        old: [u8; 32],
        new: [u8; 32],
        replace_all: bool,
    },
}

impl Key {
    pub(super) fn file(request: &ApprovalRequest<'_>) -> Self {
        let digest = |text: &str| Sha256::digest(text.as_bytes()).into();
        let action = match request.action {
            FileAction::Read { offset, limit } => FileKey::Read { offset, limit },
            FileAction::Write { content } => FileKey::Write(digest(content)),
            FileAction::Edit {
                old_text,
                new_text,
                replace_all,
            } => FileKey::Edit {
                old: digest(old_text),
                new: digest(new_text),
                replace_all,
            },
        };
        Self::File {
            resolved: request.resolved_path.to_owned(),
            action,
        }
    }

    fn file_read(&self) -> bool {
        matches!(
            self,
            Self::File {
                action: FileKey::Read { .. },
                ..
            }
        )
    }
}

pub(super) struct Card<'a> {
    pub key: Key,
    pub summary: String,
    pub surface: HtmlSurface<'a>,
    pub body: String,
    pub hint: &'a str,
    pub context: PromptContext,
}

pub(super) enum Pending<D, R> {
    New {
        id: String,
        decision: oneshot::Receiver<D>,
        result: oneshot::Sender<R>,
    },
    Existing(String),
}

pub(super) enum Decision {
    Allow,
    Deny(Option<String>),
}

pub(super) struct ResultData {
    approved: bool,
    owner_note: Option<String>,
    output: String,
    is_error: bool,
}

impl From<Decision> for cortana_shell::Decision {
    fn from(decision: Decision) -> Self {
        match decision {
            Decision::Allow => Self::Allow,
            Decision::Deny(note) => Self::Deny(note),
        }
    }
}

impl From<Decision> for cortana_files::Decision {
    fn from(decision: Decision) -> Self {
        match decision {
            Decision::Allow => Self::Allow,
            Decision::Deny(note) => Self::Deny(note),
        }
    }
}

impl From<cortana_shell::DeferredResult> for ResultData {
    fn from(result: cortana_shell::DeferredResult) -> Self {
        Self {
            approved: result.approved,
            owner_note: result.owner_note,
            output: result.output,
            is_error: result.is_error,
        }
    }
}

impl From<cortana_files::DeferredResult> for ResultData {
    fn from(result: cortana_files::DeferredResult) -> Self {
        Self {
            approved: result.approved,
            owner_note: result.owner_note,
            output: result.output,
            is_error: result.is_error,
        }
    }
}

pub(super) struct ApprovalUpdate {
    pub id: String,
    pub text: String,
    pub meta: Map<String, Value>,
    follow_up: bool,
}

impl ApprovalUpdate {
    fn new(id: String, summary: &str, result: ResultData) -> Self {
        let mut meta = Map::from_iter([
            ("source".into(), json!(SOURCE)),
            ("approval_id".into(), json!(&id)),
        ]);
        let decision = if result.approved {
            "approved"
        } else {
            "denied"
        };
        let status = if result.is_error { "error" } else { "ok" };
        let mut text = format!(
            "[Approval update: {id}]\nAction: {summary}\nDecision: {decision} by owner\nStatus: {status}"
        );
        let follow_up = result.approved || result.owner_note.is_some();
        if let Some(note) = result.owner_note {
            let note = clip(&note, 2_000);
            text.push_str(&format!("\nOwner note: {note}"));
            meta.insert("owner_note".into(), json!(note));
        }
        if result.approved {
            text.push_str("\nOutput:\n");
            text.push_str(&clip(&result.output, 50_000));
        }
        Self {
            id,
            text,
            meta,
            follow_up,
        }
    }
}

struct Target {
    app: Weak<App>,
    conversation: String,
    thread: String,
    reply_to: Option<i64>,
}

struct Delivery {
    target: Target,
    update: ApprovalUpdate,
}

impl Delivery {
    async fn forward(self) {
        if self.update.follow_up
            && let Some(app) = self.target.app.upgrade()
        {
            app.hub
                .deliver_approval(
                    &app,
                    &self.target.conversation,
                    &self.target.thread,
                    self.target.reply_to,
                    self.update,
                )
                .await;
        }
    }
}

impl PendingApprovals {
    pub(super) async fn request<D, R>(
        &self,
        app: &Arc<App>,
        run: &RunContext,
        card: Card<'_>,
    ) -> Result<Pending<D, R>, String>
    where
        D: From<Decision> + Send + 'static,
        R: Into<ResultData> + Send + 'static,
    {
        let source =
            RunSource::from_run(run).ok_or("The approval's originating run is unavailable.")?;
        let target = Target {
            app: Arc::downgrade(app),
            conversation: origin(run).to_owned(),
            thread: thread(run).to_owned(),
            reply_to: card.context.reply_to,
        };
        let file_read = card.key.file_read();
        let tape = run.tape.clone();
        let reserved = app
            .hub
            .with_approval_surface(
                &target.conversation,
                card.surface.follow_up_surface(),
                || {
                    self.reserve(
                        app,
                        target.conversation.clone(),
                        &tape,
                        &run.run_id,
                        source,
                        card.key,
                    )
                },
            )
            .ok_or("The approval's originating conversation is unavailable.")??;
        let (entry, mut cancelled, shown) = match reserved {
            Reserved::New {
                entry,
                cancelled,
                shown,
            } => (entry, cancelled, shown),
            Reserved::Existing { id, mut shown } => {
                // A parallel call can match while the Telegram card is still being sent.
                shown
                    .wait_for(|sent| *sent)
                    .await
                    .map_err(|_| "The matching approval card could not be opened.")?;
                return Ok(Pending::Existing(id));
            }
        };
        let options = ApprovalOptions::Once;
        let prompt = Prompt {
            html: card.body,
            buttons: options.buttons(),
        };
        let mut asking = tokio::select! {
            biased;
            _ = &mut cancelled => return Err("The approval request was cancelled.".into()),
            asking = card.surface.ask(&prompt, card.hint, &card.context) => {
                asking.map_err(|error| format!("Could not ask the owner for approval ({error})."))?
            }
        };

        let id = entry.id.clone();
        let (decision_tx, decision) = oneshot::channel();
        let (result, result_rx) = oneshot::channel::<R>();
        tokio::spawn(async move {
            let choice = tokio::select! {
                biased;
                _ = cancelled => return,
                choice = wait_for_choice(&mut asking) => match choice {
                    Ok(choice) => choice,
                    Err(_) => return,
                },
            };
            if !entry.mark_answered() {
                return;
            }
            close(asking, &prompt.html, &choice.outcome()).await;
            let decision = match choice {
                ApprovalChoice::Allow => Decision::Allow,
                ApprovalChoice::Deny(note) => Decision::Deny(note),
                ApprovalChoice::AllowAlways | ApprovalChoice::AllowSite(_) => {
                    unreachable!("one-time approval options")
                }
            };
            if decision_tx.send(decision.into()).is_err() {
                return;
            }
            let Ok(result) = result_rx.await else {
                return;
            };
            let result = result.into();
            let image = if file_read && result.approved && !result.is_error {
                file_image(&tape, &entry.id).await
            } else {
                None
            };
            let mut update = ApprovalUpdate::new(entry.id.clone(), &card.summary, result);
            if let Some(image) = image {
                update.meta.insert("file_image".into(), image);
            }
            let approvals = entry.approvals.clone();
            drop(entry);
            approvals
                .deliver(tape.name(), Delivery { target, update })
                .await;
        });
        shown.send_replace(true);
        Ok(Pending::New {
            id,
            decision,
            result,
        })
    }

    fn reserve(
        &self,
        app: &App,
        conversation: String,
        tape: &Tape,
        run_id: &str,
        source: RunSource,
        key: Key,
    ) -> Result<Reserved, String> {
        let mut state = self.0.lock().unwrap();
        if !state
            .active
            .get(tape.name())
            .is_some_and(|run| run.source == source)
            || matches!(source, RunSource::Task { id, .. } if !app.live.is_task_running(id))
        {
            return Err("The approval's originating run is no longer active.".into());
        }
        if let Some((id, open)) = state
            .open
            .iter()
            .find(|(_, open)| open.tape == tape.name() && open.key == key)
        {
            return Ok(Reserved::Existing {
                id: id.clone(),
                shown: open.shown.clone(),
            });
        }
        if state
            .open
            .values()
            .filter(|open| open.conversation == conversation)
            .count()
            >= MAX_PENDING_PER_CONVERSATION
        {
            return Err("This conversation already has eight pending approvals. Continue independent work or report progress and let the owner resolve existing approvals before asking for more.".into());
        }
        state.next += 1;
        let id = format!("{run_id}-{:x}", state.next);
        let (cancel, cancelled) = oneshot::channel();
        let (shown, show_status) = watch::channel(false);
        state.open.insert(
            id.clone(),
            OpenApproval {
                conversation,
                source,
                tape: tape.name().to_owned(),
                key,
                shown: show_status,
                cancel: Some(cancel),
            },
        );
        Ok(Reserved::New {
            entry: Reservation {
                approvals: self.clone(),
                id,
            },
            cancelled,
            shown,
        })
    }

    pub(super) fn register_turn(
        &self,
        tape: &str,
        conversation: &str,
        turn: &str,
    ) -> RegisteredTurn {
        let source = RunSource::Turn(turn.to_owned());
        self.register(tape, conversation, source.clone());
        RegisteredTurn {
            approvals: self.clone(),
            tape: tape.to_owned(),
            source,
            finished: false,
        }
    }

    fn register(&self, tape: &str, conversation: &str, source: RunSource) {
        self.0.lock().unwrap().active.insert(
            tape.to_owned(),
            ActiveRun {
                conversation: conversation.to_owned(),
                source,
                updates: Vec::new(),
            },
        );
    }

    fn unregister(&self, tape: &str, source: &RunSource, finished: bool) {
        let updates = {
            let mut state = self.0.lock().unwrap();
            if !state
                .active
                .get(tape)
                .is_some_and(|run| &run.source == source)
            {
                return;
            }
            state
                .active
                .remove(tape)
                .expect("matching active run")
                .updates
        };
        if finished && updates.iter().any(|delivery| delivery.update.follow_up) {
            tokio::spawn(async move {
                for delivery in updates {
                    delivery.forward().await;
                }
            });
        }
    }

    async fn deliver(&self, run_tape: &str, delivery: Delivery) {
        let Some(app) = delivery.target.app.upgrade() else {
            return;
        };
        {
            let mut state = self.0.lock().unwrap();
            if let Some(run) = state.active.get_mut(run_tape)
                && match run.source {
                    RunSource::Turn(_) => true,
                    RunSource::Task { id, .. } => app.live.is_task_running(id),
                }
            {
                run.updates.push(delivery);
                return;
            }
        }
        delivery.forward().await;
    }

    pub(super) fn enqueue_turn(
        &self,
        app: &Arc<App>,
        conversation: &str,
        tape: &str,
        turn: &str,
        reply_to: Option<i64>,
        update: ApprovalUpdate,
    ) -> Result<(), ApprovalUpdate> {
        let mut state = self.0.lock().unwrap();
        let Some(run) = state
            .active
            .get_mut(tape)
            .filter(|run| matches!(&run.source, RunSource::Turn(id) if id == turn))
        else {
            return Err(update);
        };
        run.updates.push(Delivery {
            target: Target {
                app: Arc::downgrade(app),
                conversation: conversation.to_owned(),
                thread: tape.to_owned(),
                reply_to,
            },
            update,
        });
        Ok(())
    }

    pub(super) fn cancel_turn(&self, conversation: &str, turn: &str) {
        self.cancel(|name, source| {
            name == conversation && matches!(source, RunSource::Turn(id) if id == turn)
        });
    }

    pub(super) fn cancel_task(&self, task: u64) {
        self.cancel(|_, source| matches!(source, RunSource::Task { id, .. } if *id == task));
    }

    pub(super) fn cancel_conversation(&self, conversation: &str) {
        self.cancel(|name, _| name == conversation);
    }

    fn cancel(&self, matches: impl Fn(&str, &RunSource) -> bool) {
        let mut state = self.0.lock().unwrap();
        state
            .active
            .retain(|_, run| !matches(&run.conversation, &run.source));
        state
            .open
            .retain(|_, open| open.cancel.is_none() || !matches(&open.conversation, &open.source));
    }

    #[cfg(test)]
    pub(super) fn queued_updates(&self, tape: &str) -> usize {
        self.0
            .lock()
            .unwrap()
            .active
            .get(tape)
            .map_or(0, |run| run.updates.len())
    }
}

async fn wait_for_choice(asking: &mut HtmlAsking) -> Result<ApprovalChoice<'static>, BoxError> {
    loop {
        if let Some(choice) = ApprovalOptions::Once.reply(asking.reply().await?) {
            return Ok(choice);
        }
    }
}

async fn file_image(tape: &Tape, approval_id: &str) -> Option<Value> {
    tape.entries()
        .await
        .ok()?
        .into_iter()
        .rev()
        .find_map(|entry| match entry.kind {
            EntryKind::Event { name, data }
                if name == "file_image" && data["approval_id"] == approval_id =>
            {
                Some(json!({"file": data["file"], "mime_type": data["mime_type"]}))
            }
            _ => None,
        })
}

enum Reserved {
    New {
        entry: Reservation,
        cancelled: oneshot::Receiver<()>,
        shown: watch::Sender<bool>,
    },
    Existing {
        id: String,
        shown: watch::Receiver<bool>,
    },
}

struct Reservation {
    approvals: PendingApprovals,
    id: String,
}

impl Reservation {
    fn mark_answered(&self) -> bool {
        self.approvals
            .0
            .lock()
            .unwrap()
            .open
            .get_mut(&self.id)
            .and_then(|open| open.cancel.take())
            .is_some()
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.approvals.0.lock().unwrap().open.remove(&self.id);
    }
}

pub(super) struct RegisteredTurn {
    approvals: PendingApprovals,
    tape: String,
    source: RunSource,
    finished: bool,
}

impl RegisteredTurn {
    pub(super) fn finish(mut self, finished: bool) {
        self.finished = finished;
    }
}

impl Drop for RegisteredTurn {
    fn drop(&mut self) {
        self.approvals
            .unregister(&self.tape, &self.source, self.finished);
    }
}

#[async_trait]
impl Hook for PendingApprovals {
    async fn on_run_start(&self, run: &RunContext, _: &str) -> Result<(), BoxError> {
        if let Some(source @ RunSource::Task { .. }) = RunSource::from_run(run) {
            self.register(run.tape.name(), origin(run), source);
        }
        Ok(())
    }

    async fn on_step_start(&self, run: &RunContext) -> Result<(), BoxError> {
        let Some(source) = RunSource::from_run(run) else {
            return Ok(());
        };
        let updates = self
            .0
            .lock()
            .unwrap()
            .active
            .get_mut(run.tape.name())
            .filter(|active| active.source == source)
            .map(|active| std::mem::take(&mut active.updates))
            .unwrap_or_default();
        for Delivery { mut update, .. } in updates {
            update.meta.insert("run_id".into(), json!(run.run_id));
            run.tape
                .append(
                    EntryKind::Message(Message::User(update.text)),
                    Value::Object(update.meta),
                )
                .await?;
        }
        Ok(())
    }

    async fn on_run_end(
        &self,
        run: &RunContext,
        _: Result<&RunOutput, &Error>,
    ) -> Result<(), BoxError> {
        if let Some(source @ RunSource::Task { .. }) = RunSource::from_run(run) {
            self.unregister(run.tape.name(), &source, true);
        }
        Ok(())
    }
}
