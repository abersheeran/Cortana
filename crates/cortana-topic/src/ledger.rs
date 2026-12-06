use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::Duration,
};

use cortana_core::{BoxError, EntryKind, Tape, TapeStore};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use crate::{
    ExternalMatch, OwnerBinding, PendingClarification, RouteDecision, RouteHow, RoutedMessage,
    TopicInfo, Topics, context, fallback_title, now,
};

const SNAPSHOT_INTERVAL: usize = 100;
const MAPPING_AGE: Duration = Duration::from_hours(24 * 30);

#[derive(Default, Deserialize, Serialize)]
struct State {
    topics: BTreeMap<u64, Record>,
    routed: HashMap<String, RouteRecord>,
    sent: HashMap<String, SentRecord>,
    tasks: HashMap<u64, TaskRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_telegram_id: Option<i64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    imported_sources: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clarification: Option<PendingClarification>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    dismissed: HashMap<String, u64>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Record {
    id: u64,
    tape: String,
    title: Option<String>,
    fallback_title: String,
    created_at: u64,
    last_at: u64,
    last_event: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_owner_channel: Option<String>,
    #[serde(default)]
    last_owner_at: u64,
}

impl Record {
    fn info(&self, now: u64, dormant_after: Duration) -> TopicInfo {
        TopicInfo {
            id: self.id,
            tape: self.tape.clone(),
            title: self.title.as_ref().unwrap_or(&self.fallback_title).clone(),
            has_generated_title: self.title.is_some(),
            created_at: self.created_at,
            last_at: self.last_at,
            dormant: u128::from(now.saturating_sub(self.last_at)) > dormant_after.as_millis(),
            last_channel: self.last_channel.clone(),
            last_owner_channel: self.last_owner_channel.clone(),
            last_owner_at: self.last_owner_at,
        }
    }

    fn touch(&mut self, at: u64, event: u64, channel: Option<&str>) {
        self.last_at = self.last_at.max(at);
        self.last_event = event;
        if let Some(channel) = channel {
            self.last_channel = Some(channel.to_owned());
        }
    }

