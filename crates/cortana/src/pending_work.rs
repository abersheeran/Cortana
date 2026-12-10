//! Foreground work saved across a graceful process exit.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use cortana_core::BoxError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    attachments::{Attachment, PublicAttachment},
    channels::chat_id,
    reply_context::ReplyTo,
};

pub(super) const FILE_NAME: &str = "pending-work.json";
pub(super) const LOCK_NAME: &str = "pending-work.json.lock";
pub(super) const TEMP_NAME: &str = "pending-work.json.tmp";
pub(super) const RESUME_SOURCE: &str = "resume";

/// An interrupted or queued turn and its original route.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct PendingTurn {
    pub(super) space: String,
    pub(super) topic_id: u64,
    pub(super) tape: String,
    pub(super) channel: String,
    pub(super) saved_at: u64,
    pub(super) kind: PendingTurnKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tg_message_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) original_tg_message_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) telegram_sender_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reply_to: Option<ReplyTo>,
}

impl PendingTurn {
    /// Recover the originating chat and sender, requiring a known sender for groups.
    pub(super) fn telegram_route(&self) -> Option<(i64, i64)> {
        let chat = chat_id(&self.channel)?;
        if chat == 0 {
            return None;
        }
        if chat > 0 {
            return self
                .telegram_sender_id
                .is_none_or(|sender| sender == chat)
                .then_some((chat, chat));
        }
        Some((chat, self.telegram_sender_id.filter(|sender| *sender > 0)?))
    }
}

/// Whether the user input is already in the tape.
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum PendingTurnKind {
    Continue {
        interrupted_tool: bool,
    },
    Queued {
        text: String,
        caption: String,
        display_text: Option<String>,
        display_attachments: Option<Vec<PublicAttachment>>,
        attachments: Vec<Attachment>,
        internal_approval: Option<Map<String, Value>>,
    },
}

#[derive(Deserialize, Serialize)]
struct PendingFile {
    version: u32,
    items: Vec<PendingTurn>,
}

/// A private queue shared by hosts using the same data directory.
#[derive(Clone)]
pub(super) struct PendingWorkStore {
    directory: PathBuf,
}

impl PendingWorkStore {
    /// Use the application data directory for the queue and its lock.
    pub(super) fn new(directory: PathBuf) -> Self {
        let directory = if directory.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            directory
        };
        Self { directory }
    }

    /// Append work in queue order, updating an existing continuation in place.
    pub(super) async fn append(&self, items: Vec<PendingTurn>) -> Result<(), BoxError> {
        if items.is_empty() {
            return Ok(());
        }
        self.edit(move |pending| {
            for item in items {
                if matches!(item.kind, PendingTurnKind::Continue { .. })
                    && let Some(existing) = pending.iter_mut().find(|existing| {
                        matches!(existing.kind, PendingTurnKind::Continue { .. })
                            && existing.space == item.space
                            && existing.topic_id == item.topic_id
                            && existing.tape == item.tape
                            && existing.channel == item.channel
                    })
                {
                    *existing = item;
                } else {
                    pending.push(item);
                }
            }
            ((), true)
        })
        .await
    }

    /// Atomically claim matching turns in the order in which they were saved.
    pub(super) async fn take_matching(
        &self,
        mut predicate: impl FnMut(&PendingTurn) -> bool + Send + 'static,
    ) -> Result<Vec<PendingTurn>, BoxError> {
        self.edit(move |pending| {
            let matched: Vec<_> = pending.extract_if(.., |item| predicate(item)).collect();
            let changed = !matched.is_empty();
            (matched, changed)
        })
        .await
    }

    /// Remove matching turns without handing them to a worker.
    pub(super) async fn discard_matching(
        &self,
        predicate: impl FnMut(&PendingTurn) -> bool + Send + 'static,
    ) -> Result<(), BoxError> {
        self.take_matching(predicate).await.map(drop)
    }

    async fn edit<T: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut Vec<PendingTurn>) -> (T, bool) + Send + 'static,
    ) -> Result<T, BoxError> {
        let directory = self.directory.clone();
        Ok(tokio::task::spawn_blocking(move || -> io::Result<T> {
            let _lock = lock(&directory)?;
            let path = directory.join(FILE_NAME);
            let mut pending = match File::open(&path) {
                Ok(file) => {
                    let pending: PendingFile = serde_json::from_reader(BufReader::new(file))
                        .map_err(|_| io::Error::other("invalid pending work JSON"))?;
                    if pending.version != 1 {
                        return Err(io::Error::other("unsupported pending work version"));
                    }
                    pending
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => PendingFile {
                    version: 1,
                    items: Vec::new(),
                },
                Err(error) => return Err(error),
            };
            let (result, changed) = edit(&mut pending.items);
            if changed {
                if pending.items.is_empty() {
                    fs::remove_file(path)?;
                } else {
                    write(&directory, &path, &pending)?;
                }
                File::open(directory)?.sync_all()?;
            }
            Ok(result)
        })
        .await??)
    }
}

fn lock(directory: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .mode(0o600)
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(LOCK_NAME))?;
    file.lock()?;
    Ok(file)
}

fn write(directory: &Path, path: &Path, pending: &PendingFile) -> io::Result<()> {
    let temp = directory.join(TEMP_NAME);
    match fs::remove_file(&temp) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let result = (|| {
        let mut file = OpenOptions::new()
            .mode(0o600)
            .create_new(true)
            .write(true)
            .open(&temp)?;
        serde_json::to_writer(&mut file, pending)?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Temp;

    fn continuation(channel: &str, interrupted_tool: bool) -> PendingTurn {
        PendingTurn {
            space: channel.into(),
            topic_id: 1,
            tape: channel.into(),
            channel: channel.into(),
            saved_at: 1,
            kind: PendingTurnKind::Continue { interrupted_tool },
            tg_message_id: None,
            original_tg_message_id: None,
            telegram_sender_id: None,
            reply_to: None,
        }
    }

    #[tokio::test]
    async fn pending_work_serializes_hosts_and_claims_a_continuation_once() {
        let dir = Temp::new();
        let desktop = PendingWorkStore::new(dir.0.clone());
        let telegram = PendingWorkStore::new(dir.0.clone());
        let (first, second) = tokio::join!(
            desktop.append(vec![continuation("desktop", false)]),
            telegram.append(vec![continuation("telegram:2", false)]),
        );
        first.unwrap();
        second.unwrap();
        desktop
            .append(vec![continuation("desktop", true)])
            .await
            .unwrap();
        let (left, right) = tokio::join!(
            desktop.take_matching(|turn| turn.channel == "desktop"),
            telegram.take_matching(|turn| turn.channel == "desktop"),
        );
        let claimed: Vec<_> = left.unwrap().into_iter().chain(right.unwrap()).collect();
        assert_eq!(claimed.len(), 1);
        assert!(matches!(
            claimed[0].kind,
            PendingTurnKind::Continue {
                interrupted_tool: true
            }
        ));
        assert!(dir.0.join(FILE_NAME).exists());
        telegram
            .discard_matching(|turn| turn.channel == "telegram:2")
            .await
            .unwrap();
        assert!(!dir.0.join(FILE_NAME).exists());
    }
}
