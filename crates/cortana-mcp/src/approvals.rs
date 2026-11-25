use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::RwLock,
    time::{SystemTime, UNIX_EPOCH},
};

use cortana_core::BoxError;
use serde::{Deserialize, Serialize};
use tokio::task;

use crate::files;

/// Format version of the approvals file. Any other version is discarded, never migrated.
const APPROVALS_VERSION: u32 = 1;

type Records = BTreeMap<String, Record>;

/// The owner's "always allow" decisions in `mcp-approvals.json`.
///
/// Each key is a tool identifier or a resource key, and each record holds the definition
/// hash the owner approved. A caller whose current hash differs treats the record as absent.
/// Edits lock a side file and re-read the file first, so several handles or processes can
/// share it.
pub(crate) struct Approvals {
    path: PathBuf,
    inner: RwLock<Records>,
}

/// One "always allow" decision.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Record {
    /// Definition hash the owner approved.
    pub hash: String,
    /// When the owner approved, in milliseconds since the Unix epoch.
    pub at: u64,
}

#[derive(Deserialize)]
struct Document {
    version: u32,
    tools: Records,
}

impl Approvals {
    /// Loads the approvals at `path`, creating its directory. A missing, unreadable JSON, or
    /// other-version file has no approvals, so the owner is asked again; only real I/O failures
    /// are errors.
    pub(crate) fn open(path: PathBuf) -> io::Result<Self> {
        files::create_parent(&path)?;
        let records = read(&path)?;
        Ok(Self {
            path,
            inner: RwLock::new(records),
        })
    }

    /// The approved definition hash for `key`.
    pub(crate) fn get(&self, key: &str) -> Option<String> {
        self.inner
            .read()
            .unwrap()
            .get(key)
            .map(|record| record.hash.clone())
    }

    /// Records that the owner always allows `key` while its definition hashes to `hash`.
    pub(crate) async fn insert(&self, key: String, hash: String) -> Result<(), BoxError> {
        let path = self.path.clone();
        let record = Record { hash, at: now() };
        let records = task::spawn_blocking(move || {
            let _lock = lock(&path)?;
            let mut records = read(&path)?;
            records.insert(key, record);
            write(&path, &records)?;
            io::Result::Ok(records)
        })
        .await??;
        *self.inner.write().unwrap() = records;
        Ok(())
    }

    /// Removes the record for `key`, or every record for `None`. Returns the removed keys in
    /// sorted order; an unknown key removes nothing.
    pub(crate) async fn revoke(&self, key: Option<&str>) -> Result<Vec<String>, BoxError> {
        let path = self.path.clone();
        let key = key.map(str::to_owned);
        let (records, removed) = task::spawn_blocking(move || {
            let _lock = lock(&path)?;
            let mut records = read(&path)?;
            let removed = match key {
                Some(key) => records
                    .remove_entry(&key)
                    .map(|(key, _)| vec![key])
                    .unwrap_or_default(),
                None => std::mem::take(&mut records).into_keys().collect(),
            };
            if !removed.is_empty() {
                write(&path, &records)?;
            }
            io::Result::Ok((records, removed))
        })
        .await??;
        *self.inner.write().unwrap() = records;
        Ok(removed)
    }

    /// Every approved key in sorted order.
    pub(crate) fn keys(&self) -> Vec<String> {
        self.inner.read().unwrap().keys().cloned().collect()
    }
}

/// Holds an exclusive lock on the side file `path.lock` until the returned file drops.
fn lock(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(files::side_path(path, ".lock"))?;
    file.lock()?;
    Ok(file)
}

fn read(path: &Path) -> io::Result<Records> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Records::new()),
        Err(error) => return Err(error),
    };
    match serde_json::from_slice::<Document>(&bytes) {
        Ok(document) if document.version == APPROVALS_VERSION => Ok(document.tools),
        Ok(document) => {
            tracing::warn!(
                path = %path.display(),
                version = document.version,
                "ignoring MCP approvals of another version"
            );
            Ok(Records::new())
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "ignoring unreadable MCP approvals");
            Ok(Records::new())
        }
    }
}

fn write(path: &Path, records: &Records) -> io::Result<()> {
    #[derive(Serialize)]
    struct Borrowed<'a> {
        version: u32,
        tools: &'a Records,
    }

    let bytes = serde_json::to_vec(&Borrowed {
        version: APPROVALS_VERSION,
        tools: records,
    })?;
    files::replace(path, &bytes)
}

fn now() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[path = "approvals_tests.rs"]
mod tests;
