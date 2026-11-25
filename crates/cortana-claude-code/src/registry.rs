use std::{
    cmp::Reverse,
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, BufReader},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use cortana_core::BoxError;
use serde::{Deserialize, Serialize};
use tokio::task;

use crate::SessionInfo;

pub(super) struct Registry {
    path: PathBuf,
    running: Arc<Mutex<HashSet<String>>>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Session {
    #[serde(flatten)]
    pub info: SessionInfo,
    pub created: u64,
    pub last_used: u64,
    pub turns: u64,
    pub context_tokens: u64,
    pub last_prompt: String,
    pub last_result: String,
}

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

    pub(super) fn start(&self, id: &str) -> Result<Arc<Flight>, BoxError> {
        if !self.running.lock().unwrap().insert(id.to_owned()) {
            return Err(format!("Claude Code session {id} is running another turn").into());
        }
        Ok(Arc::new(Flight {
            id: id.to_owned(),
            running: self.running.clone(),
        }))
    }

    pub(super) async fn get(&self, id: &str) -> Result<Session, BoxError> {
        self.read()
            .await?
            .into_iter()
            .find(|session| session.info.id == id)
            .ok_or_else(|| format!("Unknown Claude Code session {id}").into())
    }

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

    pub(super) async fn list(&self) -> Result<String, BoxError> {
        #[derive(Serialize)]
        struct Listed {
            #[serde(flatten)]
            session: Session,
            running: bool,
        }

        let listed = self
            .listed()
            .await?
            .into_iter()
            .take(20)
            .map(|(session, running)| Listed { session, running })
            .collect::<Vec<_>>();
        Ok(serde_json::to_string(&listed)?)
    }

    async fn read(&self) -> Result<Vec<Session>, BoxError> {
        let path = self.path.clone();
        Ok(task::spawn_blocking(move || read(&path)).await??)
    }

    pub(super) async fn save(
        &self,
        flight: &Arc<Flight>,
        mut session: Session,
        turns: u64,
    ) -> Result<(), BoxError> {
        let path = self.path.clone();
        let flight = flight.clone();
        task::spawn_blocking(move || {
            // Finish the edit before releasing the busy guard, even if the turn was cancelled.
            let _flight = flight;
            let lock = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(side_path(&path, ".lock"))?;
            lock.lock()?;
            let mut sessions = read(&path)?;
            session.turns = turns;
            if let Some(index) = sessions
                .iter()
                .position(|saved| saved.info.id == session.info.id)
            {
                let saved = sessions.remove(index);
                session.created = saved.created;
                session.turns = saved.turns.saturating_add(turns);
            }
            sessions.push(session);
            write(&path, &sessions)
        })
        .await??;
        Ok(())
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

pub(super) fn now() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}
