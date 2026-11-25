//! OAuth clients and tokens of HTTP servers in `mcp-credentials.json`, keyed by issuer.

use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use rmcp::transport::auth::{
    AuthError, CredentialRefreshGuard, CredentialStore, StoredCredentials,
};
use serde::{Deserialize, Serialize};
use tokio::task;

use crate::files;

/// Format version of the credentials file. Any other version is ignored, never migrated.
const CREDENTIALS_VERSION: u32 = 1;

/// Servers by issuer, then by server name.
type Issuers = BTreeMap<String, BTreeMap<String, Entry>>;

/// The credentials file: for each authorization server, identified by its issuer, the client
/// Cortana registered or was given and the tokens it holds for each server.
///
/// Readers see whole files, since writes go through a rename. Writers lock a side file and
/// re-read first, so a running bot and `cortana mcp-login` can share the file. The file is
/// mode 0600 and its directory 0700.
pub(crate) struct Credentials {
    path: PathBuf,
}

/// One server's client and tokens at one issuer.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Entry {
    /// The MCP endpoint the tokens were issued for. Another URL needs a new login.
    pub url: String,
    /// The OAuth client, registered dynamically or configured.
    pub client_id: String,
    /// The secret a dynamic registration returned, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    /// The tokens; `None` after the authorization server rejected them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<StoredCredentials>,
}

impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Entry")
            .field("url", &self.url)
            .field("client_id", &self.client_id)
            .field("client_secret", &self.client_secret.as_ref().map(|_| "…"))
            .field("tokens", &self.tokens)
            .finish()
    }
}

#[derive(Serialize, Deserialize)]
struct Document {
    version: u32,
    issuers: Issuers,
}

impl Credentials {
    /// The credentials at `path`. Reads nothing until asked.
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// The issuer and entry stored for `server` at `url`. Blocks on a small file read.
    pub(crate) fn find(&self, server: &str, url: &str) -> io::Result<Option<(String, Entry)>> {
        Ok(read(&self.path)?.into_iter().find_map(|(issuer, servers)| {
            let entry = servers
                .get(server)
                .filter(|entry| entry.url == url)?
                .clone();
            Some((issuer, entry))
        }))
    }

    /// Whether `server` at `url` has tokens. Blocks on a small file read; a file that cannot
    /// be read counts as no tokens.
    pub(crate) fn has_tokens(&self, server: &str, url: &str) -> bool {
        matches!(self.find(server, url), Ok(Some((_, entry))) if entry.tokens.is_some())
    }

    /// The tokens of `server` at `issuer` as rmcp sees them. Every write keeps the client,
    /// and moves the server from any other issuer to this one.
    pub(crate) fn store(&self, issuer: String, server: String, entry: Entry) -> FileStore {
        FileStore {
            path: self.path.clone(),
            issuer,
            server,
            entry,
        }
    }
}

/// One server's slot in the credentials file, as rmcp's credential store.
///
/// `entry` holds the client to record with the tokens; its own `tokens` are ignored.
pub(crate) struct FileStore {
    path: PathBuf,
    issuer: String,
    server: String,
    entry: Entry,
}

impl FileStore {
    fn current(&self, issuers: &Issuers) -> Option<Entry> {
        let entry = issuers.get(&self.issuer)?.get(&self.server)?;
        (entry.url == self.entry.url).then(|| entry.clone())
    }

    /// Locks the file, replaces this server's entry with what `change` makes of it, and
    /// writes the result. `claim` also drops the server's entries at other issuers, since a
    /// server is logged in at one issuer at a time.
    async fn edit(
        &self,
        claim: bool,
        change: impl FnOnce(Option<Entry>) -> Option<Entry> + Send + 'static,
    ) -> Result<(), AuthError> {
        let path = self.path.clone();
        let issuer = self.issuer.clone();
        let server = self.server.clone();
        let url = self.entry.url.clone();
        task::spawn_blocking(move || {
            let _lock = lock(&path, ".lock")?;
            let mut issuers = read(&path)?;
            let current = issuers
                .get_mut(&issuer)
                .and_then(|servers| servers.remove(&server))
                .filter(|entry| entry.url == url);
            if claim {
                for servers in issuers.values_mut() {
                    servers.remove(&server);
                }
            }
            if let Some(entry) = change(current) {
                issuers.entry(issuer).or_default().insert(server, entry);
            }
            issuers.retain(|_, servers| !servers.is_empty());
            write(&path, &issuers)
        })
        .await
        .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?
        .map_err(store_error)
    }
}

#[async_trait]
impl CredentialStore for FileStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let path = self.path.clone();
        let issuers = task::spawn_blocking(move || read(&path))
            .await
            .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?
            .map_err(store_error)?;
        Ok(self.current(&issuers).and_then(|entry| entry.tokens))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let entry = Entry {
            tokens: Some(credentials),
            ..self.entry.clone()
        };
        self.edit(true, move |_| Some(entry)).await
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.edit(false, |current| {
            current.map(|entry| Entry {
                tokens: None,
                ..entry
            })
        })
        .await
    }

    /// Drops the rejected tokens so `/mcp` shows the server as logged out, unless a login
    /// has replaced them since.
    async fn on_refresh_token_rejected(
        &self,
        rejected: &StoredCredentials,
    ) -> Result<(), AuthError> {
        let rejected = serde_json::to_value(rejected).ok();
        self.edit(false, move |current| {
            current.map(|entry| {
                let tokens = entry
                    .tokens
                    .filter(|tokens| serde_json::to_value(tokens).ok() != rejected);
                Entry { tokens, ..entry }
            })
        })
        .await
    }

    /// Serializes refreshes across processes, so two of them never spend one refresh token.
    /// Its own side file, since `save` takes the write lock while this is held.
    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        let path = self.path.clone();
        let file = task::spawn_blocking(move || lock(&path, ".refresh.lock"))
            .await
            .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?
            .map_err(store_error)?;
        Ok(Some(CredentialRefreshGuard::new(file)))
    }
}

fn store_error(error: io::Error) -> AuthError {
    AuthError::CredentialStoreError(error.to_string())
}

/// Holds an exclusive lock on the side file `path` + `suffix` until the returned file drops.
fn lock(path: &Path, suffix: &str) -> io::Result<File> {
    files::create_private_parent(path)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(files::side_path(path, suffix))?;
    file.lock()?;
    Ok(file)
}

fn read(path: &Path) -> io::Result<Issuers> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Issuers::new()),
        Err(error) => return Err(error),
    };
    match serde_json::from_slice::<Document>(&bytes) {
        Ok(document) if document.version == CREDENTIALS_VERSION => Ok(document.issuers),
        Ok(document) => {
            tracing::warn!(
                path = %path.display(),
                version = document.version,
                "ignoring MCP credentials of another version"
            );
            Ok(Issuers::new())
        }
        // Only the position: serde_json messages can quote values, and these are secrets.
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                line = error.line(),
                column = error.column(),
                "ignoring unreadable MCP credentials"
            );
            Ok(Issuers::new())
        }
    }
}

fn write(path: &Path, issuers: &Issuers) -> io::Result<()> {
    #[derive(Serialize)]
    struct Borrowed<'a> {
        version: u32,
        issuers: &'a Issuers,
    }

    let bytes = serde_json::to_vec_pretty(&Borrowed {
        version: CREDENTIALS_VERSION,
        issuers,
    })?;
    files::create_private_parent(path)?;
    files::replace_private(path, &bytes)
}

#[cfg(test)]
#[path = "credentials_tests.rs"]
mod tests;
