//! Owner approvals and delivery to their originating run or topic.

mod batch;
mod topic;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

use async_trait::async_trait;
use cortana_channel_telegram::Prompt;
use cortana_core::{BoxError, EntryKind, Error, Hook, Message, RunContext, RunOutput, Tape};
use cortana_files::{ApprovalRequest, FileAction};
use cortana_live::{is_task, origin, task_id, thread};
use cortana_topic::Topics;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{oneshot, watch},
    time::{Instant, sleep_until},
};

use crate::{
    app::{App, Conversations},
    claude_prompts::{ApprovalChoice, ApprovalOptions, close},
    hub::TURN_STATE_KEY,
    mcp_prompts::clip,
    owner_scope::OwnerScope,
    prompt_surface::{HtmlAsking, HtmlSurface, PromptContext},
};

use batch::{Batches, Flush};
use topic::TopicAllows;
pub(super) use topic::{
    FileTopicScope, McpSiteTopicScope, ShellTopicScope, TopicScope, options as topic_options,
};

const MAX_PENDING_PER_CONVERSATION: usize = 8;
pub(super) const SOURCE: &str = "approval";

#[derive(Clone, Default)]
pub(super) struct PendingApprovals {
    state: Arc<Mutex<State>>,
    owner_scope: Option<Arc<OwnerScope>>,
    conversations: Option<Arc<Conversations>>,
    topics: Option<Topics>,
}

type TaskChangeHook = Arc<dyn Fn(u64, usize) + Send + Sync>;

#[derive(Default)]
struct State {
    next: u64,
    active: HashMap<String, ActiveRun>,
    open: HashMap<String, OpenApproval>,
    blocking_threads: HashMap<String, usize>,
    topic_allows: HashMap<(String, String), TopicAllows>,
    grant_sequence: u64,
    batches: Batches,
    on_task_change: Option<TaskChangeHook>,
}

impl State {
    fn task_open_count(&self, task_id: u64) -> usize {
        self.open
            .values()
            .filter(|open| {
                open.cancel.is_some()
                    && matches!(open.source, RunSource::Task { id, .. } if id == task_id)
            })
            .count()
    }

    /// Notify the task tracker while `State` is locked so concurrent approval count transitions
    /// reach `TaskTracker` in the exact order they occurred. The hook must not re-enter
    /// `PendingApprovals`.
    fn notify_task_change(&self, task_id: u64) {
        if let Some(cb) = &self.on_task_change {
            cb(task_id, self.task_open_count(task_id));
        }
    }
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
    thread: String,
    source: RunSource,
    updates: Vec<Delivery>,
}

struct OpenApproval {
    conversation: String,
    source: RunSource,
    tape: String,
    thread: String,
    key: Key,
    shown: watch::Receiver<bool>,
    // Present until the owner responds. Dropping the sender closes the unanswered card.
    cancel: Option<oneshot::Sender<()>>,
}

#[derive(PartialEq, Eq)]
pub(super) enum Key {
    Shell {
        cwd: PathBuf,
        command: String,
    },
    File {
        resolved: PathBuf,
        action: FileKey,
    },
    McpTool {
        server: String,
        tool: String,
        site: Option<String>,
        page: Option<String>,
        args_hash: [u8; 32],
        can_remember: bool,
    },
    McpResource {
        server: String,
        uri: String,
    },
    SendFile {
        resolved: PathBuf,
        as_document: bool,
        caption_hash: [u8; 32],
    },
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
    pub options: ApprovalOptions,
    pub topic_scope: Option<TopicScope>,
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
    AllowAlways,
    AllowSite,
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
            Decision::AllowAlways | Decision::AllowSite => Self::Deny(None),
            Decision::Deny(note) => Self::Deny(note),
        }
    }
}

impl From<Decision> for cortana_files::Decision {
    fn from(decision: Decision) -> Self {
        match decision {
            Decision::Allow => Self::Allow,
            Decision::AllowAlways | Decision::AllowSite => Self::Deny(None),
            Decision::Deny(note) => Self::Deny(note),
        }
    }
}

