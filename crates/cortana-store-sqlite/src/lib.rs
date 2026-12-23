//! SQLite storage and JSONL import for Cortana's append-only tapes.

mod import;
mod queries;
mod schema;

use std::{
    io,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use cortana_core::{BoxError, EntryKind, TapeEntry, TapeStore};
use rusqlite::{Connection, Row, Transaction, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use tokio::{runtime::Handle, sync::Mutex};

pub use import::ImportReport;
pub use queries::{
    MOVE_IGNORE_FRAME, RecordWindow, SequencedEntry, TapeSummary, TranscriptEntry, TranscriptHit,
    TranscriptPage, conversation_reply_text,
};

/// A SQLite store for named, append-only tapes on a local filesystem.
///
/// Each store holds one connection. SQLite coordinates concurrent access from
/// other instances. The async methods require a Tokio runtime. In-flight
/// blocking operations can finish if their futures are dropped.
pub struct SqliteTapeStore {
    connection: Arc<Mutex<Connection>>,
}

impl SqliteTapeStore {
    /// Open an existing v1 database or initialize the schema in an empty one.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, BoxError> {
        Ok(Self {
            connection: Arc::new(Mutex::new(schema::open(path.as_ref())?)),
        })
    }

    /// Flush committed WAL frames to the database and truncate the WAL.
    ///
    /// Returns an error if another connection prevents the checkpoint.
    pub async fn checkpoint(&self) -> Result<(), BoxError> {
        self.with_connection(|connection| {
            connection.busy_timeout(Duration::from_millis(250))?;
            let busy = connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                row.get::<_, i64>(0)
            });
            connection.busy_timeout(schema::BUSY_TIMEOUT)?;
            if busy? != 0 {
                return Err(io::Error::other("SQLite tape WAL checkpoint is busy").into());
            }
            Ok(())
        })
        .await
    }

    async fn with_connection<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T, BoxError> + Send + 'static,
    ) -> Result<T, BoxError> {
        // In-flight writes keep their place even if the caller is aborted.
        // A subsequent read or checkpoint must wait for them to commit.
        let mut connection = Arc::clone(&self.connection).lock_owned().await;
        Handle::try_current()?
            .spawn_blocking(move || operation(&mut connection))
            .await?
    }
}

#[async_trait]
impl TapeStore for SqliteTapeStore {
    async fn append(
        &self,
        tape: &str,
        kind: EntryKind,
        meta: Value,
    ) -> Result<TapeEntry, BoxError> {
        validate_name(tape)?;
        let tape = tape.to_owned();
        self.with_connection(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let id: i64 = transaction.query_row(
                "SELECT coalesce(max(id), 0) + 1 FROM entries WHERE tape = ?",
                [&tape],
                |row| row.get(0),
            )?;
            let entry = TapeEntry {
                id: id.try_into()?,
                at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
                kind,
                meta,
            };
            insert_entry(&transaction, &tape, &entry)?;
            transaction.commit()?;
            Ok(entry)
        })
        .await
    }

    async fn read(&self, tape: &str) -> Result<Vec<TapeEntry>, BoxError> {
        validate_name(tape)?;
        let tape = tape.to_owned();
        self.with_connection(move |connection| read_entries(connection, &tape))
            .await
    }
}

fn validate_name(tape: &str) -> io::Result<()> {
    if tape.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty tape name",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct TaggedPayload<'a> {
    kind: &'a str,
    #[serde(borrow)]
    payload: &'a RawValue,
}

fn insert_entry(
    transaction: &Transaction<'_>,
    tape: &str,
    entry: &TapeEntry,
) -> Result<(), BoxError> {
    let id = i64::try_from(entry.id)?;
    let at = i64::try_from(entry.at)?;
    let serialized = serde_json::to_string(&entry.kind)?;
    // The tape reader must be able to decode the JSON within serde's nesting limit.
    let _: EntryKind = serde_json::from_str(&serialized)?;
    let TaggedPayload { kind, payload } = serde_json::from_str(&serialized)?;
    let meta = if entry.meta.is_null() {
        None
    } else {
        let serialized = serde_json::to_string(&entry.meta)?;
        let _: Value = serde_json::from_str(&serialized)?;
        Some(serialized)
    };
    transaction
        .prepare_cached(
            "INSERT INTO entries (tape, id, at, kind, meta, payload) VALUES (?, ?, ?, ?, ?, ?)",
        )?
        .execute(params![tape, id, at, kind, meta, payload.get()])?;
    Ok(())
}

fn read_entries(connection: &Connection, tape: &str) -> Result<Vec<TapeEntry>, BoxError> {
    let mut statement = connection.prepare_cached(
        "SELECT id, at, kind, meta, payload FROM entries WHERE tape = ? ORDER BY id",
    )?;
    let mut rows = statement.query([tape])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        entries.push(decode_entry(row)?);
    }
    Ok(entries)
}

fn decode_entry(row: &Row<'_>) -> Result<TapeEntry, BoxError> {
    let kind = serde_json::to_string(row.get_ref(2)?.as_str()?)?;
    let meta = row.get_ref(3)?.as_str_or_null()?;
    let payload = row.get_ref(4)?.as_str()?;
    Ok(TapeEntry {
        id: row.get::<_, i64>(0)?.try_into()?,
        at: row.get::<_, i64>(1)?.try_into()?,
        kind: serde_json::from_str(&format!(r#"{{"kind":{kind},"payload":{payload}}}"#))?,
        meta: serde_json::from_str(meta.unwrap_or("null"))?,
    })
}
