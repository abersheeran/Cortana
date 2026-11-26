use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use cortana_core::{BoxError, EntryKind, Tape};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use crate::{
    RouteDecision, RouteHow, RoutedMessage, TopicInfo, Topics, context, fallback_title, now,
};

const SNAPSHOT_INTERVAL: usize = 100;
const MAPPING_AGE: Duration = Duration::from_hours(24 * 30);

#[derive(Default, Deserialize, Serialize)]
struct State {
    topics: BTreeMap<u64, Record>,
    routed: HashMap<String, RouteRecord>,
    sent: HashMap<i64, SentRecord>,
    tasks: HashMap<u64, TaskRecord>,
}

#[derive(Deserialize, Serialize)]
struct Record {
    id: u64,
    tape: String,
    title: Option<String>,
    fallback_title: String,
    created_at: u64,
    last_at: u64,
    last_event: u64,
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
        }
    }

    fn touch(&mut self, at: u64, event: u64) {
        self.last_at = self.last_at.max(at);
        self.last_event = event;
    }
}

#[derive(Deserialize, Serialize)]
struct RouteRecord {
    topic: u64,
    text: String,
    at: u64,
}

#[derive(Deserialize, Serialize)]
struct SentRecord {
    topic: u64,
    at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger_message_id: Option<i64>,
}

#[derive(Deserialize, Serialize)]
struct TaskRecord {
    topic: u64,
    trigger_message_id: Option<i64>,
    at: u64,
}

#[derive(Deserialize)]
#[serde(tag = "name", content = "data", rename_all = "snake_case")]
#[expect(
    clippy::enum_variant_names,
    reason = "variant names are persisted tape event names"
)]
enum Event {
    TopicOpen {
        topic: u64,
        tape: String,
        at: u64,
        fallback_title: String,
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
    },
    TopicSent {
        topic: u64,
        messages: Vec<i64>,
        at: u64,
        trigger_message_id: Option<i64>,
    },
    TopicTask(TaskRecordWithId),
    TopicTouch {
        topic: u64,
        at: u64,
    },
}

#[derive(Deserialize)]
struct TaskRecordWithId {
    task_id: u64,
    #[serde(flatten)]
    record: TaskRecord,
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
                    },
                );
            }
            Event::TopicTitle { topic, title } => self.get_mut(topic)?.title = Some(title),
            Event::TopicRoute {
                topic,
                message,
                at,
                text,
            } => {
                self.get_mut(topic)?.touch(at, seq);
                self.routed.insert(message, RouteRecord { topic, at, text });
            }
            Event::TopicSent {
                topic,
                messages,
                at,
                trigger_message_id,
            } => {
                for id in messages {
                    self.sent.insert(
                        id,
                        SentRecord {
                            topic,
                            at,
                            trigger_message_id,
                        },
                    );
                }
            }
            Event::TopicTask(task) => {
                self.tasks.insert(task.task_id, task.record);
            }
            Event::TopicTouch { topic, at } => self.get_mut(topic)?.touch(at, seq),
        }
        Ok(())
    }

    fn prune(&mut self) {
        let cutoff = now().saturating_sub(MAPPING_AGE.as_millis() as u64);
        self.routed.retain(|_, route| route.at >= cutoff);
        self.sent.retain(|_, sent| sent.at >= cutoff);
        self.tasks.retain(|_, task| task.at >= cutoff);
    }

    fn latest_owner_message(&self, topic: u64) -> Option<i64> {
        self.routed
            .iter()
            .filter(|(_, route)| route.topic == topic)
            .filter_map(|(id, _)| id.parse().ok())
            .max()
    }
}

fn unknown(topic: u64) -> BoxError {
    format!("Unknown topic {topic}").into()
}

pub(super) struct Ledger {
    _guard: OwnedMutexGuard<()>,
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
                | "topic_task"
                | "topic_touch"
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

    async fn open(&mut self, topic: u64, tape: &str, at: u64, text: &str) -> Result<(), BoxError> {
        self.append(
            "topic_open",
            json!({
                "topic": topic, "tape": tape, "at": at, "fallback_title": fallback_title(text),
            }),
        )
        .await
    }