impl From<Decision> for cortana_mcp::DeferredDecision {
    fn from(decision: Decision) -> Self {
        match decision {
            Decision::Allow => Self::Allow,
            Decision::AllowAlways => Self::AllowAlways,
            Decision::AllowSite => Self::AllowSite,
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

impl From<cortana_mcp::DeferredResult> for ResultData {
    fn from(result: cortana_mcp::DeferredResult) -> Self {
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
    pending_tape: String,
}

impl ApprovalUpdate {
    fn new(id: String, summary: &str, result: ResultData, tape: &Tape) -> Self {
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
        let owner_note = result
            .owner_note
            .as_deref()
            .map(str::trim)
            .filter(|note| !note.is_empty());
        let follow_up = result.approved || owner_note.is_some();
        if let Some(note) = owner_note {
            let note = clip(note, 2_000);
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
            pending_tape: tape.name().to_owned(),
        }
    }

    pub(super) fn add_pending_count(&mut self, approvals: &PendingApprovals) {
        let remaining = approvals
            .state
            .lock()
            .unwrap()
            .remaining(&self.pending_tape);
        if remaining > 0 {
            self.text.push_str(&format!(
                "\nRemaining pending approvals in this topic: {remaining}"
            ));
        }
    }

    fn merge(mut updates: impl Iterator<Item = Self>) -> Self {
        let mut merged = updates.next().expect("approval batch contains an update");
        let mut ids = vec![merged.id.clone()];
        let mut notes = Vec::new();
        let mut files = Vec::new();
        let mut mcp = Vec::new();
        take_metadata(&mut merged.meta, &mut notes, &mut files, &mut mcp);
        for mut update in updates {
            ids.push(update.id);
            merged.text.push_str("\n\n");
            merged.text.push_str(&update.text);
            take_metadata(&mut update.meta, &mut notes, &mut files, &mut mcp);
        }
        if ids.len() > 1 {
            merged.meta.insert("approval_ids".into(), json!(ids));
        }
        if !notes.is_empty() {
            merged
                .meta
                .insert("owner_note".into(), json!(notes.join("\n")));
        }
        put_images(&mut merged.meta, files, mcp);
        merged
    }
}

fn take_metadata(
    meta: &mut Map<String, Value>,
    notes: &mut Vec<String>,
    files: &mut Vec<Value>,
    mcp: &mut Vec<Value>,
) {
    if let Some(Value::String(note)) = meta.remove("owner_note") {
        notes.push(note);
    }
    let file = meta.remove("file_image");
    if let Some(Value::Array(images)) = meta.remove("file_images") {
        files.extend(images);
    } else {
        files.extend(file);
    }
    if let Some(Value::Array(images)) = meta.remove("mcp_images") {
        mcp.extend(images);
    }
}

fn put_images(meta: &mut Map<String, Value>, files: Vec<Value>, mcp: Vec<Value>) {
    if files.len() == 1 {
        meta.insert("file_image".into(), files[0].clone());
    }
    if !files.is_empty() {
        meta.insert("file_images".into(), Value::Array(files));
    }
    if !mcp.is_empty() {
        meta.insert("mcp_images".into(), Value::Array(mcp));
    }
}

#[derive(Clone)]
struct Target {
    app: Weak<App>,
    conversation: String,
    thread: String,
    reply_to: Option<i64>,
}

struct Delivery {
    target: Target,
    source: RunSource,
    update: ApprovalUpdate,
}

impl State {
    fn remaining(&self, tape: &str) -> usize {
        self.open.values().filter(|open| open.tape == tape).count()
    }
}

impl PendingApprovals {
    pub(super) fn with_scope(
        owner_scope: Arc<OwnerScope>,
        conversations: Arc<Conversations>,
        topics: Topics,
    ) -> Self {
        Self {
            state: Arc::default(),
            owner_scope: Some(owner_scope),
            conversations: Some(conversations),
            topics: Some(topics),
        }
    }

    pub(super) fn revoke_shared_telegram_grants(&self) {
        self.state.lock().unwrap().revoke_shared_telegram_grants();
    }

    #[cfg(test)]
    pub(super) fn grant_topic_in_scope(&self, tape: &str, auth_scope: &str, scope: TopicScope) {
        self.state.lock().unwrap().grant(tape, auth_scope, scope);
    }

    #[cfg(test)]
    pub(super) fn has_mcp_site_grant_in_scope(
        &self,
        tape: &str,
        auth_scope: &str,
        server: &str,
        site: &str,
    ) -> bool {
        self.state.lock().unwrap().allows(
            tape,
            auth_scope,
            |grant| matches!(grant, TopicScope::McpSite(allowed) if allowed.server == server && allowed.site == site),
        )
    }

    /// Track a blocking approval prompt on `thread` until the returned guard is dropped.
    pub(super) fn enter_blocking_thread(&self, thread: &str) -> BlockingThreadGuard {
        let mut state = self.state.lock().unwrap();
        *state.blocking_threads.entry(thread.to_owned()).or_insert(0) += 1;
        BlockingThreadGuard {
            state: self.state.clone(),
            thread: thread.to_owned(),
        }
    }

    /// Count open unanswered approval cards (both deferred and blocking) grouped by owning topic tape.
    pub(super) fn pending_threads(&self) -> HashMap<String, usize> {
        let state = self.state.lock().unwrap();
        let mut counts = state.blocking_threads.clone();
        for open in state.open.values() {
            if open.cancel.is_some() {
                *counts.entry(open.thread.clone()).or_insert(0) += 1;
            }
        }
        counts
    }

    fn auth_scope_for_channel(&self, channel: &str) -> String {
        match &self.owner_scope {
            Some(owner_scope) => owner_scope.sync_auth_scope(channel),
            None => channel.to_owned(),
        }
    }

    async fn resolve_task_channel(&self, run: &RunContext) -> String {
        match (&self.owner_scope, &self.topics) {
            (Some(owner_scope), Some(topics)) => owner_scope
                .resolve_task_destination(topics, origin(run), thread(run))
                .await
                .unwrap_or_else(|_| {
                    OwnerScope::fallback_task_destination(origin(run), thread(run))
                }),
            _ => origin(run).to_owned(),
        }
    }

    fn active_channel(&self, run: &RunContext) -> String {
        if is_task(run) {
            if let Some(source) = RunSource::from_run(run)
                && let Some(active) = self
                    .state
                    .lock()
                    .unwrap()
                    .active
                    .get(run.tape.name())
                    .filter(|active| active.source == source)
            {
                return active.conversation.clone();
            }
            return origin(run).to_owned();
        }
        self.conversations
            .as_ref()
            .map(|conversations| conversations.active_origin(run))
            .unwrap_or_else(|| origin(run).to_owned())
    }

    fn auth_scope(&self, run: &RunContext) -> String {
        let channel = self.active_channel(run);
        self.auth_scope_for_channel(&channel)
    }

    pub(super) fn set_active_conversation(&self, tape: &str, turn: &str, conversation: &str) {
        let mut state = self.state.lock().unwrap();
        if let Some(active) = state
            .active
            .get_mut(tape)
            .filter(|run| matches!(&run.source, RunSource::Turn(id) if id == turn))
        {
            active.conversation = conversation.to_owned();
        }
    }

    pub(super) fn sync_task_conversation(&self, run: &RunContext, conversation: &str) {
        let Some(source @ RunSource::Task { .. }) = RunSource::from_run(run) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if let Some(active) = state
            .active
            .get_mut(run.tape.name())
            .filter(|active| active.source == source)
        {
            active.conversation = conversation.to_owned();
        }
    }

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
        let active_channel = card.surface.conversation();
        let target = Target {
            app: Arc::downgrade(app),
            conversation: active_channel,
            thread: thread(run).to_owned(),
            reply_to: card.context.reply_to,
        };
        let file_read = card.key.file_read();
        let mcp_tool = matches!(card.key, Key::McpTool { .. });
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
                        target.thread.clone(),
                        &tape,
                        &run.run_id,
                        source.clone(),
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
        let options = card.options;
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
                choice = wait_for_choice(&mut asking, &options) => match choice {
                    Ok(choice) => choice,
                    Err(_) => return,
                },
            };
            let scope = if matches!(&choice, ApprovalChoice::AllowTopic)
                && let Some(scope) = card.topic_scope
            {
                tokio::task::spawn_blocking(move || scope.at_approval())
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            if target.conversation.starts_with("telegram:")
                && let Some(app) = target.app.upgrade()
            {
                let unauthorized = app.hub.is_channel_revoked(&target.conversation)
                    || matches!(
                        app.owner_scope
                            .resolve_tape_topic(&app.topics, &target.conversation, &target.thread)
                            .await,
                        Ok(crate::owner_scope::TapeTopic::Forbidden) | Err(_)
                    );
                if unauthorized {
                    return;
                }
            }
            if !entry.mark_answered(scope) {
                return;
            }
            let outcome = choice.outcome();
            let decision = match choice {
                ApprovalChoice::Allow | ApprovalChoice::AllowTopic => Decision::Allow,
                ApprovalChoice::AllowAlways => Decision::AllowAlways,
                ApprovalChoice::AllowSite(_) => Decision::AllowSite,
                ApprovalChoice::Deny(note) => Decision::Deny(note),
            };
            // Record the owner's decision before awaiting the channel's card edit.
            let sent = decision_tx.send(decision.into());
            close(asking, &prompt.html, &outcome).await;
            if sent.is_err() {
                return;
            }
            let Ok(result) = result_rx.await else {
                return;
            };
            let result = result.into();
            let (files, mcp) = if result.approved && (file_read || mcp_tool) {
                result_images(&tape, &entry.id, file_read, mcp_tool).await
            } else {
                (Vec::new(), Vec::new())
            };
            let mut update = ApprovalUpdate::new(entry.id.clone(), &card.summary, result, &tape);
            put_images(&mut update.meta, files, mcp);
            let approvals = entry.approvals.clone();
            approvals
                .finish_delivery(
                    tape.name(),
                    &entry.id,
                    Delivery {
                        target,
                        source,
                        update,
                    },
                )
                .await;
        });
        shown.send_replace(true);
        Ok(Pending::New {
            id,
            decision,
            result,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn reserve(
        &self,
        app: &App,
        conversation: String,
        thread: String,
        tape: &Tape,
        run_id: &str,
        source: RunSource,
        key: Key,
    ) -> Result<Reserved, String> {
        let mut state = self.state.lock().unwrap();
        let Some(active) = state
            .active
            .get_mut(tape.name())
            .filter(|run| run.source == source)
        else {
            return Err("The approval's originating run is no longer active.".into());
        };
        if matches!(source, RunSource::Task { id, .. } if !app.live.is_task_running(id)) {
            return Err("The approval's originating run is no longer active.".into());
        }
        active.conversation = conversation.clone();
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
        let task_changed = match source {
            RunSource::Task { id, .. } => Some(id),
            RunSource::Turn(_) => None,
        };
        state.open.insert(
            id.clone(),
            OpenApproval {
                conversation,
                source,
                tape: tape.name().to_owned(),
                thread,
                key,
                shown: show_status,
                cancel: Some(cancel),
            },
        );
        if let Some(task_id) = task_changed {
            state.notify_task_change(task_id);
        }
        Ok(Reserved::New {
            entry: Reservation {
                approvals: self.clone(),
                id,
            },
            cancelled,
            shown,
        })
    }

    pub(super) fn on_task_change(&self, callback: Arc<dyn Fn(u64, usize) + Send + Sync>) {
        self.state.lock().unwrap().on_task_change = Some(callback);
    }

    pub(super) fn register_turn(
        &self,
        tape: &str,
        conversation: &str,
        turn: &str,
    ) -> RegisteredTurn {
        let source = RunSource::Turn(turn.to_owned());
        self.register(tape, conversation, tape, source.clone());
        RegisteredTurn {
            approvals: self.clone(),
            tape: tape.to_owned(),
            source,
            finished: false,
        }
    }

    fn register(&self, tape: &str, conversation: &str, thread: &str, source: RunSource) {
        self.state.lock().unwrap().active.insert(
            tape.to_owned(),
            ActiveRun {
                conversation: conversation.to_owned(),
                thread: thread.to_owned(),
                source,
                updates: Vec::new(),
            },
        );
    }

    fn unregister(&self, tape: &str, source: &RunSource, finished: bool) {
        let flush = {
            let mut state = self.state.lock().unwrap();
            if !state
                .active
                .get(tape)
                .is_some_and(|run| &run.source == source)
            {
                return;
            }
            if matches!(source, RunSource::Task { .. }) {
                state.remove_tape_grants(tape);
            }
            let updates = state
                .active
                .remove(tape)
                .expect("matching active run")
                .updates;
            if !finished {
                return;
            }
            let remaining = state.remaining(tape);
            state
                .batches
                .stage(tape, updates, remaining, Instant::now())
        };
        if let Some(flush) = flush {
            let (approvals, tape) = (self.clone(), tape.to_owned());
            tokio::spawn(async move { approvals.flush_when_ready(&tape, flush).await });
        }
    }

    async fn finish_delivery(&self, tape: &str, id: &str, delivery: Delivery) {
        let Some(app) = delivery.target.app.upgrade() else {
            return;
        };
        let (flush, discarded) = {
            let mut state = self.state.lock().unwrap();
            // Removing the completed card and adding its update are one operation. In particular
            // two simultaneous completions cannot each see an empty set of other pending cards.
            if let Some(removed) = state.open.remove(id) {
                if let RunSource::Task { id, .. } = removed.source {
                    state.notify_task_change(id);
                }
                let flush = if let Some(run) = state.active.get_mut(tape)
                    && match run.source {
                        RunSource::Turn(_) => true,
                        RunSource::Task { id, .. } => app.live.is_task_running(id),
                    } {
                    run.updates.push(delivery);
                    state.ready_batch(tape)
                } else {
                    let remaining = state.remaining(tape);
                    state
                        .batches
                        .stage(tape, [delivery], remaining, Instant::now())
                };
                (flush, false)
            } else {
                // A stop or disconnect can remove the card while its approved tool is running.
                (None, !state.batches.entries.contains_key(tape))
            }
        };
        if let Some(flush) = flush {
            self.flush_when_ready(tape, flush).await;
        } else if discarded && let Some(mcp) = &app.mcp {
            mcp.cleanup_tabs(tape).await;
        }
    }

    async fn flush_when_ready(&self, tape: &str, flush: Flush) {
        let target = loop {
            let deadline = {
                let state = self.state.lock().unwrap();
                let Some(batch) = state
                    .batches
                    .entries
                    .get(tape)
                    .filter(|batch| batch.id == flush.id)
                else {
                    return;
                };
                if flush.immediate || batch.deadline <= Instant::now() {
                    break batch.target().clone();
                }
                batch.deadline
            };
            sleep_until(deadline).await;
        };
        let Some(app) = target.app.upgrade() else {
            drop(self.take_batch(tape, flush.id));
            return;
        };
        app.hub
            .deliver_approval(
                &app,
                &target.conversation,
                &target.thread,
                tape,
                target.reply_to,
                || self.take_batch(tape, flush.id),
            )
            .await;
        // The destination may have gone offline or failed to resolve before taking the batch.
        if self.take_batch(tape, flush.id).is_some()
            && let Some(mcp) = &app.mcp
        {
            mcp.cleanup_tabs(tape).await;
        }
    }

    fn spawn_flush(&self, tape: String, flush: Flush) {
        let approvals = self.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { approvals.flush_when_ready(&tape, flush).await });
        }
    }

    fn take_batch(&self, tape: &str, id: u64) -> Option<ApprovalUpdate> {
        let batch = {
            let mut state = self.state.lock().unwrap();
            if state.batches.entries.get(tape)?.id != id {
                return None;
            }
            state.batches.entries.remove(tape)?
        };
        Some(batch.update())
    }

    pub(super) async fn flush_topic(
        &self,
        conversation: &str,
        thread: &str,
        allow_cross_channel: bool,
    ) {
        let batches = self
            .state
            .lock()
            .unwrap()
            .batches
            .entries
            .iter()
            .filter_map(|(tape, batch)| {
                let target = batch.target();
                (target.thread == thread
                    && (allow_cross_channel || target.conversation == conversation))
                    .then(|| {
                        (
                            tape.clone(),
                            Flush {
                                id: batch.id,
                                immediate: true,
                            },
                        )
                    })
            })
            .collect::<Vec<_>>();
        for (tape, flush) in batches {
            self.flush_when_ready(&tape, flush).await;
        }
    }

    pub(super) fn grant_topic_for_channel(
        &self,
        run: &RunContext,
        channel: &str,
        scope: TopicScope,
    ) {
        let Some(source) = RunSource::from_run(run) else {
            return;
        };
        let tape = run.tape.name();
        let auth_scope = self.auth_scope_for_channel(channel);
        let mut state = self.state.lock().unwrap();
        if state
            .active
            .get(tape)
            .is_some_and(|active| active.source == source)
        {
            state.grant(tape, &auth_scope, scope);
        }
    }

    pub(super) fn shell_allowed(
        &self,
        run: &RunContext,
        cwd: &Path,
        line: &crate::policy::shell::CommandLine<'_>,
    ) -> bool {
        let tape = run.tape.name();
        // Avoid opening scripts for topics that have never received a grant.
        if !self.state.lock().unwrap().has_grants_for_tape(tape) {
            return false;
        }
        let auth_scope = self.auth_scope(run);
        ShellTopicScope::for_command(cwd, line).is_some_and(|scope| {
            self.state.lock().unwrap().allows(
                tape,
                &auth_scope,
                |grant| matches!(grant, TopicScope::Shell(allowed) if *allowed == scope),
            )
        })
    }

    pub(super) fn file_allowed(&self, run: &RunContext, path: &Path) -> bool {
        let auth_scope = self.auth_scope(run);
        self.state.lock().unwrap().allows(
            run.tape.name(),
            &auth_scope,
            |grant| matches!(grant, TopicScope::File(scope) if scope.matches(path)),
        )
    }

    pub(super) fn send_file_allowed(&self, run: &RunContext, path: &Path) -> bool {
        let auth_scope = self.auth_scope(run);
        self.state.lock().unwrap().allows(
            run.tape.name(),
            &auth_scope,
            |grant| matches!(grant, TopicScope::SendFile(scope) if scope.matches(path)),
        )
    }

    /// Whether the run's tape and authorization scope have a topic grant for this MCP server and site.
    pub(super) fn mcp_site_allowed(&self, run: &RunContext, server: &str, site: &str) -> bool {
        let auth_scope = self.auth_scope(run);
        self.state
            .lock()
            .unwrap()
            .allows_mcp_site(run.tape.name(), &auth_scope, server, site)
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
        let mut state = self.state.lock().unwrap();
        let Some(run) = state
            .active
            .get_mut(tape)
            .filter(|run| matches!(&run.source, RunSource::Turn(id) if id == turn))
        else {
            return Err(update);
        };
        run.updates.push(Delivery {
            source: run.source.clone(),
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
        self.cancel(|_, _, name, source| {
            name == conversation && matches!(source, RunSource::Turn(id) if id == turn)
        });
    }

    pub(super) fn cancel_turn_on_tape(
        &self,
        conversation: &str,
        tape: &str,
        turn: &str,
        allow_cross_channel: bool,
    ) {
        self.cancel(|entry_tape, _, name, source| {
            entry_tape == tape
                && (allow_cross_channel || name == conversation)
                && matches!(source, RunSource::Turn(id) if id == turn)
        });
    }

    pub(super) fn cancel_task(&self, task: u64) {
        self.cancel(|_, _, _, source| matches!(source, RunSource::Task { id, .. } if *id == task));
    }

    pub(super) fn cancel_conversation(&self, conversation: &str) {
        let mut state = self.state.lock().unwrap();
        state.revoke_channel_grants(conversation);
        state.cancel(|_, _, name, _| name == conversation);
    }

    pub(super) fn cancel_owner_channel(&self, conversation: &str, owner_threads: &HashSet<String>) {
        self.cancel(|tape, thread, name, _| {
            name == conversation
                && (owner_threads.contains(thread)
                    || tape == crate::owner_scope::OWNER_SPACE
                    || tape.starts_with("owner~")
                    || thread == crate::owner_scope::OWNER_SPACE
                    || thread.starts_with("owner~"))
        });
    }

    pub(super) fn discard_batches(
        &self,
        conversation: &str,
        thread: Option<&str>,
        allow_cross_channel: bool,
    ) {
        self.state
            .lock()
            .unwrap()
            .retain_deliveries(|_, delivery| match thread {
                Some(thread) if allow_cross_channel => delivery.target.thread != thread,
                Some(thread) => {
                    delivery.target.thread != thread || delivery.target.conversation != conversation
                }
                None => delivery.target.conversation != conversation,
            });
    }

    fn cancel(&self, matches: impl Fn(&str, &str, &str, &RunSource) -> bool) {
        let ready = {
            let mut state = self.state.lock().unwrap();
            state.cancel(matches);
            state
                .batches
                .entries
                .keys()
                .filter_map(|tape| state.ready_batch(tape).map(|flush| (tape.clone(), flush)))
                .collect::<Vec<_>>()
        };
        for (tape, flush) in ready {
            self.spawn_flush(tape, flush);
        }
    }

    #[cfg(test)]
    pub(super) fn batch_window(&self, slide: std::time::Duration, limit: std::time::Duration) {
        self.state.lock().unwrap().batches.window = batch::Window { slide, limit };
    }

    #[cfg(test)]
    pub(super) fn buffered_updates(&self, tape: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .batches
            .entries
            .get(tape)
            .map_or(0, |batch| batch.deliveries.len())
    }

    #[cfg(test)]
    pub(super) fn queued_updates(&self, tape: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .active
            .get(tape)
            .map_or(0, |run| run.updates.len())
    }
}

impl State {
    fn ready_batch(&self, tape: &str) -> Option<Flush> {
        let batch = self.batches.entries.get(tape)?;
        (self.remaining(tape) == 0).then_some(Flush {
            id: batch.id,
            immediate: true,
        })
    }

    fn retain_deliveries(&mut self, keep: impl Fn(&str, &Delivery) -> bool) {
        self.batches.entries.retain(|tape, batch| {
            let app = batch.target().app.clone();
            batch.deliveries.retain(|delivery| keep(tape, delivery));
            if !batch.deliveries.is_empty() {
                return true;
            }
            if let Some(mcp) = app.upgrade().and_then(|app| app.mcp.clone())
                && let Ok(runtime) = tokio::runtime::Handle::try_current()
            {
                let tape = tape.clone();
                runtime.spawn(async move { mcp.cleanup_tabs(&tape).await });
            }
            false
        });
    }

    fn cancel(&mut self, matches: impl Fn(&str, &str, &str, &RunSource) -> bool) {
        let mut revoke_tapes = Vec::new();
        self.active.retain(|tape, run| {
            let cancel = matches(tape, &run.thread, &run.conversation, &run.source);
            if cancel && matches!(run.source, RunSource::Task { .. }) {
                revoke_tapes.push(tape.clone());
            }
            !cancel
        });
        for tape in revoke_tapes {
            self.remove_tape_grants(&tape);
        }
        let mut affected = Vec::new();
        self.open.retain(|_, open| {
            let drop_entry = matches(&open.tape, &open.thread, &open.conversation, &open.source);
            if drop_entry && let RunSource::Task { id, .. } = open.source {
                affected.push(id);
            }
            !drop_entry
        });
        self.retain_deliveries(|tape, delivery| {
            !matches(
                tape,
                &delivery.target.thread,
                &delivery.target.conversation,
                &delivery.source,
            )
        });
        affected.sort_unstable();
        affected.dedup();
        for id in affected {
            self.notify_task_change(id);
        }
    }
}

async fn wait_for_choice(
    asking: &mut HtmlAsking,
    options: &ApprovalOptions,
) -> Result<ApprovalChoice, BoxError> {
    loop {
        if let Some(choice) = options.reply(asking.reply().await?) {
            return Ok(choice);
        }
    }
}

async fn result_images(
    tape: &Tape,
    approval_id: &str,
    file_read: bool,
    mcp_tool: bool,
) -> (Vec<Value>, Vec<Value>) {
    let Ok(entries) = tape.entries().await else {
        return (Vec::new(), Vec::new());
    };
    for entry in entries.into_iter().rev() {
        if let EntryKind::Event { name, mut data } = entry.kind
            && data["approval_id"] == approval_id
        {
            if file_read && name == "file_image" {
                return (
                    vec![json!({"file": data["file"], "mime_type": data["mime_type"]})],
                    Vec::new(),
                );
            }
            if mcp_tool
                && name == "mcp_image"
                && let Value::Array(images) = data["images"].take()
            {
                return (Vec::new(), images);
            }
        }
    }
    (Vec::new(), Vec::new())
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
    fn mark_answered(&self, scope: Option<TopicScope>) -> bool {
        let mut state = self.approvals.state.lock().unwrap();
        let Some(open) = state.open.get_mut(&self.id) else {
            return false;
        };
        if open.cancel.take().is_none() {
            return false;
        }
        let task_id = match open.source {
            RunSource::Task { id, .. } => Some(id),
            RunSource::Turn(_) => None,
        };
        if let Some(scope) = scope {
            let (tape, conversation, source) = (
                open.tape.clone(),
                open.conversation.clone(),
                open.source.clone(),
            );
            let auth_scope = self.approvals.auth_scope_for_channel(&conversation);
            // A finished task's pending action may still execute, but its topic grants have ended.
            if matches!(source, RunSource::Turn(_))
                || state
                    .active
                    .get(&tape)
                    .is_some_and(|active| active.source == source)
            {
                state.grant(&tape, &auth_scope, scope);
            }
        }
        if let Some(id) = task_id {
            state.notify_task_change(id);
        }
        true
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let ready = {
            let mut state = self.approvals.state.lock().unwrap();
            let removed = state.open.remove(&self.id);
            if let Some(RunSource::Task { id, .. }) = removed.as_ref().map(|open| &open.source) {
                state.notify_task_change(*id);
            }
            removed.and_then(|open| {
                state
                    .ready_batch(&open.tape)
                    .map(|flush| (open.tape, flush))
            })
        };
        if let Some((tape, flush)) = ready {
            self.approvals.spawn_flush(tape, flush);
        }
    }
}

pub(super) struct BlockingThreadGuard {
    state: Arc<Mutex<State>>,
    thread: String,
}

impl Drop for BlockingThreadGuard {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        if let Some(count) = state.blocking_threads.get_mut(&self.thread) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.blocking_threads.remove(&self.thread);
            }
        }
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
        if let (Some(owner_scope), Some(topics)) = (&self.owner_scope, &self.topics) {
            owner_scope.warm(topics).await;
        }
        if let Some(source @ RunSource::Task { .. }) = RunSource::from_run(run) {
            let channel = self.resolve_task_channel(run).await;
            self.register(run.tape.name(), &channel, thread(run), source);
        }
        Ok(())
    }

    async fn on_step_start(&self, run: &RunContext) -> Result<(), BoxError> {
        if let (Some(owner_scope), Some(topics)) = (&self.owner_scope, &self.topics) {
            owner_scope.warm(topics).await;
        }
        let Some(source) = RunSource::from_run(run) else {
            return Ok(());
        };
        if matches!(source, RunSource::Task { .. }) {
            let channel = self.resolve_task_channel(run).await;
            self.sync_task_conversation(run, &channel);
        }
        let updates = self
            .state
            .lock()
            .unwrap()
            .active
            .get_mut(run.tape.name())
            .filter(|active| active.source == source)
            .map(|active| std::mem::take(&mut active.updates))
            .unwrap_or_default();
        let active_channel = self.active_channel(run);
        for Delivery {
            target, mut update, ..
        } in updates
        {
            update.add_pending_count(self);
            update.meta.insert("run_id".into(), json!(run.run_id));
            let channel = if active_channel.is_empty() {
                target.conversation
            } else {
                active_channel.clone()
            };
            update.meta.insert("channel".into(), json!(channel));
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

#[cfg(test)]
mod tests {
    use cortana_core::InMemoryTapeStore;

    use super::*;

    fn turn(tape: &str, origin: &str) -> RunContext {
        RunContext {
            run_id: "run".into(),
            tape: Tape::new(tape, Arc::new(InMemoryTapeStore::default())),
            state: Arc::new(Map::from_iter([
                (TURN_STATE_KEY.into(), json!("turn")),
                (cortana_live::ORIGIN.into(), json!(origin)),
            ])),
            step: 1,
        }
    }

    #[test]
    fn topic_grants_use_tape_and_origin_and_clear_on_task_end_and_disconnect() {
        let approvals = PendingApprovals::default();
        let dir = crate::test_support::Temp::new();
        let interactive = turn("desktop~t2", "desktop");
        let other = turn("desktop~t3", "desktop");
        let command = "printf note; :";
        use crate::policy::shell::CommandLine;

        let line = CommandLine::parse(command);
        let grant = || TopicScope::Shell(ShellTopicScope::for_command(&dir.0, &line).unwrap());
        let registered = approvals.register_turn(interactive.tape.name(), "desktop", "turn");
        approvals.grant_topic_for_channel(&interactive, "desktop", grant());
        registered.finish(true);
        assert!(approvals.shell_allowed(
            &interactive,
            &dir.0,
            &CommandLine::parse(&format!("  {command}  "))
        ));
        assert!(!approvals.shell_allowed(
            &interactive,
            &dir.0,
            &CommandLine::parse("printf other; :")
        ));
        assert!(!approvals.shell_allowed(&other, &dir.0, &line));
        assert!(!PendingApprovals::default().shell_allowed(&interactive, &dir.0, &line));

        let mut task = turn("cortana:task:22", "desktop");
        Arc::make_mut(&mut task.state).insert(cortana_live::TASK_ID.into(), json!(22));
        let source = RunSource::from_run(&task).unwrap();
        approvals.register(task.tape.name(), "desktop", "desktop", source.clone());
        approvals.grant_topic_for_channel(&task, "desktop", grant());
        assert!(approvals.shell_allowed(&task, &dir.0, &line));
        approvals.unregister(task.tape.name(), &source, true);
        assert!(!approvals.shell_allowed(&task, &dir.0, &line));
        assert!(approvals.shell_allowed(&interactive, &dir.0, &line));
        approvals.cancel_conversation("desktop");
        assert!(!approvals.shell_allowed(&interactive, &dir.0, &line));
    }
}
