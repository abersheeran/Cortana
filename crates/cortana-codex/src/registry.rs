use std::{
    cmp::Reverse,
    fs::{self, File, OpenOptions, TryLockError},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, BufReader},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use cortana_core::BoxError;
use serde::{Deserialize, Serialize};
use tokio::task;

use crate::{List, SessionInfo};

/// Persistent session ledger shared by local Cortana processes.
pub(super) struct Registry {
    pub(super) name: &'static str,
    pub(super) path: PathBuf,
}

/// One coding attempt, including interrupted turns that never returned a result.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(super) struct TurnRecord {
    /// One-based attempt number, independent of the completed turn count.
    pub turn: u64,
    /// Unix milliseconds at the start or, if completed, the result.
    pub at: u64,
    /// One of `started`, `success`, or `error`.
    pub status: String,
    /// Opening instructions and trailing details, up to 2,400 characters.
    pub prompt: String,
    /// Reply or error excerpt, up to 3,200 characters.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result: String,
    /// Input tokens reported for this attempt.
    pub context_tokens: u64,
    /// Duration of the finished turn in milliseconds.
    pub duration_ms: Option<u64>,
}

/// Saved session metadata and bounded history shared by the CLI and tools.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Session {
    /// Session identifier, purpose and working directory.
    #[serde(flatten)]
    pub info: SessionInfo,
    /// First identification time in Unix milliseconds.
    pub created: u64,
    /// Latest start or result time in Unix milliseconds.
    pub last_used: u64,
    /// Number of attempts that returned a result.
    pub turns: u64,
    /// Last reported context size, or zero if unknown.
    pub context_tokens: u64,
    /// Excerpt of the most recently started request.
    pub last_prompt: String,
    /// Excerpt of the latest completed result.
    pub last_result: String,
    /// Foundational attempt followed by the most recent attempts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<TurnRecord>,
}

fn excerpt(text: &str, limit: usize) -> String {
    if text.chars().nth(limit).is_none() {
        return text.to_owned();
    }
    let head = limit / 2;
    let end = text.char_indices().nth(head).unwrap().0;
    let start = text.char_indices().rev().nth(limit - head - 2).unwrap().0;
    format!("{}…{}", &text[..end], &text[start..])
}

impl Session {
    /// Record an attempt before the CLI runs or as soon as it reports a new ID.
    pub(super) fn begin(&mut self, prompt: String) {
        let turn = self
            .history
            .last()
            .map_or(self.turns, |last| last.turn)
            .saturating_add(1);
        self.last_used = now();
        self.last_prompt = excerpt(&prompt, 1_200);
        if self.created == 0 {
            self.created = self.last_used;
        }
        self.history.push(TurnRecord {
            turn,
            at: self.last_used,
            status: "started".into(),
            prompt: excerpt(&prompt, 2_400),
            result: String::new(),
            context_tokens: 0,
            duration_ms: None,
        });
        self.keep_history(12);
    }

    fn keep_history(&mut self, limit: usize) -> usize {
        let omitted = self.history.len().saturating_sub(limit);
        if omitted > 0 {
            self.history.drain(1..=omitted);
        }
        omitted
    }

    fn view(mut self, running: bool, compact: bool) -> serde_json::Result<serde_json::Value> {
        let mut omitted = 0;
        if compact {
            omitted = self.keep_history(6);
            for turn in &mut self.history {
                turn.prompt = excerpt(&turn.prompt, 600);
                turn.result = excerpt(&turn.result, 800);
            }
        }
        let mut data = serde_json::to_value(self)?;
        data["running"] = running.into();
        if data.get("history").is_none() {
            data["history"] = serde_json::json!([]);
        }
        if omitted != 0 {
            data["history_omitted_turns"] = omitted.into();
        }
        Ok(data)
    }
}

fn lexical(path: &Path) -> PathBuf {
    let mut cleaned = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => (),
            Component::ParentDir if cleaned.file_name().is_some() => {
                cleaned.pop();
            }
            Component::ParentDir if cleaned.has_root() => (),
            _ => cleaned.push(part),
        }
    }
    cleaned
}

fn related(a: &Path, b: &Path) -> bool {
    let (a, b) = match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => (a, b),
        _ => (lexical(a), lexical(b)),
    };
    !a.as_os_str().is_empty()
        && !b.as_os_str().is_empty()
        && (a.starts_with(&b) || b.starts_with(&a))
}

/// Holds one session busy until its turn and all registry writes finish.
pub(super) struct Flight {
    id: String,
    _lock: File,
}

// Never use an untrusted thread ID as a path component. Stable sidecars stay in
// place so two processes cannot lock different inodes for the same thread.
fn flight_path(path: &Path, id: &str) -> PathBuf {
    let mut hash = DefaultHasher::new();
    id.hash(&mut hash);
    side_path(path, ".flights").join(format!("{:016x}.lock", hash.finish()))
}

