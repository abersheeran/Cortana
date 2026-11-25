use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

use cortana_core::BoxError;
use serde::{Deserialize, Serialize};
use tokio::task;

use crate::{files, sites};

/// Format version of the approvals file. Any other version is discarded, never migrated.
const APPROVALS_VERSION: u32 = 1;

/// The owner's saved decisions in `mcp-approvals.json`.
///
/// Tool and resource approvals hold the approved definition hash. Site approvals apply to
/// one server and site regardless of tool definition. Edits lock a side file and re-read the
/// file first, so several handles or processes can share it.
pub(crate) struct Approvals {
    path: PathBuf,
    inner: Arc<RwLock<Document>>,
}

/// One "always allow" decision.
#[derive(Serialize, Deserialize)]
struct Record {
    hash: String,
    at: u64,
}

#[derive(Serialize, Deserialize)]
struct SiteRecord {
    at: u64,
}

#[derive(Serialize, Deserialize)]
struct Document {
    version: u32,
    tools: BTreeMap<String, Record>,
    #[serde(default)]
    sites: BTreeMap<String, SiteRecord>,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            version: APPROVALS_VERSION,
            tools: BTreeMap::new(),
            sites: BTreeMap::new(),
        }
    }
}

impl Approvals {
    /// Loads the approvals at `path`, creating its directory. A missing, unreadable JSON, or
    /// other-version file has no approvals, so the owner is asked again; only real I/O failures
    /// are errors.
    pub(crate) fn open(path: PathBuf) -> io::Result<Self> {
        files::create_parent(&path)?;
        let document = read(&path)?;
        Ok(Self {
            path,
            inner: Arc::new(RwLock::new(document)),
        })
    }

    /// Observe other processes' decisions before showing or relying on saved approvals.
    pub(crate) fn refresh(&self) {
        let mut current = self.inner.write().unwrap();
        *current = read(&self.path).unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read shared MCP approvals");
            Document::default()
        });
    }

    /// The approved definition hash for `key`.
    pub(crate) fn get(&self, key: &str) -> Option<String> {
        self.inner
            .read()
            .unwrap()
            .tools
            .get(key)
            .map(|record| record.hash.clone())
    }

    /// Records that the owner always allows `key` while its definition hashes to `hash`.
    pub(crate) async fn insert(&self, key: String, hash: String) -> Result<(), BoxError> {
        let record = Record { hash, at: now() };
        self.edit(move |document| {
            document.tools.insert(key, record);
            ((), true)
        })
        .await
    }

    /// Records that the owner allows calls on `site` and its matching subdomains on `server`.
    pub(crate) async fn insert_site(&self, server: &str, site: &str) -> Result<(), BoxError> {
        let key = format!("{server}/{site}");
        let record = SiteRecord { at: now() };
        self.edit(move |document| {
            document.sites.insert(key, record);
            ((), true)
        })
        .await
    }

    /// Whether an approved site on `server` covers `site`.
    pub(crate) fn allows_site(&self, server: &str, site: &str) -> bool {
        self.inner.read().unwrap().sites.keys().any(|key| {
            key.split_once('/')
                .is_some_and(|(name, approved)| name == server && sites::matches(site, approved))
        })
    }

    /// Removes the record for `key`, or every record for `None`. Returns the removed keys in
    /// sorted order; an unknown key removes nothing.
    pub(crate) async fn revoke(&self, key: Option<&str>) -> Result<Vec<String>, BoxError> {
        let key = key.map(str::to_owned);
        self.edit(move |document| {
            let removed = match key {
                Some(key) => {
                    let tool = document.tools.remove(&key);
                    let site = document.sites.remove(&key);
                    if tool.is_some() || site.is_some() {
                        vec![key]
                    } else {
                        Vec::new()
                    }
                }
                None => {
                    let mut keys = std::mem::take(&mut document.tools)
                        .into_keys()
                        .chain(std::mem::take(&mut document.sites).into_keys())
                        .collect::<Vec<_>>();
                    keys.sort_unstable();
                    keys
                }
            };
            let changed = !removed.is_empty();
            (removed, changed)
        })
        .await
    }

    /// Tool and resource approval keys in sorted order.
    pub(crate) fn keys(&self) -> Vec<String> {
        self.inner.read().unwrap().tools.keys().cloned().collect()
    }

    /// Site approval keys in sorted order.
    pub(crate) fn site_keys(&self) -> Vec<String> {
        self.inner.read().unwrap().sites.keys().cloned().collect()
    }

    /// Edits the latest document and publishes it while still holding the file lock.
    async fn edit<T: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut Document) -> (T, bool) + Send + 'static,
    ) -> Result<T, BoxError> {
        let path = self.path.clone();
        let inner = self.inner.clone();
        Ok(task::spawn_blocking(move || {
            let _lock = files::lock(&path)?;
            let mut document = read(&path)?;
            let (result, changed) = edit(&mut document);
            if changed {
                files::replace(&path, &serde_json::to_vec(&document)?)?;
            }
            *inner.write().unwrap() = document;
            io::Result::Ok(result)
        })
        .await??)
    }
}

fn read(path: &Path) -> io::Result<Document> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Document::default()),
        Err(error) => return Err(error),
    };
    match serde_json::from_slice::<Document>(&bytes) {
        Ok(document) if document.version == APPROVALS_VERSION => Ok(document),
        Ok(document) => {
            tracing::warn!(
                path = %path.display(),
                version = document.version,
                "ignoring MCP approvals of another version"
            );
            Ok(Document::default())
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "ignoring unreadable MCP approvals");
            Ok(Document::default())
        }
    }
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