    pub(super) async fn route(
        &mut self,
        conversation: &str,
        topic: Option<u64>,
        message: &str,
        text: &str,
        how: RouteHow,
        uncertain: bool,
    ) -> Result<RouteDecision, BoxError> {
        let at = now();
        let is_new = topic.is_none();
        let topic = match topic {
            Some(topic) => {
                self.require(topic)?;
                topic
            }
            None => {
                let topic = self
                    .state
                    .topics
                    .last_key_value()
                    .map_or(0, |(id, _)| *id)
                    .checked_add(1)
                    .ok_or("Topic IDs exhausted")?;
                let tape = if topic == 1 {
                    conversation.into()
                } else {
                    format!("{conversation}~t{topic}")
                };
                self.open(topic, &tape, at, text).await?;
                topic
            }
        };
        self.append(
            "topic_route",
            json!({
                "topic": topic, "message": message, "how": how, "at": at, "text": text,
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

impl Topics {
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
        if ledger.state.topics.is_empty() {
            let entries = self.tape(conversation).entries().await?;
            if let Some(last) = entries.last() {
                let (_, current) = context::current_topic(&entries);
                let title = current
                    .iter()
                    .filter_map(context::dialogue)
                    .find_map(|(role, text)| (role == "Owner").then_some(text))
                    .unwrap_or_default();
                ledger.open(1, conversation, last.at, title).await?;
            }
        }
        Ok(ledger)
    }

    /// List topics, most recently active first.
    pub async fn list(
        &self,
        conversation: &str,
        include_dormant: bool,
    ) -> Result<Vec<TopicInfo>, BoxError> {
        Ok(self.ledger(conversation).await?.list(include_dormant))
    }

    /// Find a topic by its conversation-local ID.
    pub async fn get(
        &self,
        conversation: &str,
        topic_id: u64,
    ) -> Result<Option<TopicInfo>, BoxError> {
        Ok(self.ledger(conversation).await?.get(topic_id))
    }

    /// Find a topic by its tape name within the conversation.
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

    /// Resolve a Telegram message ID from received and sent messages.
    pub async fn lookup_external_message(
        &self,
        conversation: &str,
        msg_id: i64,
    ) -> Result<Option<u64>, BoxError> {
        let ledger = self.ledger(conversation).await?;
        Ok(ledger
            .state
            .routed
            .get(&msg_id.to_string())
            .map(|route| route.topic)
            .or_else(|| ledger.state.sent.get(&msg_id).map(|sent| sent.topic)))
    }

    /// Recover the original text and current topic for an incoming message.
    pub async fn lookup_routed_message(
        &self,
        conversation: &str,
        message_id: &str,
    ) -> Result<Option<RoutedMessage>, BoxError> {
        let ledger = self.ledger(conversation).await?;
        Ok(ledger
            .state
            .routed
            .get(message_id)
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
        let ledger = self.ledger(conversation).await?;
        Ok(ledger.state.sent.get(&msg_id).and_then(|sent| {
            sent.trigger_message_id
                .or_else(|| ledger.state.latest_owner_message(sent.topic))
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
        if msg_ids.is_empty() {
            return Ok(());
        }
        let mut ledger = self.ledger(conversation).await?;
        ledger.require(topic_id)?;
        ledger.append("topic_sent", json!({
            "topic": topic_id, "messages": msg_ids, "at": now(), "trigger_message_id": trigger_message_id,
        })).await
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
                conversation,
                topic,
                message_id,
                text,
                RouteHow::Moved,
                false,
            )
            .await?;
        ledger.require(decision.topic_id)
    }

    /// Associate a scheduled task with its topic and optional Telegram trigger.
    pub async fn record_task(
        &self,
        conversation: &str,
        topic_id: u64,
        task_id: u64,
        trigger_msg_id: Option<i64>,
    ) -> Result<(), BoxError> {
        let mut ledger = self.ledger(conversation).await?;
        ledger.require(topic_id)?;
        ledger.append("topic_task", json!({
            "topic": topic_id, "task_id": task_id, "trigger_message_id": trigger_msg_id, "at": now(),
        })).await
    }

    /// Find the task's original trigger or the topic's most recent Telegram owner message.
    pub async fn lookup_task_trigger(
        &self,
        conversation: &str,
        task_id: u64,
        fallback_topic_id: u64,
    ) -> Result<Option<i64>, BoxError> {
        let ledger = self.ledger(conversation).await?;
        Ok(ledger
            .state
            .tasks
            .get(&task_id)
            .and_then(|task| task.trigger_message_id)
            .or_else(|| ledger.state.latest_owner_message(fallback_topic_id)))
    }

    /// Record fresh activity on an existing topic.
    pub async fn touch(&self, conversation: &str, topic_id: u64) -> Result<(), BoxError> {
        let mut ledger = self.ledger(conversation).await?;
        ledger.require(topic_id)?;
        ledger
            .append("topic_touch", json!({"topic": topic_id, "at": now()}))
            .await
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
