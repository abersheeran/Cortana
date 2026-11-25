use std::{fs, path::Path};

use cortana_core::{BoxError, JsonlTapeStore, TapeEntry, TapeStore};
use rusqlite::{Connection, TransactionBehavior};
use tokio::runtime::Handle;

use crate::{SqliteTapeStore, insert_entry, read_entries};

/// Counts from a committed JSONL import.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Tapes newly populated in the database.
    pub tapes_inserted: usize,
    /// Existing tapes that received more entries.
    pub tapes_extended: usize,
    /// Tapes whose source entries were already present.
    pub tapes_skipped: usize,
    /// Total entries added to the database.
    pub entries_imported: usize,
}

impl SqliteTapeStore {
    /// Import a directory of JSONL tapes in one SQLite transaction.
    ///
    /// Existing entries must match the shared prefix of each source tape.
    /// The import preserves entry IDs and times and leaves the source files in place.
    pub async fn import_jsonl(&self, dir: impl AsRef<Path>) -> Result<ImportReport, BoxError> {
        let dir = dir.as_ref().to_owned();
        let (source, names) = Handle::try_current()?
            .spawn_blocking(move || open_source(&dir))
            .await??;
        let mut tapes = Vec::with_capacity(names.len());
        for name in names {
            let entries = source
                .read(&name)
                .await
                .map_err(|error| format!("cannot read JSONL tape {name:?}: {error}"))?;
            tapes.push((name, entries));
        }
        self.with_connection(move |connection| import_tapes(connection, &tapes))
            .await
    }
}

fn open_source(dir: &Path) -> Result<(JsonlTapeStore, Vec<String>), BoxError> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let filename = entry.file_name();
        let unexpected = || format!("unexpected entry in JSONL tape directory: {filename:?}");
        let filename = filename.to_str().ok_or_else(unexpected)?;
        if !entry.file_type()?.is_file() {
            return Err(unexpected().into());
        }
        if !filename.starts_with('.') {
            names.push(decode_tape_filename(filename).ok_or_else(unexpected)?);
        }
    }
    Ok((JsonlTapeStore::new(dir)?, names))
}

fn decode_tape_filename(filename: &str) -> Option<String> {
    let hex = filename.strip_prefix("tape-")?.strip_suffix(".jsonl")?;
    if hex.is_empty()
        || !hex.len().is_multiple_of(2)
        || !hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    String::from_utf8(bytes).ok()
}

fn import_tapes(
    connection: &mut Connection,
    tapes: &[(String, Vec<TapeEntry>)],
) -> Result<ImportReport, BoxError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut report = ImportReport::default();
    let mut lengths = Vec::with_capacity(tapes.len());
    let mut pending = Vec::new();
    for (tape, entries) in tapes {
        let stored = read_entries(&transaction, tape)?;
        lengths.push(stored.len().max(entries.len()));
        if stored.starts_with(entries) {
            report.tapes_skipped += 1;
            continue;
        }
        if !entries.starts_with(&stored) {
            return Err(format!("SQLite tape {tape:?} diverges from JSONL").into());
        }
        if stored.is_empty() {
            report.tapes_inserted += 1;
        } else {
            report.tapes_extended += 1;
        }
        pending.extend(
            entries[stored.len()..]
                .iter()
                .map(|entry| (tape.as_str(), entry)),
        );
    }

    pending.sort_unstable_by_key(|(tape, entry)| (entry.at, *tape, entry.id));
    for (tape, entry) in &pending {
        insert_entry(&transaction, tape, entry).map_err(|error| {
            format!("cannot import entry {} on tape {tape:?}: {error}", entry.id)
        })?;
    }
    for ((tape, entries), length) in tapes.iter().zip(lengths) {
        let stored = read_entries(&transaction, tape)?;
        if stored.len() != length || !stored.starts_with(entries) {
            return Err(format!("verification failed for imported SQLite tape {tape:?}").into());
        }
    }
    report.entries_imported = pending.len();
    transaction.commit()?;
    Ok(report)
}
