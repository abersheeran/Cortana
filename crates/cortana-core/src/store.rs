//! In-memory and JSONL implementations of the tape storage contract.

use std::{
    collections::HashMap,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Seek, SeekFrom, Write as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use serde_json::Value;

use crate::{BoxError, EntryKind, TapeEntry, TapeStore, tape::unix_millis};

/// An in-memory store suitable for ephemeral agents and tests.
#[derive(Default)]
pub struct InMemoryTapeStore {
    tapes: Mutex<HashMap<String, Vec<TapeEntry>>>,
}

#[async_trait]
impl TapeStore for InMemoryTapeStore {
    async fn append(
        &self,
        tape: &str,
        kind: EntryKind,
        meta: Value,
    ) -> Result<TapeEntry, BoxError> {
        validate_name(tape)?;
        let mut tapes = self
            .tapes
            .lock()
            .map_err(|_| io::Error::other("tape lock poisoned"))?;
        let entries = tapes.entry(tape.to_owned()).or_default();
        let entry = TapeEntry {
            id: entries.len() as u64 + 1,
            at: unix_millis(),
            kind,
            meta,
        };
        entries.push(entry.clone());
        Ok(entry)
    }

    async fn read(&self, tape: &str) -> Result<Vec<TapeEntry>, BoxError> {
        validate_name(tape)?;
        let tapes = self
            .tapes
            .lock()
            .map_err(|_| io::Error::other("tape lock poisoned"))?;
        Ok(tapes.get(tape).cloned().unwrap_or_default())
    }
}

/// A store with one append-only JSONL file per tape.
///
/// Filenames use lowercase hex for the UTF-8 bytes of the tape name. File locks
/// coordinate readers and writers, including separate instances in the same
/// directory. The async methods require a Tokio runtime for its blocking pool.
/// An in-flight file operation can finish if its future is dropped.
pub struct JsonlTapeStore {
    dir: PathBuf,
    positions: Arc<Mutex<HashMap<PathBuf, AppendPosition>>>,
}

struct AppendPosition {
    len: u64,
    next_id: u64,
}

impl JsonlTapeStore {
    /// Use a directory for tape files, creating it and its parents as needed.
    pub fn new(dir: impl AsRef<Path>) -> io::Result<Self> {
        let dir = dir.as_ref().to_owned();
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            positions: Arc::default(),
        })
    }

    fn path(&self, tape: &str) -> io::Result<PathBuf> {
        validate_name(tape)?;
        let mut filename = String::from("tape-");
        for byte in tape.as_bytes() {
            write!(filename, "{byte:02x}").expect("writing to a String cannot fail");
        }
        filename.push_str(".jsonl");
        Ok(self.dir.join(filename))
    }
}

#[async_trait]
impl TapeStore for JsonlTapeStore {
    async fn append(
        &self,
        tape: &str,
        kind: EntryKind,
        meta: Value,
    ) -> Result<TapeEntry, BoxError> {
        let path = self.path(tape)?;
        let positions = Arc::clone(&self.positions);
        tokio::runtime::Handle::try_current()?
            .spawn_blocking(move || {
                let mut file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&path)?;
                file.lock()?;
                let len = file.metadata()?.len();
                let cached = positions
                    .lock()
                    .map_err(|_| io::Error::other("tape position lock poisoned"))?
                    .remove(&path);
                let (id, valid_len, needs_newline) = match cached {
                    Some(position) if position.len == len => (position.next_id, len, false),
                    _ => {
                        let contents = read_tape(&file)?;
                        let last_id = contents.entries.last().map_or(0, |entry| entry.id);
                        (
                            next_id(last_id)?,
                            contents.valid_len,
                            contents.needs_newline,
                        )
                    }
                };
                let entry = TapeEntry {
                    id,
                    at: unix_millis(),
                    kind,
                    meta,
                };
                let next_id = next_id(id)?;
                let mut record = Vec::new();
                if needs_newline {
                    record.push(b'\n');
                }
                serde_json::to_writer(&mut record, &entry)?;
                record.push(b'\n');

                if valid_len != len {
                    // An ignored crash tail would become an invalid middle line on append.
                    file.set_len(valid_len)?;
                }
                file.seek(SeekFrom::Start(valid_len))?;
                file.write_all(&record)?;
                positions
                    .lock()
                    .map_err(|_| io::Error::other("tape position lock poisoned"))?
                    .insert(
                        path,
                        AppendPosition {
                            len: valid_len + record.len() as u64,
                            next_id,
                        },
                    );
                Ok(entry)
            })
            .await?
    }

    async fn read(&self, tape: &str) -> Result<Vec<TapeEntry>, BoxError> {
        let path = self.path(tape)?;
        tokio::runtime::Handle::try_current()?
            .spawn_blocking(move || {
                let file = match File::open(path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                    Err(error) => return Err(error.into()),
                };
                file.lock_shared()?;
                Ok(read_tape(&file)?.entries)
            })
            .await?
    }
}

#[derive(Default)]
struct TapeContents {
    entries: Vec<TapeEntry>,
    valid_len: u64,
    needs_newline: bool,
}

fn read_tape(file: &File) -> io::Result<TapeContents> {
    let len = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut contents = TapeContents::default();
    while reader.read_until(b'\n', &mut line)? != 0 {
        let end = contents.valid_len + line.len() as u64;
        match serde_json::from_slice(&line) {
            Ok(entry) => contents.entries.push(entry),
            Err(_) if end == len => break,
            Err(error) => {
                let line_number = contents.entries.len() + 1;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid tape entry on line {line_number} ({error})"),
                ));
            }
        }
        contents.valid_len = end;
        contents.needs_newline = !line.ends_with(b"\n");
        line.clear();
    }
    Ok(contents)
}

fn next_id(id: u64) -> io::Result<u64> {
    id.checked_add(1)
        .ok_or_else(|| io::Error::other("tape ID overflow"))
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