    fn touch_owner(&mut self, at: u64, event: u64, channel: Option<&str>) {
        self.touch(at, event, channel);
        if let Some(channel) = channel
            && at >= self.last_owner_at
        {
            self.last_owner_at = at;
            self.last_owner_channel = Some(channel.to_owned());
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct RouteRecord {
    topic: u64,
    text: String,
    at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct SentRecord {
    #[serde(default)]
    topic: u64,
    at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger_message_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clarification_id: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct TaskRecord {
    topic: u64,
    trigger_message_id: Option<i64>,
    at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct ImportedTopic {
    tape: String,
    title: Option<String>,
    fallback_title: String,
    created_at: u64,
    last_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_owner_channel: Option<String>,
    #[serde(default)]
    last_owner_at: u64,
}

#[derive(Clone, Deserialize, Serialize)]
struct ImportedRoute {
    tape: String,
    channel: String,
    message_id: String,
    text: String,
    at: u64,
}

#[derive(Clone, Deserialize, Serialize)]
struct ImportedSent {
    tape: String,
    channel: String,
    message_id: i64,
    at: u64,
    trigger_message_id: Option<i64>,
}

#[derive(Clone, Deserialize, Serialize)]
struct ImportedTask {
    task_id: u64,
    tape: String,
    channel: String,
    trigger_message_id: Option<i64>,
    at: u64,
}

#[derive(Deserialize)]
#[serde(tag = "name", content = "data", rename_all = "snake_case")]
enum Event {
    TopicOpen {
        topic: u64,
        tape: String,
        at: u64,
        fallback_title: String,
        #[serde(default)]
        channel: Option<String>,
    },
    TopicTitle {
        topic: u64,
        title: String,
    },
    TopicRoute {
        topic: u64,
        message: String,
        at: u64,
        text: String,
        #[serde(default)]
        channel: Option<String>,
        #[serde(default)]
        how: Option<RouteHow>,
    },
    TopicSent {
        topic: u64,
        messages: Vec<i64>,
        at: u64,
        trigger_message_id: Option<i64>,
        #[serde(default)]
        channel: Option<String>,
    },
    TopicClarificationSent {
        clarification_id: String,
        messages: Vec<i64>,
        at: u64,
        #[serde(default)]
        channel: Option<String>,
    },
    TopicTask(TaskRecordWithId),
    TopicTouch {
        topic: u64,
        at: u64,
        #[serde(default)]
        channel: Option<String>,
    },
    OwnerBind {
        telegram_user_id: i64,
    },
    TopicLedgerImport {
        source: String,
        #[serde(default)]
        bind_telegram_id: Option<i64>,
        topics: Vec<ImportedTopic>,
        routed: Vec<ImportedRoute>,
        sent: Vec<ImportedSent>,
        tasks: Vec<ImportedTask>,
    },
    TopicClarificationOpen(PendingClarification),
    TopicClarificationClear {
        #[serde(default)]
        id: Option<String>,
    },
    TopicMessageDismiss {
        message_id: String,
        at: u64,
        #[serde(default)]
        channel: Option<String>,
    },
}

#[derive(Deserialize)]
struct TaskRecordWithId {
    task_id: u64,
    #[serde(flatten)]
    record: TaskRecord,
}

fn channel_key(channel: Option<&str>, message_id: &str) -> String {
    match channel {
        Some(channel) if !channel.is_empty() => format!("{channel}\0{message_id}"),
        _ => message_id.to_owned(),
    }
}

fn parse_key_id(key: &str) -> (&str, Option<&str>) {
    match key.split_once('\0') {
        Some((channel, id)) => (id, Some(channel)),
        None => (key, None),
    }
}

impl State {
    fn get_mut(&mut self, topic: u64) -> Result<&mut Record, BoxError> {
        self.topics.get_mut(&topic).ok_or_else(|| unknown(topic))
    }

    fn apply(&mut self, seq: u64, event: Event) -> Result<(), BoxError> {
        match event {
            Event::TopicOpen {
                topic,
                tape,
                at,
                fallback_title,
                channel,
            } => {
                self.topics.insert(
                    topic,
                    Record {
                        id: topic,
                        tape,
                        title: None,
                        fallback_title,
                        created_at: at,
                        last_at: at,
                        last_event: seq,
                        last_channel: channel,
                        last_owner_channel: None,
                        last_owner_at: 0,
                    },
                );
            }
            Event::TopicTitle { topic, title } => self.get_mut(topic)?.title = Some(title),
            Event::TopicRoute {
                topic,
                message,
                at,
                text,
                channel,
                how,
            } => {
                let record = self.get_mut(topic)?;
                if how == Some(RouteHow::Moved) {
                    record.touch(at, seq, channel.as_deref());
                } else {
                    record.touch_owner(at, seq, channel.as_deref());
                }
                let key = channel_key(channel.as_deref(), &message);
                self.routed.insert(
                    key,
                    RouteRecord {
                        topic,
                        at,
                        text,
                        channel,
                    },
                );
            }
            Event::TopicSent {
                topic,
                messages,
                at,
                trigger_message_id,
                channel,
            } => {
                for id in messages {
                    let key = channel_key(channel.as_deref(), &id.to_string());
                    self.sent.insert(
                        key,
                        SentRecord {
                            topic,
                            at,
                            trigger_message_id,
                            channel: channel.clone(),
                            clarification_id: None,
                        },
                    );
                }
            }
            Event::TopicClarificationSent {
                clarification_id,
                messages,
                at,
                channel,
            } => {
                for id in messages {
                    let key = channel_key(channel.as_deref(), &id.to_string());
                    self.sent.insert(
                        key,
                        SentRecord {
                            topic: 0,
                            at,
                            trigger_message_id: None,
                            channel: channel.clone(),
                            clarification_id: Some(clarification_id.clone()),
                        },
                    );
                }
            }
            Event::TopicTask(task) => {
                self.tasks.insert(task.task_id, task.record);
            }
            Event::TopicTouch { topic, at, channel } => {
                self.get_mut(topic)?.touch(at, seq, channel.as_deref());
            }
            Event::OwnerBind { telegram_user_id } => match self.owner_telegram_id {
                None => self.owner_telegram_id = Some(telegram_user_id),
                Some(bound) if bound == telegram_user_id => (),
                Some(bound) => {
                    return Err(format!(
                        "Shared ledger is already bound to Telegram user {bound}, cannot rebind to {telegram_user_id}"
                    )
                    .into());
                }
            },
            Event::TopicLedgerImport {
                source,
                bind_telegram_id,
                topics,
                routed,
                sent,
                tasks,
            } => {
                if let Some(uid) = bind_telegram_id {
                    match self.owner_telegram_id {
                        None => self.owner_telegram_id = Some(uid),
                        Some(bound) if bound == uid => (),
                        Some(bound) => {
                            return Err(format!(
                                "Shared ledger is already bound to Telegram user {bound}, refusing import for {uid}"
                            )
                            .into());
                        }
                    }
                }
                if self.imported_sources.contains(&source) {
                    return Ok(());
                }
                let mut tape_to_id: HashMap<String, u64> = self
                    .topics
                    .values()
                    .map(|record| (record.tape.clone(), record.id))
                    .collect();
                for item in topics {
                    if let Some(&existing_id) = tape_to_id.get(&item.tape) {
                        if let Some(record) = self.topics.get_mut(&existing_id) {
                            if record.title.is_none() && item.title.is_some() {
                                record.title = item.title;
                            }
                            record.created_at = record.created_at.min(item.created_at);
                            if item.last_at > record.last_at {
                                record.last_at = item.last_at;
                                record.last_event = seq;
                                if item.last_channel.is_some() {
                                    record.last_channel = item.last_channel;
                                }
                            }
                            if item.last_owner_at > record.last_owner_at
                                && item.last_owner_channel.is_some()
                            {
                                record.last_owner_at = item.last_owner_at;
                                record.last_owner_channel = item.last_owner_channel;
                            }
                        }
                    } else {
                        let next_id = self
                            .topics
                            .last_key_value()
                            .map_or(0, |(id, _)| *id)
                            .checked_add(1)
                            .ok_or("Topic IDs exhausted")?;
                        tape_to_id.insert(item.tape.clone(), next_id);
                        self.topics.insert(
                            next_id,
                            Record {
                                id: next_id,
                                tape: item.tape,
                                title: item.title,
                                fallback_title: item.fallback_title,
                                created_at: item.created_at,
                                last_at: item.last_at,
                                last_event: seq,
                                last_channel: item.last_channel,
                                last_owner_channel: item.last_owner_channel,
                                last_owner_at: item.last_owner_at,
                            },
                        );
                    }
                }
                for route in routed {
                    let Some(&topic_id) = tape_to_id.get(&route.tape) else {
                        continue;
                    };
                    let key = channel_key(Some(&route.channel), &route.message_id);
                    let replace = self
                        .routed
                        .get(&key)
                        .is_none_or(|existing| route.at > existing.at);
                    if replace {
                        self.routed.insert(
                            key,
                            RouteRecord {
                                topic: topic_id,
                                text: route.text,
                                at: route.at,
                                channel: Some(route.channel),
                            },
                        );
                    }
                }
                for item in sent {
                    let Some(&topic_id) = tape_to_id.get(&item.tape) else {
                        continue;
                    };
                    let key = channel_key(Some(&item.channel), &item.message_id.to_string());
                    let replace = self
                        .sent
                        .get(&key)
                        .is_none_or(|existing| item.at > existing.at);
                    if replace {
                        self.sent.insert(
                            key,
                            SentRecord {
                                topic: topic_id,
                                at: item.at,
                                trigger_message_id: item.trigger_message_id,
                                channel: Some(item.channel),
                                clarification_id: None,
                            },
                        );
                    }
                }
                for task in tasks {
                    let Some(&topic_id) = tape_to_id.get(&task.tape) else {
                        continue;
                    };
                    let replace = self
                        .tasks
                        .get(&task.task_id)
                        .is_none_or(|existing| task.at > existing.at);
                    if replace {
                        self.tasks.insert(
                            task.task_id,
                            TaskRecord {
                                topic: topic_id,
                                trigger_message_id: task.trigger_message_id,
                                at: task.at,
                                channel: Some(task.channel),
                            },
                        );
                    }
                }
                self.imported_sources.insert(source);
            }
            Event::TopicClarificationOpen(pending) => {
                self.clarification = Some(pending);
            }
            Event::TopicClarificationClear { id } => {
                if id.is_none()
                    || self
                        .clarification
                        .as_ref()
                        .is_some_and(|pending| Some(pending.id.as_str()) == id.as_deref())
                {
                    self.clarification = None;
                }
            }
            Event::TopicMessageDismiss {
                message_id,
                at,
                channel,
            } => {
                let key = channel_key(channel.as_deref(), &message_id);
                self.dismissed
                    .entry(key)
                    .and_modify(|existing| *existing = (*existing).max(at))
                    .or_insert(at);
            }
        }
        Ok(())
    }

    fn prune(&mut self) {
        let cutoff = now().saturating_sub(MAPPING_AGE.as_millis() as u64);
        self.routed.retain(|_, route| route.at >= cutoff);
        self.sent.retain(|_, sent| sent.at >= cutoff);
        self.tasks.retain(|_, task| task.at >= cutoff);
        self.dismissed.retain(|_, at| *at >= cutoff);
    }

    fn lookup_dismissed(&self, space: &str, channel: &str, message_id: &str) -> bool {
        let namespaced = channel_key(Some(channel), message_id);
        self.dismissed.contains_key(&namespaced)
            || (channel == space && self.dismissed.contains_key(message_id))
    }

    fn lookup_routed(&self, space: &str, channel: &str, message_id: &str) -> Option<&RouteRecord> {
        let namespaced = channel_key(Some(channel), message_id);
        if let Some(route) = self.routed.get(&namespaced) {
            return Some(route);
        }
        if channel == space
            && let Some(route) = self.routed.get(message_id)
            && route.channel.as_deref().is_none_or(|ch| ch == channel)
        {
            return Some(route);
        }
        None
    }

    fn lookup_sent(&self, space: &str, channel: &str, msg_id: i64) -> Option<&SentRecord> {
        let raw = msg_id.to_string();
        let namespaced = channel_key(Some(channel), &raw);
        if let Some(sent) = self.sent.get(&namespaced) {
            return Some(sent);
        }
        if channel == space
            && let Some(sent) = self.sent.get(&raw)
            && sent.channel.as_deref().is_none_or(|ch| ch == channel)
        {
            return Some(sent);
        }
        None
    }

    fn latest_owner_message(&self, topic: u64, space: &str, channel: &str) -> Option<i64> {
        self.routed
            .iter()
            .filter(|(_, route)| route.topic == topic)
            .filter_map(|(key, route)| {
                let (raw_id, key_channel) = parse_key_id(key);
                let effective = route.channel.as_deref().or(key_channel).unwrap_or(space);
                (effective == channel)
                    .then(|| raw_id.parse().ok())
                    .flatten()
            })
            .max()
    }
}

fn unknown(topic: u64) -> BoxError {
    format!("Unknown topic {topic}").into()
}

pub(super) struct Ledger {
    _guard: OwnedMutexGuard<()>,
    space: String,
    tape: Tape,
    state: State,
    since_snapshot: usize,
    dormant_after: Duration,
}

impl Ledger {
    fn replay(&mut self, id: u64, name: &str, data: Value) -> Result<(), BoxError> {
        if matches!(
            name,
            "topic_open"
                | "topic_title"
                | "topic_route"
                | "topic_sent"
                | "topic_clarification_sent"
                | "topic_task"
                | "topic_touch"
                | "owner_bind"
                | "topic_ledger_import"
                | "topic_clarification_open"
                | "topic_clarification_clear"
                | "topic_message_dismiss"
        ) {
            let event = serde_json::from_value(json!({"name": name, "data": data}))?;
            self.state.apply(id, event)?;
        }
        self.since_snapshot += 1;
        Ok(())
    }

    async fn append(&mut self, name: &str, data: Value) -> Result<(), BoxError> {
        let entry = self.tape.event(name, data.clone()).await?;
        self.replay(entry.id, name, data)?;
        if self.since_snapshot >= SNAPSHOT_INTERVAL {
            self.state.prune();
            // The event is already durable. Retry a failed checkpoint after the next event.
            let checkpoint = self
                .tape
                .handoff("topics", serde_json::to_value(&self.state)?)
                .await;
            match checkpoint {
                Ok(_) => self.since_snapshot = 0,
                Err(error) => tracing::warn!(%error, "Could not checkpoint topic ledger"),
            }
        }
        Ok(())
    }

    pub(super) fn get(&self, id: u64) -> Option<TopicInfo> {
        self.state
            .topics
            .get(&id)
            .map(|topic| topic.info(now(), self.dormant_after))
    }

    fn require(&self, id: u64) -> Result<TopicInfo, BoxError> {
        self.get(id).ok_or_else(|| unknown(id))
    }

    pub(super) fn list(&self, include_dormant: bool) -> Vec<TopicInfo> {
        let now = now();
        let mut records: Vec<_> = self.state.topics.values().collect();
        records
            .sort_unstable_by_key(|record| std::cmp::Reverse((record.last_at, record.last_event)));
        records
            .into_iter()
            .map(|record| record.info(now, self.dormant_after))
            .filter(|topic| include_dormant || !topic.dormant)
            .collect()
    }

    async fn open(
        &mut self,
        topic: u64,
        tape: &str,
        at: u64,
        text: &str,
        channel: Option<&str>,
    ) -> Result<(), BoxError> {
        let mut data = json!({
            "topic": topic, "tape": tape, "at": at, "fallback_title": fallback_title(text),
        });
        if let Some(channel) = channel {
            data["channel"] = json!(channel);
        }
        self.append("topic_open", data).await
    }

    async fn allocate_tape(&self, store: &dyn TapeStore) -> Result<(u64, String), BoxError> {
        let base = self.space.as_str();
        let topic = self
            .state
            .topics
            .last_key_value()
            .map_or(0, |(id, _)| *id)
            .checked_add(1)
            .ok_or("Topic IDs exhausted")?;
        let mut suffix = topic;
        loop {
            let candidate = if topic == 1
                && suffix == 1
                && !self.state.topics.values().any(|record| record.tape == base)
            {
                base.to_owned()
            } else {
                format!("{base}~t{suffix}")
            };
            let in_ledger = self
                .state
                .topics
                .values()
                .any(|record| record.tape == candidate);
            if !in_ledger && store.read(&candidate).await?.is_empty() {
                return Ok((topic, candidate));
            }
            suffix = suffix.checked_add(1).ok_or("Topic IDs exhausted")?;
        }
    }

    pub(super) async fn route(
        &mut self,
        store: &dyn TapeStore,
        write: RouteWrite<'_>,
    ) -> Result<RouteDecision, BoxError> {
        let RouteWrite {
            channel,
            topic,
            message,
            text,
            how,
            uncertain,
        } = write;
        let at = now();
        let is_new = topic.is_none();
        let topic = match topic {
            Some(topic) => {
                self.require(topic)?;
                topic
            }
            None => {
                let (topic, tape) = self.allocate_tape(store).await?;
                self.open(topic, &tape, at, text, Some(channel)).await?;
                topic
            }
        };
        self.append(
            "topic_route",
            json!({
                "topic": topic,
                "message": message,
                "how": how,
                "at": at,
                "text": text,
                "channel": channel,
            }),
        )
        .await?;
        let info = self.require(topic)?;
        Ok(RouteDecision {
            topic_id: topic,
            tape: info.tape,
            title: info.title,
            is_new,
            how,
            uncertain,
        })
    }
}

pub(super) struct RouteWrite<'a> {
    pub channel: &'a str,
    pub topic: Option<u64>,
    pub message: &'a str,
    pub text: &'a str,
    pub how: RouteHow,
    pub uncertain: bool,
}

impl Topics {
    async fn read_state_readonly(&self, space: &str) -> Result<State, BoxError> {
        let tape = self.tape(&format!("{space}~topics"));
        let mut entries = tape.entries().await?;
        let mut state = State::default();
        if let Some(index) = entries.iter().rposition(
            |entry| matches!(&entry.kind, EntryKind::Anchor { name, .. } if name == "topics"),
        ) {
            if let EntryKind::Anchor { state: value, .. } = &mut entries[index].kind {
                state = serde_json::from_value(value.take())?;
            }
            entries.drain(..=index);
        }
        for entry in entries {
            if let EntryKind::Event { name, data } = entry.kind
                && matches!(
                    name.as_str(),
                    "topic_open"
                        | "topic_title"
                        | "topic_route"
                        | "topic_sent"
                        | "topic_clarification_sent"
                        | "topic_task"
                        | "topic_touch"
                        | "owner_bind"
                        | "topic_ledger_import"
                        | "topic_clarification_open"
                        | "topic_clarification_clear"
                        | "topic_message_dismiss"
                )
            {
                let event = serde_json::from_value(json!({"name": name, "data": data}))?;
                state.apply(entry.id, event)?;
            }
        }
        state.prune();
        Ok(state)
    }

    pub(super) async fn ledger(&self, conversation: &str) -> Result<Ledger, BoxError> {
        let locks = self.locks(conversation);
        let guard = locks.ledger.clone().lock_owned().await;
        let tape = self.tape(&format!("{conversation}~topics"));
        let mut entries = tape.entries().await?;
        let mut state = State::default();
        if let Some(index) = entries.iter().rposition(
            |entry| matches!(&entry.kind, EntryKind::Anchor { name, .. } if name == "topics"),
        ) {
            if let EntryKind::Anchor { state: value, .. } = &mut entries[index].kind {
                state = serde_json::from_value(value.take())?;
            }
            entries.drain(..=index);
        }
        let mut ledger = Ledger {
            _guard: guard,
            space: conversation.to_owned(),
            tape,
            state,
            since_snapshot: 0,
            dormant_after: self.0.config.dormant_after,
        };
        for entry in entries {
            if let EntryKind::Event { name, data } = entry.kind {
                ledger.replay(entry.id, &name, data)?;
            }
        }
        ledger.state.prune();
        if ledger.state.topics.is_empty()
            && ledger.state.imported_sources.is_empty()
            && ledger.state.owner_telegram_id.is_none()
        {
            let entries = self.tape(conversation).entries().await?;
            if let Some(last) = entries.last() {
                let (_, current) = context::current_topic(&entries);
                let title = current
                    .iter()
                    .filter_map(context::dialogue)
                    .find_map(|(role, text)| (role == "Owner").then_some(text))
                    .unwrap_or_default();
                ledger
                    .open(1, conversation, last.at, title, Some(conversation))
                    .await?;
            }
        }
        Ok(ledger)
    }

    /// Inspect the persisted owner Telegram user ID bound to a shared ledger, if any.
    pub async fn owner_binding(&self, space: &str) -> Result<Option<i64>, BoxError> {
        Ok(self.ledger(space).await?.state.owner_telegram_id)
    }

    /// Check or atomically claim the single owner Telegram user ID bound to a shared ledger.
    ///
    /// Once bound to a Telegram user ID, a different user ID returns [`OwnerBinding::Conflict`]
    /// and never overwrites the binding.
    pub async fn ensure_owner_binding(
        &self,
        space: &str,
        telegram_user_id: i64,
    ) -> Result<OwnerBinding, BoxError> {
        let mut ledger = self.ledger(space).await?;
        match ledger.state.owner_telegram_id {
            None => {
                ledger
                    .append("owner_bind", json!({"telegram_user_id": telegram_user_id}))
                    .await?;
                Ok(OwnerBinding::Matched(telegram_user_id))
            }
            Some(bound) if bound == telegram_user_id => Ok(OwnerBinding::Matched(bound)),
            Some(bound) => Ok(OwnerBinding::Conflict { bound }),
        }
    }

    /// Atomically and idempotently import a legacy per-channel ledger into a shared ledger.
    ///
    /// Legacy `{source}~topics` and all user conversation tapes are read strictly read-only and
    /// never mutated. The entire import for `source` is persisted in a single atomic ledger event.
    /// Returns `Ok(true)` if an import event was written, or `Ok(false)` if `source` was already
    /// imported.
    pub async fn import_legacy_ledger(
        &self,
        space: &str,
        source: &str,
        bind_telegram_id: Option<i64>,
    ) -> Result<bool, BoxError> {
        if space == source {
            return Ok(false);
        }
        let mut ledger = self.ledger(space).await?;
        if let Some(uid) = bind_telegram_id
            && let Some(bound) = ledger.state.owner_telegram_id
            && bound != uid
        {
            return Err(format!(
                "Shared ledger is already bound to Telegram user {bound}, refusing import for {uid}"
            )
            .into());
        }
        if ledger.state.imported_sources.contains(source) {
            return Ok(false);
        }

        let mut legacy = self.read_state_readonly(source).await?;
        if legacy.topics.is_empty() {
            let entries = self.tape(source).entries().await?;
            if let Some(last) = entries.last() {
                let (_, current) = context::current_topic(&entries);
                let title = current
                    .iter()
                    .filter_map(context::dialogue)
                    .find_map(|(role, text)| (role == "Owner").then_some(text))
                    .unwrap_or_default();
                let first_at = entries.first().map_or(last.at, |entry| entry.at);
                legacy.topics.insert(
                    1,
                    Record {
                        id: 1,
                        tape: source.to_owned(),
                        title: None,
                        fallback_title: fallback_title(title),
                        created_at: first_at,
                        last_at: last.at,
                        last_event: last.id,
                        last_channel: Some(source.to_owned()),
                        last_owner_channel: Some(source.to_owned()),
                        last_owner_at: last.at,
                    },
                );
            }
        }

        let mut id_to_tape: HashMap<u64, String> = HashMap::with_capacity(legacy.topics.len());
        let mut topics = Vec::with_capacity(legacy.topics.len());
        for record in legacy.topics.into_values() {
            id_to_tape.insert(record.id, record.tape.clone());
            let last_channel = record.last_channel.or_else(|| Some(source.to_owned()));
            let last_owner_channel = record
                .last_owner_channel
                .or_else(|| Some(source.to_owned()));
            let last_owner_at = if record.last_owner_at > 0 {
                record.last_owner_at
            } else {
                record.last_at
            };
            topics.push(ImportedTopic {
                tape: record.tape,
                title: record.title,
                fallback_title: record.fallback_title,
                created_at: record.created_at,
                last_at: record.last_at,
                last_channel,
                last_owner_channel,
                last_owner_at,
            });
        }

        let mut routed = Vec::new();
        for (key, route) in legacy.routed {
            let Some(tape) = id_to_tape.get(&route.topic) else {
                continue;
            };
            let (raw_id, key_channel) = parse_key_id(&key);
            let channel = route
                .channel
                .or_else(|| key_channel.map(str::to_owned))
                .unwrap_or_else(|| source.to_owned());
            routed.push(ImportedRoute {
                tape: tape.clone(),
                channel,
                message_id: raw_id.to_owned(),
                text: route.text,
                at: route.at,
            });
        }
        routed
            .sort_unstable_by(|a, b| (&a.channel, &a.message_id).cmp(&(&b.channel, &b.message_id)));

        let mut sent = Vec::new();
        for (key, item) in legacy.sent {
            if item.clarification_id.is_some() {
                continue;
            }
            let Some(tape) = id_to_tape.get(&item.topic) else {
                continue;
            };
            let (raw_id, key_channel) = parse_key_id(&key);
            let Ok(message_id) = raw_id.parse::<i64>() else {
                continue;
            };
            let channel = item
                .channel
                .or_else(|| key_channel.map(str::to_owned))
                .unwrap_or_else(|| source.to_owned());
            sent.push(ImportedSent {
                tape: tape.clone(),
                channel,
                message_id,
                at: item.at,
                trigger_message_id: item.trigger_message_id,
            });
        }
        sent.sort_unstable_by(|a, b| (&a.channel, a.message_id).cmp(&(&b.channel, b.message_id)));

        let mut tasks = Vec::new();
        for (task_id, task) in legacy.tasks {
            let Some(tape) = id_to_tape.get(&task.topic) else {
                continue;
            };
            tasks.push(ImportedTask {
                task_id,
                tape: tape.clone(),
                channel: task.channel.unwrap_or_else(|| source.to_owned()),
                trigger_message_id: task.trigger_message_id,
                at: task.at,
            });
        }
        tasks.sort_unstable_by_key(|task| task.task_id);

        ledger
            .append(
                "topic_ledger_import",
                json!({
                    "source": source,
                    "bind_telegram_id": bind_telegram_id,
                    "topics": topics,
                    "routed": routed,
                    "sent": sent,
                    "tasks": tasks,
                }),
            )
            .await?;
        Ok(true)
    }

    /// List topics, most recently active first.
    pub async fn list(
        &self,
        conversation: &str,
        include_dormant: bool,
    ) -> Result<Vec<TopicInfo>, BoxError> {
        Ok(self.ledger(conversation).await?.list(include_dormant))
    }

    /// Find a topic by its space-local ID.
    pub async fn get(
        &self,
        conversation: &str,
        topic_id: u64,
    ) -> Result<Option<TopicInfo>, BoxError> {
        Ok(self.ledger(conversation).await?.get(topic_id))
    }

    /// Find a topic by its tape name within the conversation or shared space.
    pub async fn find_by_tape(
        &self,
        conversation: &str,
        tape: &str,
    ) -> Result<Option<TopicInfo>, BoxError> {
        let ledger = self.ledger(conversation).await?;
        Ok(ledger
            .state
            .topics
            .values()
            .find(|record| record.tape == tape)
            .map(|record| record.info(now(), ledger.dormant_after)))
    }

    /// Find a topic by its tape name without creating or adopting a ledger.
    pub async fn find_by_tape_readonly(
        &self,
        conversation: &str,
        tape: &str,
    ) -> Result<Option<TopicInfo>, BoxError> {
        let state = self.read_state_readonly(conversation).await?;
        Ok(state
            .topics
            .values()
            .find(|record| record.tape == tape)
            .map(|record| record.info(now(), self.0.config.dormant_after)))
    }

    /// Report whether `space` has imported legacy metadata or owns any tape belonging to `source`,
    /// without mutating either ledger.
    pub async fn has_imported_source(&self, space: &str, source: &str) -> Result<bool, BoxError> {
        let state = self.read_state_readonly(space).await?;
        if state.imported_sources.contains(source) {
            return Ok(true);
        }
        let prefix = format!("{source}~");
        Ok(state
            .topics
            .values()
            .any(|record| record.tape == source || record.tape.starts_with(&prefix)))
    }

    /// Resolve a Telegram message ID from received and sent messages in a single-channel ledger.
    pub async fn lookup_external_message(
        &self,
        conversation: &str,
        msg_id: i64,
    ) -> Result<Option<u64>, BoxError> {
        match self
            .lookup_external_message_in(conversation, conversation, msg_id)
            .await?
        {
            Some(ExternalMatch::Topic(id)) => Ok(Some(id)),
            _ => Ok(None),
        }
    }

    /// Resolve a Telegram message ID scoped to a physical `channel` inside `space`.
    pub async fn lookup_external_message_in(
        &self,
        space: &str,
        channel: &str,
        msg_id: i64,
    ) -> Result<Option<ExternalMatch>, BoxError> {
        let ledger = self.ledger(space).await?;
        if let Some(route) = ledger
            .state
            .lookup_routed(&ledger.space, channel, &msg_id.to_string())
        {
            return Ok(Some(ExternalMatch::Topic(route.topic)));
        }
        if let Some(sent) = ledger.state.lookup_sent(&ledger.space, channel, msg_id) {
            if let Some(id) = &sent.clarification_id {
                return Ok(Some(ExternalMatch::Clarification(id.clone())));
            }
            if sent.topic > 0 {
                return Ok(Some(ExternalMatch::Topic(sent.topic)));
            }
        }
        Ok(None)
    }

    /// Recover the original text and current topic for an incoming message.
    pub async fn lookup_routed_message(
        &self,
        conversation: &str,
        message_id: &str,
    ) -> Result<Option<RoutedMessage>, BoxError> {
        self.lookup_routed_message_in(conversation, conversation, message_id)
            .await
    }

    /// Recover the original text and current topic for an incoming message scoped to `channel`.
    pub async fn lookup_routed_message_in(
        &self,
        space: &str,
        channel: &str,
        message_id: &str,
    ) -> Result<Option<RoutedMessage>, BoxError> {
        let ledger = self.ledger(space).await?;
        Ok(ledger
            .state
            .lookup_routed(&ledger.space, channel, message_id)
            .map(|route| RoutedMessage {
                topic_id: route.topic,
                text: route.text.clone(),
            }))
    }

    /// Resolve a sent reply to the owner message that prompted it, if known.
    pub async fn lookup_reply_trigger(
        &self,
        conversation: &str,
        msg_id: i64,
    ) -> Result<Option<i64>, BoxError> {
        self.lookup_reply_trigger_in(conversation, conversation, msg_id)
            .await
    }

    /// Resolve a sent reply scoped to `channel` to the owner message that prompted it.
    pub async fn lookup_reply_trigger_in(
        &self,
        space: &str,
        channel: &str,
        msg_id: i64,
    ) -> Result<Option<i64>, BoxError> {
        let ledger = self.ledger(space).await?;
        Ok(ledger
            .state
            .lookup_sent(&ledger.space, channel, msg_id)
            .and_then(|sent| {
                sent.trigger_message_id.or_else(|| {
                    (sent.topic > 0)
                        .then(|| {
                            ledger
                                .state
                                .latest_owner_message(sent.topic, &ledger.space, channel)
                        })
                        .flatten()
                })
            }))
    }

    /// Record all Telegram message IDs returned by a send.
    pub async fn record_sent_messages(
        &self,
        conversation: &str,
        topic_id: u64,
        msg_ids: &[i64],
    ) -> Result<(), BoxError> {
        self.record_reply(conversation, topic_id, msg_ids, None)
            .await
    }

    /// Record the sent message IDs and optional owner message that prompted them.
    pub async fn record_reply(
        &self,
        conversation: &str,
        topic_id: u64,
        msg_ids: &[i64],
        trigger_message_id: Option<i64>,
    ) -> Result<(), BoxError> {
        self.record_reply_in(
            conversation,
            conversation,
            topic_id,
            msg_ids,
            trigger_message_id,
        )
        .await
    }

    /// Record sent Telegram message IDs scoped to `channel` inside `space`.
    pub async fn record_reply_in(
        &self,
        space: &str,
        channel: &str,
        topic_id: u64,
        msg_ids: &[i64],
        trigger_message_id: Option<i64>,
    ) -> Result<(), BoxError> {
        if msg_ids.is_empty() {
            return Ok(());
        }
        let mut ledger = self.ledger(space).await?;
        ledger.require(topic_id)?;
        ledger
            .append(
                "topic_sent",
                json!({
                    "topic": topic_id,
                    "messages": msg_ids,
                    "at": now(),
                    "trigger_message_id": trigger_message_id,
                    "channel": channel,
                }),
            )
            .await
    }

    /// Record sent Telegram message IDs for a pending clarification prompt.
    pub async fn record_clarification_sent(
        &self,
        space: &str,
        channel: &str,
        clarification_id: &str,
        msg_ids: &[i64],
    ) -> Result<(), BoxError> {
        if msg_ids.is_empty() {
            return Ok(());
        }
        let mut ledger = self.ledger(space).await?;
        ledger
            .append(
                "topic_clarification_sent",
                json!({
                    "clarification_id": clarification_id,
                    "messages": msg_ids,
                    "at": now(),
                    "channel": channel,
                }),
            )
            .await
    }

    /// Record a move of an incoming message to an existing topic.
    pub async fn record_move(
        &self,
        conversation: &str,
        message_id: &str,
        target_topic_id: u64,
        text: &str,
    ) -> Result<TopicInfo, BoxError> {
        self.move_message(conversation, message_id, Some(target_topic_id), text)
            .await
    }

    /// Open a topic and record a move of an incoming message to it.
    pub async fn move_to_new(
        &self,
        conversation: &str,
        message_id: &str,
        text: &str,
    ) -> Result<TopicInfo, BoxError> {
        self.move_message(conversation, message_id, None, text)
            .await
    }

    async fn move_message(
        &self,
        conversation: &str,
        message_id: &str,
        topic: Option<u64>,
        text: &str,
    ) -> Result<TopicInfo, BoxError> {
        let mut ledger = self.ledger(conversation).await?;
        let decision = ledger
            .route(
                &*self.0.store,
                RouteWrite {
                    channel: conversation,
                    topic,
                    message: message_id,
                    text,
                    how: RouteHow::Moved,
                    uncertain: false,
                },
            )
            .await?;
        ledger.require(decision.topic_id)
    }

    /// Record an owner message on an existing topic (such as a follow-up or resolved clarification).
    pub async fn record_owner_message(
        &self,
        space: &str,
        channel: &str,
        topic_id: u64,
        message_id: &str,
        text: &str,
    ) -> Result<TopicInfo, BoxError> {
        let mut ledger = self.ledger(space).await?;
        let decision = ledger
            .route(
                &*self.0.store,
                RouteWrite {
                    channel,
                    topic: Some(topic_id),
                    message: message_id,
                    text,
                    how: RouteHow::Auto,
                    uncertain: false,
                },
            )
            .await?;
        ledger.require(decision.topic_id)
    }

    /// Record an additional routed message ID (such as the original ambiguous message that opened
    /// a clarification) for deduplication and quote lookup without changing `last_owner_channel`.
    pub async fn record_routed_message(
        &self,
        space: &str,
        channel: &str,
        topic_id: u64,
        message_id: &str,
        text: &str,
        at: u64,
    ) -> Result<(), BoxError> {
        let mut ledger = self.ledger(space).await?;
        ledger.require(topic_id)?;
        if ledger
            .state
            .lookup_routed(&ledger.space, channel, message_id)
            .is_some()
        {
            return Ok(());
        }
        ledger
            .append(
                "topic_route",
                json!({
                    "topic": topic_id,
                    "message": message_id,
                    "how": RouteHow::Moved,
                    "uncertain": false,
                    "at": at,
                    "text": crate::prefix(text, 200),
                    "channel": channel,
                }),
            )
            .await
    }

    /// Associate a scheduled task with its topic and optional Telegram trigger.
    pub async fn record_task(
        &self,
        conversation: &str,
        topic_id: u64,
        task_id: u64,
        trigger_msg_id: Option<i64>,
    ) -> Result<(), BoxError> {
        self.record_task_in(
            conversation,
            conversation,
            topic_id,
            task_id,
            trigger_msg_id,
        )
        .await
    }

    /// Associate a scheduled task with its topic, channel, and optional Telegram trigger.
    pub async fn record_task_in(
        &self,
        space: &str,
        channel: &str,
        topic_id: u64,
        task_id: u64,
        trigger_msg_id: Option<i64>,
    ) -> Result<(), BoxError> {
        let mut ledger = self.ledger(space).await?;
        ledger.require(topic_id)?;
        ledger
            .append(
                "topic_task",
                json!({
                    "topic": topic_id,
                    "task_id": task_id,
                    "trigger_message_id": trigger_msg_id,
                    "at": now(),
                    "channel": channel,
                }),
            )
            .await
    }

    /// Find the task's original trigger or the topic's most recent Telegram owner message.
    pub async fn lookup_task_trigger(
        &self,
        conversation: &str,
        task_id: u64,
        fallback_topic_id: u64,
    ) -> Result<Option<i64>, BoxError> {
        self.lookup_task_trigger_in(conversation, conversation, task_id, fallback_topic_id)
            .await
    }

    /// Find the task's Telegram trigger message scoped to `channel`.
    pub async fn lookup_task_trigger_in(
        &self,
        space: &str,
        channel: &str,
        task_id: u64,
        fallback_topic_id: u64,
    ) -> Result<Option<i64>, BoxError> {
        let ledger = self.ledger(space).await?;
        Ok(ledger
            .state
            .tasks
            .get(&task_id)
            .filter(|task| task.channel.as_deref().unwrap_or(&ledger.space) == channel)
            .and_then(|task| task.trigger_message_id)
            .or_else(|| {
                ledger
                    .state
                    .latest_owner_message(fallback_topic_id, &ledger.space, channel)
            }))
    }

    /// Record fresh activity on an existing topic without changing `last_owner_channel`.
    pub async fn touch(&self, conversation: &str, topic_id: u64) -> Result<(), BoxError> {
        self.touch_in(conversation, None, topic_id).await
    }

    /// Record fresh activity on an existing topic with an optional channel label.
    pub async fn touch_in(
        &self,
        space: &str,
        channel: Option<&str>,
        topic_id: u64,
    ) -> Result<(), BoxError> {
        let mut ledger = self.ledger(space).await?;
        ledger.require(topic_id)?;
        let mut data = json!({"topic": topic_id, "at": now()});
        if let Some(channel) = channel {
            data["channel"] = json!(channel);
        }
        ledger.append("topic_touch", data).await
    }

    /// Read the currently persisted pending clarification for `space`, if any.
    pub async fn pending_clarification(
        &self,
        space: &str,
    ) -> Result<Option<PendingClarification>, BoxError> {
        Ok(self.ledger(space).await?.state.clarification.clone())
    }

    /// Persist a pending clarification awaiting the owner's answer.
    pub async fn set_clarification(
        &self,
        space: &str,
        pending: PendingClarification,
    ) -> Result<(), BoxError> {
        let mut ledger = self.ledger(space).await?;
        ledger
            .append("topic_clarification_open", serde_json::to_value(pending)?)
            .await
    }

    /// Clear the persisted pending clarification (matching `id` if provided).
    ///
    /// Returns `Ok(true)` only when an existing pending clarification matched and was cleared,
    /// and `Ok(false)` when no matching pending clarification existed.
    pub async fn clear_clarification(
        &self,
        space: &str,
        id: Option<&str>,
    ) -> Result<bool, BoxError> {
        let mut ledger = self.ledger(space).await?;
        let matches = match (&ledger.state.clarification, id) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some(pending), Some(expected)) => pending.id == expected,
        };
        if !matches {
            return Ok(false);
        }
        ledger
            .append("topic_clarification_clear", json!({"id": id}))
            .await?;
        Ok(true)
    }

    /// Record a message ID as dismissed/cancelled for idempotent deduplication without
    /// associating it with any topic.
    pub async fn record_dismissed_message(
        &self,
        space: &str,
        channel: &str,
        message_id: &str,
        at: u64,
    ) -> Result<(), BoxError> {
        let mut ledger = self.ledger(space).await?;
        if ledger
            .state
            .lookup_routed(&ledger.space, channel, message_id)
            .is_some()
            || ledger
                .state
                .lookup_dismissed(&ledger.space, channel, message_id)
        {
            return Ok(());
        }
        ledger
            .append(
                "topic_message_dismiss",
                json!({
                    "message_id": message_id,
                    "channel": channel,
                    "at": at,
                }),
            )
            .await
    }

    /// Return `true` if `message_id` from `channel` has already been routed or dismissed in `space`.
    pub async fn is_message_handled_in(
        &self,
        space: &str,
        channel: &str,
        message_id: &str,
    ) -> Result<bool, BoxError> {
        let ledger = self.ledger(space).await?;
        Ok(ledger
            .state
            .lookup_routed(&ledger.space, channel, message_id)
            .is_some()
            || ledger
                .state
                .lookup_dismissed(&ledger.space, channel, message_id)
            || ledger.state.clarification.as_ref().is_some_and(|pending| {
                pending.asked_channel == channel && pending.original_message_id == message_id
            }))
    }

    /// List every topic tape, including dormant topics.
    pub async fn all_topic_tapes(
        &self,
        conversation: &str,
    ) -> Result<Vec<(u64, String)>, BoxError> {
        let ledger = self.ledger(conversation).await?;
        Ok(ledger
            .state
            .topics
            .values()
            .map(|record| (record.id, record.tape.clone()))
            .collect())
    }

    pub(super) async fn save_title(
        &self,
        conversation: &str,
        topic_id: u64,
        title: &str,
    ) -> Result<Option<String>, BoxError> {
        let mut ledger = self.ledger(conversation).await?;
        if ledger.require(topic_id)?.has_generated_title {
            return Ok(None);
        }
        ledger
            .append("topic_title", json!({"topic": topic_id, "title": title}))
            .await?;
        Ok(Some(title.to_owned()))
    }
}