fn lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn running(path: &Path, session: &Session) -> io::Result<bool> {
    if session
        .history
        .last()
        .is_none_or(|turn| turn.status != "started")
    {
        return Ok(false);
    }
    let file = match File::open(flight_path(path, &session.info.id)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

impl Registry {
    /// Validate existing data and prepare the ledger directory.
    pub(super) fn open(path: PathBuf, name: &'static str) -> io::Result<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        read(&path)?;
        Ok(Self { path, name })
    }

    /// Reserve a thread and record its prompt in one ledger transaction.
    pub(super) async fn begin(
        &self,
        id: &str,
        edit: impl FnOnce(&str, Option<Session>) -> Result<Session, BoxError> + Send + 'static,
    ) -> Result<(Arc<Flight>, Session), BoxError> {
        let path = self.path.clone();
        let name = self.name;
        let id = id.to_owned();
        task::spawn_blocking(move || {
            let lock = lock_file(&side_path(&path, ".lock"))?;
            lock.lock()?;
            let mut sessions = read(&path)?;
            let saved = take(&mut sessions, &id);
            let session = edit(&id, saved)?;
            fs::create_dir_all(side_path(&path, ".flights"))?;
            let file = lock_file(&flight_path(&path, &id))?;
            match file.try_lock() {
                Ok(()) => (),
                Err(TryLockError::WouldBlock) => {
                    return Err(format!("{name} session {id} is already running").into());
                }
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
            let flight = Arc::new(Flight { id, _lock: file });
            sessions.push(session);
            write(&path, &sessions)?;
            Ok((flight, sessions.pop().unwrap()))
        })
        .await?
    }

    async fn inspect<T: Send + 'static>(
        &self,
        inspect: impl FnOnce(&Path, Vec<Session>) -> Result<T, BoxError> + Send + 'static,
    ) -> Result<T, BoxError> {
        let path = self.path.clone();
        task::spawn_blocking(move || {
            let lock = lock_file(&side_path(&path, ".lock"))?;
            lock.lock_shared()?;
            inspect(&path, read(&path)?)
        })
        .await?
    }

    /// Check membership without opening flight locks or rendering history.
    pub(super) async fn has_session(&self, id: &str) -> Result<bool, BoxError> {
        let id = id.to_owned();
        self.inspect(move |_, sessions| Ok(sessions.iter().any(|s| s.info.id == id)))
            .await
    }

    /// Return all sessions by recency, including busy flags across processes.
    pub(super) async fn listed(&self) -> Result<Vec<(Session, bool)>, BoxError> {
        self.inspect(|path, mut sessions| {
            newest_first(&mut sessions);
            sessions
                .into_iter()
                .map(|session| {
                    let busy = running(path, &session)?;
                    Ok((session, busy))
                })
                .collect()
        })
        .await
    }

    /// Return recent sessions or the full stored history for one thread.
    pub(super) async fn list(&self, query: List) -> Result<String, BoxError> {
        let name = self.name;
        self.inspect(move |path, mut sessions| {
            if !(1..=50).contains(&query.limit) {
                return Err("limit must be an integer from 1 to 50".into());
            }
            if let Some(id) = query.session {
                let id = id.trim();
                if id.is_empty() {
                    return Err("session must be nonempty".into());
                }
                let session = take(&mut sessions, id)
                    .ok_or_else(|| format!("Unknown {name} session {id}"))?;
                let busy = running(path, &session)?;
                return Ok(session.view(busy, false)?.to_string());
            }
            newest_first(&mut sessions);
            let mut listed = Vec::new();
            for session in sessions
                .into_iter()
                .filter(|s| {
                    query
                        .cwd
                        .as_ref()
                        .is_none_or(|cwd| related(&s.info.cwd, cwd))
                })
                .take(query.limit)
            {
                let busy = running(path, &session)?;
                listed.push(session.view(busy, true)?);
            }
            Ok(serde_json::to_string(&listed)?)
        })
        .await
    }

    /// Complete only the attempt recorded by this turn, leaving earlier interruptions intact.
    pub(super) async fn finish(
        &self,
        flight: &Arc<Flight>,
        session: Session,
        status: &'static str,
        result: String,
    ) -> Result<(), BoxError> {
        let turn = session.history.last().ok_or("Missing coding turn")?.turn;
        let path = self.path.clone();
        // A cancelled waiter must not release the thread during this write.
        let flight = flight.clone();
        task::spawn_blocking(move || {
            let lock = lock_file(&side_path(&path, ".lock"))?;
            lock.lock()?;
            let mut sessions = read(&path)?;
            let mut saved = take(&mut sessions, &flight.id).ok_or("Missing coding session")?;
            let entry = saved
                .history
                .iter_mut()
                .find(|entry| entry.turn == turn && entry.status == "started")
                .ok_or("Missing in-progress coding turn")?;
            entry.at = now();
            entry.result = excerpt(&result, 3_200);
            entry.status = status.into();
            entry.context_tokens = session.context_tokens;
            entry.duration_ms = session.history.last().and_then(|record| record.duration_ms);
            saved.last_used = entry.at;
            saved.last_result = excerpt(&result, 1_600);
            saved.context_tokens = session.context_tokens;
            saved.turns = saved.turns.saturating_add(1);
            sessions.push(saved);
            write(&path, &sessions)?;
            Ok(())
        })
        .await?
    }
}

fn newest_first(sessions: &mut [Session]) {
    // Prefer the last write on timestamp ties.
    sessions.reverse();
    sessions.sort_by_key(|session| Reverse(session.last_used));
}

fn take(sessions: &mut Vec<Session>, id: &str) -> Option<Session> {
    let index = sessions.iter().position(|session| session.info.id == id)?;
    Some(sessions.remove(index))
}

fn read(path: &Path) -> io::Result<Vec<Session>> {
    match File::open(path) {
        Ok(file) => Ok(serde_json::from_reader(BufReader::new(file))?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn write(path: &Path, sessions: &[Session]) -> io::Result<()> {
    let temp = side_path(path, ".tmp");
    let write = || {
        let mut options = OpenOptions::new();
        // Discard an interrupted temporary write without following a symlink.
        if let Err(e) = fs::remove_file(&temp)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp)?;
        serde_json::to_writer(&mut file, sessions)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    };
    let result = write();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn side_path(path: &Path, suffix: &str) -> PathBuf {
    let mut side = path.as_os_str().to_owned();
    side.push(suffix);
    side.into()
}

fn now() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}
