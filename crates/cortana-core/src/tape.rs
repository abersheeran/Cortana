//! A named history and its append-only storage contract.

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{BoxError, Message};

/// One record in a tape.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TapeEntry {
    /// Per-tape sequence number assigned by the store, starting at one.
    pub id: u64,
    /// Milliseconds since the Unix epoch.
    pub at: u64,
    /// What was recorded.
    #[serde(flatten)]
    pub kind: EntryKind,
    /// Optional metadata. Absent metadata is JSON null.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub meta: Value,
}

/// The types of records stored on a tape, serialized with a `kind` tag.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum EntryKind {
    /// A conversation message.
    Message(Message),
    /// A boundary for building future model context.
    Anchor {
        /// Name of the new phase.
        name: String,
        /// State to carry forward, or JSON null.
        state: Value,
    },
    /// An audit or application event.
    Event {
        /// Event name.
        name: String,
        /// Event payload.
        data: Value,
    },
}

/// A backend for named append-only tapes.
#[async_trait]
pub trait TapeStore: Send + Sync {
    /// Append a record and return it with the assigned sequence number and timestamp.
    async fn append(&self, tape: &str, kind: EntryKind, meta: Value)
    -> Result<TapeEntry, BoxError>;

    /// Read records in append order. A tape with no records returns an empty vector.
    async fn read(&self, tape: &str) -> Result<Vec<TapeEntry>, BoxError>;
}

/// A cheap-to-clone handle to a named tape.
#[derive(Clone)]
pub struct Tape {
    name: Arc<str>,
    store: Arc<dyn TapeStore>,
}

impl Tape {
    /// Bind a tape name to a store.
    pub fn new(name: impl Into<Arc<str>>, store: Arc<dyn TapeStore>) -> Self {
        Self {
            name: name.into(),
            store,
        }
    }

    /// Return the name used to address this tape in its store.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Append a record, with JSON null for absent metadata.
    pub async fn append(&self, kind: EntryKind, meta: Value) -> Result<TapeEntry, BoxError> {
        self.store.append(&self.name, kind, meta).await
    }

    /// Read the complete history in append order.
    pub async fn entries(&self) -> Result<Vec<TapeEntry>, BoxError> {
        self.store.read(&self.name).await
    }

    /// Append an anchor so the default context starts at the new phase.
    pub async fn handoff(
        &self,
        name: impl Into<String>,
        state: Value,
    ) -> Result<TapeEntry, BoxError> {
        let kind = EntryKind::Anchor {
            name: name.into(),
            state,
        };
        self.append(kind, Value::Null).await
    }

    /// Append an event outside the model conversation.
    pub async fn event(&self, name: impl Into<String>, data: Value) -> Result<TapeEntry, BoxError> {
        let kind = EntryKind::Event {
            name: name.into(),
            data,
        };
        self.append(kind, Value::Null).await
    }
}

pub(crate) fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
