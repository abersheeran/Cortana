use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{sync::Mutex, task};

use crate::{config::Transport, files, names::hash64};

/// Format version of the catalog file. Any other version is discarded, never migrated.
pub(crate) const CATALOG_VERSION: u32 = 1;

/// Cached catalog of every server, as stored in `mcp-catalog.json`.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub(crate) struct Catalog {
    /// Always [`CATALOG_VERSION`] once loaded.
    pub version: u32,
    /// Entries keyed by server name.
    pub servers: BTreeMap<String, ServerEntry>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            version: CATALOG_VERSION,
            servers: BTreeMap::new(),
        }
    }
}

/// What the latest successful connection to one server reported.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub(crate) struct ServerEntry {
    /// [`config_hash`] of the transport the entry was fetched with.
    pub config_hash: String,
    /// When the entry was fetched, in milliseconds since the Unix epoch.
    pub fetched_at: u64,
    /// When the first of its lists to give a `ttlMs` expires, in milliseconds since the Unix
    /// epoch; absent when none gave one. The next use after it lists again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    /// Negotiated protocol version.
    pub protocol: Option<String>,
    /// The server's `serverInfo`.
    pub server_info: Option<Value>,
    /// The server's instructions.
    pub instructions: Option<String>,
    /// Complete MCP `Tool` objects as listed by the server.
    pub tools: Vec<Value>,
    /// Complete MCP `Prompt` objects, in the server's order. Empty when the server declares
    /// no prompts or the server's `prompts` setting is off.
    #[serde(default)]
    pub prompts: Vec<Value>,
    /// Complete MCP `ResourceTemplate` objects, in the server's order. Empty when the server
    /// declares no resources or the server's `resources` setting is off.
    #[serde(default)]
    pub resource_templates: Vec<Value>,
    /// Whether the latest listing returned at least one resource or resource template.
    pub has_resources: bool,
}

/// The catalog cache: read once on open, edited in memory, written on [`CatalogStore::flush`].
pub(crate) struct CatalogStore {
    path: Option<PathBuf>,
    inner: RwLock<Catalog>,
    /// Serializes flushes so they write the temporary file one at a time, in call order.
    writing: Arc<Mutex<()>>,
}

impl CatalogStore {
    /// Loads the catalog at `path`, creating its directory. A missing, unreadable JSON, or
    /// other-version file yields an empty catalog; only real I/O failures are errors.
    pub(crate) fn open(path: PathBuf) -> io::Result<Self> {
        files::create_parent(&path)?;
        let catalog = read(&path)?;
        Ok(Self {
            path: Some(path),
            inner: RwLock::new(catalog),
            writing: Arc::default(),
        })
    }

    /// Pure in-memory catalog that never reads or writes `mcp-catalog.json`.
    pub(crate) fn ephemeral() -> Self {
        Self {
            path: None,
            inner: RwLock::new(Catalog::default()),
            writing: Arc::default(),
        }
    }

    /// The cached entry of one server.
    pub(crate) fn get(&self, server: &str) -> Option<ServerEntry> {
        self.inner.read().unwrap().servers.get(server).cloned()
    }

    /// Replaces one server's entry in memory. Call [`CatalogStore::flush`] to persist it.
    pub(crate) fn put(&self, server: &str, entry: ServerEntry) {
        self.inner
            .write()
            .unwrap()
            .servers
            .insert(server.to_owned(), entry);
    }

    /// A copy of the whole catalog.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Catalog {
        self.inner.read().unwrap().clone()
    }

    /// Whether the server's entry is missing or was fetched with a different transport.
    pub(crate) fn is_stale(&self, server: &str, config_hash: &str) -> bool {
        self.inner
            .read()
            .unwrap()
            .servers
            .get(server)
            .is_none_or(|entry| entry.config_hash != config_hash)
    }

    /// Publishes this server's entry without replacing other processes' entries.
    pub(crate) async fn flush(&self, server: &str) -> io::Result<()> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        // The guard moves into the blocking task, so a cancelled flush still holds it until
        // its write finishes.
        let guard = self.writing.clone().lock_owned().await;
        let Some(entry) = self.get(server) else {
            return Ok(());
        };
        let server = server.to_owned();
        task::spawn_blocking(move || {
            let _guard = guard;
            let _lock = files::lock(&path)?;
            let mut catalog = read(&path)?;
            if catalog
                .servers
                .get(&server)
                .is_some_and(|saved| saved.fetched_at > entry.fetched_at)
            {
                return Ok(());
            }
            catalog.servers.insert(server, entry);
            files::replace(&path, &serde_json::to_vec(&catalog)?)
        })
        .await
        .map_err(io::Error::other)?
    }
}

fn file_stamp(path: &Path) -> Option<(u64, u128)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some((meta.len(), modified))
}

type FileStamp = (u64, u128);
type ScriptStamp = (usize, u64, u128, Option<FileStamp>);

fn script_stamps(args: &[String], cwd: Option<&Path>) -> Vec<ScriptStamp> {
    args.iter()
        .enumerate()
        .filter_map(|(idx, arg)| {
            let path = Path::new(arg);
            let ext = path.extension()?.to_str()?;
            if !ext.eq_ignore_ascii_case("js")
                && !ext.eq_ignore_ascii_case("mjs")
                && !ext.eq_ignore_ascii_case("cjs")
            {
                return None;
            }
            let full = if path.is_relative() {
                cwd.map_or_else(|| path.to_path_buf(), |base| base.join(path))
            } else {
                path.to_path_buf()
            };
            let (len, modified) = file_stamp(&full)?;
            // Multi-file TypeScript builds (like browser-mcp dist/cli.js + dist/tools.js)
            // may update sibling modules without changing cli.js itself.
            let sibling_tools = full
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("cli.js"))
                .then(|| file_stamp(&full.with_file_name("tools.js")))
                .flatten();
            Some((idx, len, modified, sibling_tools))
        })
        .collect()
}

/// Stable hash of the transport's shape: command, arguments (plus local JS entrypoint file
/// metadata when present) for stdio, and the URL for HTTP. Never includes environment or
/// header values, which may be secrets.
pub(crate) fn config_hash(transport: &Transport) -> String {
    let shape = match transport {
        Transport::Stdio {
            command, args, cwd, ..
        } => {
            let stamps = script_stamps(args, cwd.as_deref());
            if stamps.is_empty() {
                json!(["stdio", command.to_string_lossy(), args])
            } else {
                json!(["stdio", command.to_string_lossy(), args, stamps])
            }
        }
        Transport::Http { url, .. } => json!(["http", url]),
    };
    hash64(&shape.to_string())
}

fn read(path: &Path) -> io::Result<Catalog> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Catalog::default()),
        Err(error) => return Err(error),
    };
    match serde_json::from_slice::<Catalog>(&bytes) {
        Ok(catalog) if catalog.version == CATALOG_VERSION => Ok(catalog),
        Ok(catalog) => {
            tracing::debug!(
                path = %path.display(),
                version = catalog.version,
                "discarding MCP catalog of another version"
            );
            Ok(Catalog::default())
        }
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "discarding unreadable MCP catalog");
            Ok(Catalog::default())
        }
    }
}

#[cfg(test)]
#[path = "catalog_tests.rs"]
mod tests;
