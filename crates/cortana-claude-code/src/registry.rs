use std::{
    cmp::Reverse,
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, BufReader},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use cortana_core::BoxError;
use serde::{Deserialize, Serialize};
use tokio::task;

use crate::{List, SessionInfo};

/// Persistent session ledger with process-local guards for active sessions.
pub(super) struct Registry {
    path: PathBuf,
    running: Arc<Mutex<HashSet<String>>>,
}

/// One Claude Code attempt, including interrupted turns that never returned a result.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SessionTurn {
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
    pub history: Vec<SessionTurn>,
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
    fn backfill(&mut self) {
        if self.history.is_empty() && (!self.last_prompt.is_empty() || !self.last_result.is_empty())
        {
            let started = self.turns == 0 && self.last_result.is_empty();
            self.history.push(SessionTurn {
                turn: self.turns.max(1),
                at: self.last_used,
                status: if started { "started" } else { "success" }.into(),
                prompt: self.last_prompt.clone(),
                result: self.last_result.clone(),
            });
        }
    }

    /// Record an attempt before the CLI runs or as soon as it reports a new ID.
    pub(super) fn begin(&mut self, prompt: String) {
        self.backfill();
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
        self.history.push(SessionTurn {
            turn,
            at: self.last_used,
            status: "started".into(),
            prompt: excerpt(&prompt, 2_400),
            result: String::new(),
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
        self.backfill();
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
    running: Arc<Mutex<HashSet<String>>>,
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.running.lock().unwrap().remove(&self.id);
    }
}

impl Registry {
    /// Validate existing data and prepare the ledger directory.
    pub(super) fn open(path: PathBuf) -> io::Result<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        read(&path)?;
        Ok(Self {
            path,
            running: Arc::default(),
        })
    }

    /// Claim exclusive use of a session within this registry.
    pub(super) fn start(&self, id: &str) -> Result<Arc<Flight>, BoxError> {
        if !self.running.lock().unwrap().insert(id.to_owned()) {
            return Err(format!("Claude Code session {id} is running another turn").into());
        }
        Ok(Arc::new(Flight {
            id: id.to_owned(),
            running: self.running.clone(),
        }))
    }

    /// Check membership without sorting or exposing session history.
    pub(super) async fn has_session(&self, id: &str) -> Result<bool, BoxError> {
        Ok(self
            .read()
            .await?
            .iter()
            .any(|session| session.info.id == id))
    }

    /// Return all sessions by recency with current busy flags.
    pub(super) async fn listed(&self) -> Result<Vec<(Session, bool)>, BoxError> {
        let mut sessions = self.read().await?;
        // Preserve the latest write order when two turns finish in the same millisecond.
        sessions.reverse();
        sessions.sort_by_key(|session| Reverse(session.last_used));
        let running = self.running.lock().unwrap();
        Ok(sessions
            .into_iter()
            .map(|session| {
                let running = running.contains(&session.info.id);
                (session, running)
            })
            .collect())
    }

    /// Render the detailed or compact tool view without changing the desktop snapshot.
    pub(super) async fn list(&self, query: List) -> Result<String, BoxError> {
        let limit = query.limit;
        if !(1..=50).contains(&limit) {
            return Err("limit must be an integer from 1 to 50".into());
        }
        if let Some(id) = query.session {
            let id = id.trim();
            if id.is_empty() {
                return Err("session must be nonempty".into());
            }
            let session = self
                .read()
                .await?
                .into_iter()
                .find(|s| s.info.id == id)
                .ok_or_else(|| format!("Unknown Claude Code session {id}"))?;
            let running = self.running.lock().unwrap().contains(id);
            return Ok(session.view(running, false)?.to_string());
        }
        let sessions = self.listed().await?;
        // Directory resolution can block, and filtering must precede the recency limit.
        Ok(task::spawn_blocking(move || {
            let listed = sessions
                .into_iter()
                .filter(|(session, _)| {
                    query
                        .cwd
                        .as_ref()
                        .is_none_or(|cwd| related(&session.info.cwd, cwd))
                })
                .take(limit)
                .map(|(session, running)| session.view(running, true))
                .collect::<serde_json::Result<Vec<_>>>()?;
            serde_json::to_string(&listed)
        })
        .await??)
    }

    async fn read(&self) -> Result<Vec<Session>, BoxError> {
        let path = self.path.clone();
        Ok(task::spawn_blocking(move || read(&path)).await??)
    }

    /// Complete only the attempt recorded by this turn, leaving earlier interruptions intact.
    pub(super) async fn finish(
        &self,
        flight: &Arc<Flight>,
        session: Session,
        status: &'static str,
        result: String,
    ) -> Result<(), BoxError> {
        let turn = session
            .history
            .last()
            .ok_or("Missing Claude Code turn")?
            .turn;
        self.update(flight, move |saved| {
            let mut saved = saved.ok_or("Missing Claude Code session")?;
            let entry = saved
                .history
                .iter_mut()
                .find(|entry| entry.turn == turn && entry.status == "started")
                .ok_or("Missing in-progress Claude Code turn")?;
            entry.at = now();
            entry.result = excerpt(&result, 3_200);
            entry.status = status.into();
            saved.last_used = entry.at;
            saved.last_result = excerpt(&result, 1_600);
            saved.context_tokens = session.context_tokens;
            saved.turns = saved.turns.saturating_add(1);
            Ok(saved)
        })
        .await?;
        Ok(())
    }

    /// Edit the latest on-disk record while holding the file lock and session guard.
    pub(super) async fn update(
        &self,
        flight: &Arc<Flight>,
        edit: impl FnOnce(Option<Session>) -> Result<Session, BoxError> + Send + 'static,
    ) -> Result<Session, BoxError> {
        let path = self.path.clone();
        let guard = flight.clone();
        task::spawn_blocking(move || {
            // Finish the edit before releasing the busy guard, even if the turn was cancelled.
            let lock = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(side_path(&path, ".lock"))?;
            lock.lock()?;
            let mut sessions = read(&path)?;
            let saved = sessions
                .iter()
                .position(|s| s.info.id == guard.id)
                .map(|index| sessions.remove(index));
            sessions.push(edit(saved)?);
            write(&path, &sessions)?;
            Ok(sessions.pop().unwrap())
        })
        .await?
    }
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
        let mut file = File::create(&temp)?;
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
