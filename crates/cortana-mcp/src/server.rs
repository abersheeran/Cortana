//! Per-server connection state: lazy connect, backoff, idle close, and a status for `/mcp`.

mod isolation;
pub(crate) mod network;

use std::{
    collections::HashMap,
    future::Future,
    mem,
    ops::Deref,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cortana_core::BoxError;
use rmcp::model::{
    CallToolResponse, CallToolResult, ContentBlock, GetPromptResponse, ReadResourceResponse,
    Resource,
};
use serde_json::{Map, Value};
use tokio::{
    sync::{Mutex, MutexGuard, OwnedMutexGuard},
    time::{self, Instant},
};

use crate::{
    catalog::{self, CatalogStore, ServerEntry},
    config::{HttpAuth, ServerConfig, Transport},
    connect::{self, Changes, ConnectError, Connection, Connector, Fetched, PeerInfo},
    glob,
    inspect::Snapshot,
    sites, stdio,
    tabs::{self, Call, CloseTarget, MultiCall, Reuse, TabOwner, TabState},
    tools,
};

pub(crate) const DETACH_NOTE: &str = "\n### Note\nEdge 扩展调试器已脱离，原标签页从工具视图消失，页面和弹窗很可能仍留在 Edge 中。禁止循环调用 browser_tabs(action=\"new\") 重复开页。请先用 browser_tabs(action=\"list\") 核对，或直接告知主人处理。";

/// Longest wait between connection attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// How long an idle or lost connection has to close cleanly.
/// Exceeds `rmcp`'s 3 s child-drop grace so graceful stdio teardown completes
/// before process-group fallback termination fires.
const CLOSE_GRACE: Duration = Duration::from_secs(4);
/// Most resources taken from one server's `resources/list`, across pages.
pub(crate) const MAX_RESOURCES: usize = 200;

/// Where a server's single connection stands.
enum State {
    /// Not connected; the next use connects.
    Idle,
    /// Connected and listed.
    Ready(Ready),
    /// The last attempt failed, or the connection broke; no retry before `retry_at`.
    Failed(Failure),
}

struct Ready {
    conn: Arc<dyn Connection>,
    usage: Arc<StdMutex<Usage>>,
}

impl Ready {
    fn guard(&self) -> Guard {
        self.hold(false)
    }

    fn housekeeping_guard(&self) -> Guard {
        self.hold(true)
    }

    fn hold(&self, preserve_idle: bool) -> Guard {
        let mut usage = self.usage.lock().unwrap();
        usage.in_flight += 1;
        if !preserve_idle {
            usage.last_used = Instant::now();
        }
        Guard {
            conn: self.conn.clone(),
            usage: self.usage.clone(),
            preserve_idle,
        }
    }
}

struct Failure {
    message: String,
    stderr: String,
    /// The server refused the credentials, or there were none, so only the owner can fix it.
    denied: bool,
    attempts: u32,
    retry_at: Instant,
}

/// Uses of one connection, shared with its guards so they can release it without the state
/// lock.
struct Usage {
    flights: isolation::Flights,
    in_flight: usize,
    last_used: Instant,
    /// The last page reported by this connection, for servers with site approvals.
    page: Option<String>,
    /// Playwright tab ownership on this connection.
    tabs: TabState,
    page_epoch: u64,
    snapshot: Snapshot,
}

impl Usage {
    /// How long the connection has been unused, or `None` while a call is in flight.
    fn idle(&self, now: Instant) -> Option<Duration> {
        (self.in_flight == 0).then(|| now.saturating_duration_since(self.last_used))
    }
}

/// Pins a connection in use. Only regular requests restart the idle timer.
pub(crate) struct Guard {
    conn: Arc<dyn Connection>,
    usage: Arc<StdMutex<Usage>>,
    preserve_idle: bool,
}

/// Serializes page-sensitive calls and pins a ready connection from the time a call arrives.
pub(crate) struct SiteCall<'a> {
    _serial: Option<MutexGuard<'a, ()>>,
    _tab: Option<TabLock<'a>>,
    _activity: Option<Guard>,
}

/// One tab stripe. Remove it only after releasing the guard, and only if
/// no waiter or new caller has retained its Arc.
pub(crate) struct TabLock<'a> {
    server: &'a Server,
    id: String,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for TabLock<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut locks = self.server.tab_locks.lock().unwrap();
        if locks
            .get(&self.id)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            locks.remove(&self.id);
        }
    }
}

/// Weak identity keeps a reconnect from passing a stale page check without pinning the server.
pub(crate) struct PageStamp {
    conn: std::sync::Weak<StdMutex<Usage>>,
    epoch: u64,
    tab_id: Option<String>,
    page: Option<String>,
}

impl Guard {
    /// Whether this connection uses stable tab IDs.
    pub(crate) fn supports_tab_id(&self) -> bool {
        self.usage.lock().unwrap().tabs.multi.is_some()
    }

    /// The reported URL for this tab, or the legacy current page.
    pub(crate) fn page_for(&self, tab_id: Option<&str>) -> Option<String> {
        let usage = self.usage.lock().unwrap();
        match &usage.tabs.multi {
            Some(tabs) => tabs
                .slot(tab_id)
                .filter(|t| !t.uncertain && !t.url.is_empty())
                .map(|t| t.url.clone()),
            None => usage.page.clone(),
        }
    }

    /// Cached inspection evidence never crosses tab boundaries.
    pub(crate) fn snapshot_for(&self, tab_id: Option<&str>) -> Snapshot {
        let usage = self.usage.lock().unwrap();
        match &usage.tabs.multi {
            Some(tabs) => tabs
                .slot(tab_id)
                .map(|t| t.snapshot.clone())
                .unwrap_or_default(),
            None => usage.snapshot.clone(),
        }
    }

    /// Capture the connection, epoch and URL together before leaving the lock.
    pub(crate) fn stamp_for(&self, tab_id: Option<&str>) -> PageStamp {
        let usage = self.usage.lock().unwrap();
        let (epoch, page) = match (&usage.tabs.multi, tab_id) {
            (Some(tabs), Some(id)) => tabs
                .slot(Some(id))
                .map_or((0, None), |tab| (tab.page_epoch, Some(tab.url.clone()))),
            _ => (usage.page_epoch, usage.page.clone()),
        };
        PageStamp {
            conn: Arc::downgrade(&self.usage),
            epoch,
            page,
            tab_id: tab_id
                .filter(|_| usage.tabs.multi.is_some())
                .map(str::to_owned),
        }
    }

    pub(crate) fn unchanged(&self, stamp: &PageStamp) -> bool {
        if !stamp.conn.ptr_eq(&Arc::downgrade(&self.usage)) {
            return false;
        }
        let usage = self.usage.lock().unwrap();
        if let Some(id) = &stamp.tab_id {
            let Some(tabs) = &usage.tabs.multi else {
                return false;
            };
            if tabs.detached_tab_ids.contains(id) {
                return false;
            }
            return match tabs.tabs_by_id.get(id) {
                Some(tab) => tab.page_epoch == stamp.epoch && stamp.page.as_ref() == Some(&tab.url),
                None => stamp.page.is_none(),
            };
        }
        stamp.epoch == usage.page_epoch && stamp.page == usage.page
    }

    /// A detach remains attributable to the original tab across sibling calls.
    pub(crate) fn just_detached_tab(&self, id: Option<&str>) -> bool {
        let usage = self.usage.lock().unwrap();
        match &usage.tabs.multi {
            Some(tabs) => id.is_some_and(|id| tabs.detached_tab_ids.contains(id)),
            None => usage.tabs.just_detached,
        }
    }

    /// Start tracking a stable-ID request, including internal inspection and cleanup.
    pub(crate) fn begin_multi<'a>(
        &self,
        name: &str,
        args: &Map<String, Value>,
        owner: Option<&'a TabOwner>,
    ) -> Option<MultiCall<'a>> {
        self.usage
            .lock()
            .unwrap()
            .tabs
            .multi
            .as_mut()
            .map(|tabs| tabs.begin(name, args, owner))
    }

    /// Merge a completed stable-ID response atomically with any ownership changes.
    pub(crate) fn observe_multi(&self, call: &MultiCall<'_>, result: &CallToolResult) -> bool {
        call.observe(&mut self.usage.lock().unwrap().tabs, result)
    }

    /// Takes the authorized page while a browser call may change it.
    pub(crate) fn take_page(&self) -> Option<String> {
        self.usage.lock().unwrap().page.take()
    }

    /// Updates the page and tab state from a completed browser call.
    pub(crate) fn observe_tabs(
        &self,
        tool: &str,
        call: Call,
        result: &CallToolResult,
        owner: Option<&TabOwner>,
        requested_url: Option<&str>,
        previous_page: Option<String>,
    ) -> bool {
        let mut usage = self.usage.lock().unwrap();
        let previous_index = usage.tabs.current_index();
        let (page, reported_tabs) =
            usage
                .tabs
                .observe_with_owner(tool, call, result, owner, requested_url, previous_page);
        let index = usage.tabs.current_index();
        let invalidate = usage.tabs.just_detached
            || previous_index != index
            || usage.snapshot.page != page
            || !(matches!(call, Call::List | Call::FailedNewProbe)
                || matches!(
                    tool,
                    "browser_snapshot"
                        | "browser_take_screenshot"
                        | "browser_console_messages"
                        | "browser_network_requests"
                        | "browser_find"
                ));
        if invalidate {
            usage.page_epoch = usage.page_epoch.saturating_add(1);
        }
        usage
            .snapshot
            .update(&result.content, page.clone(), index, invalidate);
        usage.page = page;
        reported_tabs
    }

    pub(crate) fn just_detached(&self) -> bool {
        self.usage.lock().unwrap().tabs.just_detached
    }

    /// The tab state of this connection.
    pub(crate) fn tabs(&self) -> TabState {
        self.usage.lock().unwrap().tabs.clone()
    }

    /// Claims this connection's startup blank for the tape.
    pub(crate) fn claim_lone_blank(&self, owner: Option<&TabOwner>) -> bool {
        self.usage
            .lock()
            .unwrap()
            .tabs
            .claim_lone_blank_for_owner(owner)
    }

    /// Forgets failed cleanup targets on this connection.
    pub(crate) fn forget_tabs(&self, target: Option<&str>) {
        self.usage.lock().unwrap().tabs.forget(target);
    }
}

impl Deref for Guard {
    type Target = dyn Connection;

    fn deref(&self) -> &Self::Target {
        &*self.conn
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut usage = self.usage.lock().unwrap();
        usage.in_flight -= 1;
        if usage.in_flight == 0
            && let Some(tabs) = &mut usage.tabs.multi
        {
            tabs.removed.clear();
        }
        if !self.preserve_idle {
            usage.last_used = Instant::now();
        }
    }
}

/// A point-in-time view of a server for `/mcp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StatusSnapshot {
    /// `idle`, `connecting`, `ready`, or `failed`.
    pub state: &'static str,
    /// Tools in the latest listing, live or cached.
    pub tools: usize,
    /// Negotiated protocol version while connected.
    pub protocol: Option<String>,
    /// Why the server is failed.
    pub last_error: Option<String>,
    /// Whether the server is failed because it refused the credentials or there were none.
    pub denied: bool,
    /// Time until the next connection attempt is allowed.
    pub retry_in: Option<Duration>,
    /// How long an open connection has been unused; `None` while a call is in flight.
    pub idle: Option<Duration>,
    /// When the latest listing was fetched, in milliseconds since the Unix epoch.
    pub fetched_at: Option<u64>,
    /// The server said a list changed since the latest listing, so the next use lists again.
    pub changed: bool,
    /// The `ttlMs` of a list in the latest listing has run out, so the next use lists again.
    pub expired: bool,
}

/// The latest `resources/list` of one server, capped at [`MAX_RESOURCES`].
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ResourceListing {
    /// The listed resources, in the server's order.
    pub resources: Vec<Resource>,
    /// The cap cut the listing short while the server had more.
    pub truncated: bool,
}

/// What a request bounded by `call_timeout` does, for its error messages.
#[derive(Clone, Copy)]
enum Request<'a> {
    /// `tools/call` of this tool, which may have side effects.
    Call(&'a str),
    /// `resources/read` of this URI.
    Read(&'a str),
    /// `prompts/get` of this prompt.
    Prompt(&'a str),
    /// `resources/list`.
    List,
    /// Listing the catalog again on an open connection, bounded by `startup_timeout`.
    Catalog,
}

/// What [`Server::status`] reads, kept apart from the connection lock.
struct Status {
    state: &'static str,
    tools: usize,
    supports_tab_id: bool,
    protocol: Option<String>,
    last_error: Option<String>,
    denied: bool,
    retry_at: Option<Instant>,
    usage: Option<Arc<StdMutex<Usage>>>,
    fetched_at: Option<u64>,
    /// [`Changes::count`] when the latest listing started; a higher count means a list
    /// changed since.
    seen: u64,
    /// When the first list of the latest listing to give a `ttlMs` expires.
    expires: Option<Instant>,
}

/// One configured server and its connection.
pub(crate) struct Server {
    pub(crate) config: ServerConfig,
    /// With `sites`, keeps another tool call from changing the page between the decision and
    /// the dispatch of a call.
    site_calls: Option<Mutex<()>>,
    // Only new_tab_reuse_lock -> one tab lock is allowed. A page call never
    // takes the creation lock, and lists never take either lock.
    tab_locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
    new_tab_reuse_lock: Mutex<()>,
    pub(crate) tab_runs: tabs::Runs,
    catalog: Arc<CatalogStore>,
    connector: Arc<dyn Connector>,
    /// Held across a connect, so concurrent first uses share one connection.
    state: Mutex<State>,
    /// Never held across an await, so status never waits for a connect.
    status: StdMutex<Status>,
    /// The latest resource listing in this process; never cached on disk.
    resources: StdMutex<Option<Arc<ResourceListing>>>,
    /// The server's list-changed notifications, across its connections.
    changes: Changes,
    /// Held across a refresh, so concurrent uses of an out-of-date catalog list it once.
    refreshing: Mutex<()>,
}

fn declares_tab_id(config: &ServerConfig, entry: &ServerEntry) -> bool {
    config.sites
        && entry.tools.iter().any(|tool| {
            tool["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("browser_"))
                && tool["inputSchema"]["properties"].get("tabId").is_some()
        })
}

impl Server {
    /// A server that has not connected. Only reads the catalog cache.
    pub(crate) fn new(
        config: ServerConfig,
        catalog: Arc<CatalogStore>,
        connector: Arc<dyn Connector>,
    ) -> Self {
        let hash = catalog::config_hash(&config.transport);
        let cached = catalog
            .get(config.name.as_ref())
            .filter(|entry| entry.config_hash == hash);
        let status = Status {
            state: "idle",
            supports_tab_id: cached
                .as_ref()
                .is_some_and(|entry| declares_tab_id(&config, entry)),
            tools: cached.as_ref().map_or(0, |entry| entry.tools.len()),
            protocol: None,
            last_error: None,
            denied: false,
            retry_at: None,
            usage: None,
            fetched_at: cached.as_ref().map(|entry| entry.fetched_at),
            seen: 0,
            expires: cached
                .as_ref()
                .and_then(|entry| deadline(entry, unix_millis())),
        };
        Self {
            tab_runs: tabs::Runs::default(),
            tab_locks: StdMutex::default(),
            new_tab_reuse_lock: Mutex::new(()),
            site_calls: config.sites.then(|| Mutex::new(())),
            config,
            catalog,
            connector,
            state: Mutex::new(State::Idle),
            status: StdMutex::new(status),
            resources: StdMutex::default(),
            changes: Changes::default(),
            refreshing: Mutex::new(()),
        }
    }

    /// Cached catalog entry from this server's own catalog store (file-backed for primary
    /// servers, pure in-memory for isolated browser companions).
    pub(crate) fn entry(&self) -> Option<ServerEntry> {
        let hash = catalog::config_hash(&self.config.transport);
        self.catalog
            .get(self.config.name.as_ref())
            .filter(|entry| entry.config_hash == hash)
    }

    /// Whether this server's own catalog covers its current transport.
    pub(crate) fn is_discovered(&self) -> bool {
        let hash = catalog::config_hash(&self.config.transport);
        !self.catalog.is_stale(self.config.name.as_ref(), &hash)
    }

    /// Whether this server is an isolated browser companion (ephemeral catalog + scrubbed env).
    pub(crate) fn is_companion(&self) -> bool {
        self.config.scrub_extension_env
    }

    fn tab_state(&self, stable: bool) -> TabState {
        let mut state = TabState::new(stable);
        if let Some(tabs) = &mut state.multi {
            tabs.hidden_only = self.shared_background();
        }
        state
    }

    /// Whether this server uses Playwright extension mode for its browser window.
    pub(crate) fn uses_extension_window(&self) -> bool {
        !self.config.scrub_extension_env && stdio::is_playwright_extension(&self.config)
    }

    pub(crate) fn can_call_internally(&self, tool: &str) -> bool {
        self.config.allows_tool(tool)
            && !self
                .config
                .policy
                .ask
                .iter()
                .any(|p| glob::matches(p, tool))
            && self
                .catalog
                .get(self.config.name.as_ref())
                .is_some_and(|entry| {
                    entry.config_hash == catalog::config_hash(&self.config.transport)
                        && tools::listing(&self.config, &entry)
                            .tools
                            .iter()
                            .any(|listed| listed.name == tool)
                })
    }

    /// The open connection, connecting first if needed.
    ///
    /// Connecting starts the server, negotiates, lists its tools within `startup_timeout`,
    /// and writes them to the catalog cache. While a failed server backs off, this fails at
    /// once without connecting.
    pub(crate) async fn ensure_ready(&self) -> Result<Guard, BoxError> {
        let mut state = self.state.lock().await;
        let now = Instant::now();
        let attempts = match &*state {
            State::Ready(ready) => return Ok(ready.guard()),
            State::Failed(failure) if now < failure.retry_at => {
                return Err(self.unavailable(failure, now).into());
            }
            State::Failed(failure) => failure.attempts,
            State::Idle => 0,
        };
        let _connecting = self.connecting();
        let started = Instant::now();
        let generation = self.changes.count();
        match self.connect().await {
            Ok((conn, entry)) => {
                tracing::info!(
                    server = %self.config.name,
                    protocol = entry.protocol.as_deref().unwrap_or("unknown"),
                    tools = entry.tools.len(),
                    duration_ms = started.elapsed().as_millis(),
                    "connected to MCP server"
                );
                let ready = Ready {
                    conn: Arc::from(conn),
                    usage: Arc::new(StdMutex::new(Usage {
                        flights: Default::default(),
                        in_flight: 0,
                        last_used: Instant::now(),
                        page: None,
                        tabs: self.tab_state(declares_tab_id(&self.config, &entry)),
                        page_epoch: 0,
                        snapshot: Snapshot::default(),
                    })),
                };
                let guard = ready.guard();
                self.show_ready(&entry, &ready.usage, generation);
                self.catalog.put(self.config.name.as_ref(), entry);
                *state = State::Ready(ready);
                drop(state);
                if let Err(error) = self.catalog.flush(self.config.name.as_ref()).await {
                    tracing::warn!(
                        server = %self.config.name,
                        %error,
                        "cannot write the MCP catalog"
                    );
                }
                Ok(guard)
            }
            Err(error) => {
                let attempts = attempts.saturating_add(1);
                let now = Instant::now();
                tracing::warn!(
                    server = %self.config.name,
                    attempts,
                    error = %error.message,
                    duration_ms = started.elapsed().as_millis(),
                    "cannot connect to MCP server"
                );
                let failure = Failure {
                    message: error.message,
                    stderr: error.stderr,
                    denied: error.denied,
                    attempts,
                    retry_at: now + backoff(attempts),
                };
                let message = self.unavailable(&failure, now);
                self.show_failed(&failure);
                *state = State::Failed(failure);
                Err(message.into())
            }
        }
    }

    /// Whether the server said a list changed, or a list's `ttlMs` ran out, since the
    /// latest listing.
    pub(crate) fn needs_refresh(&self) -> bool {
        let status = self.status.lock().unwrap();
        self.changed(&status) || expired(&status)
    }

    /// Lists the catalog again if [`Server::needs_refresh`]: on the open connection, or by
    /// connecting. Concurrent callers share one refresh.
    ///
    /// A failure keeps the cached entry, which stays out of date so a later use tries again,
    /// and is only logged. A timeout, a lost connection, or refused credentials close the
    /// connection as a failed call does, so a failed server does not retry before its
    /// backoff ends.
    pub(crate) async fn refresh(&self) {
        if !self.needs_refresh() {
            return;
        }
        let _refreshing = self.refreshing.lock().await;
        if !self.needs_refresh() {
            return;
        }
        let open = match &*self.state.lock().await {
            State::Ready(ready) => Some(ready.guard()),
            State::Idle | State::Failed(_) => None,
        };
        let server = &self.config.name;
        let Some(conn) = open else {
            // Connecting lists everything into the catalog.
            if let Err(error) = self.ensure_ready().await {
                tracing::warn!(
                    server = %server,
                    %error,
                    "cannot refresh the MCP catalog; keeping the cached one"
                );
            }
            return;
        };
        let generation = self.changes.count();
        match self
            .bounded(&conn, Request::Catalog, self.list(&*conn))
            .await
        {
            Ok(entry) => {
                tracing::info!(
                    server = %server,
                    tools = entry.tools.len(),
                    "refreshed the MCP catalog"
                );
                self.show_listed(&entry, generation);
                self.catalog.put(server.as_ref(), entry);
                if let Err(error) = self.catalog.flush(server.as_ref()).await {
                    tracing::warn!(server = %server, %error, "cannot write the MCP catalog");
                }
            }
            Err(error) => {
                tracing::warn!(
                    server = %server,
                    %error,
                    "cannot refresh the MCP catalog; keeping the cached one"
                );
            }
        }
    }

    /// Acquires the site-call lock for housekeeping without recording activity.
    pub(crate) async fn serialize_call(&self) -> Option<MutexGuard<'_, ()>> {
        match &self.site_calls {
            Some(calls) => Some(calls.lock().await),
            None => None,
        }
    }

    /// The most recent live listing takes precedence over the startup cache.
    pub(crate) fn supports_tab_id(&self) -> bool {
        self.status.lock().unwrap().supports_tab_id
    }

    /// Pin a stripe before waiting for it, without holding the map across await.
    pub(crate) async fn lock_tab(&self, id: &str) -> TabLock<'_> {
        let lock = self
            .tab_locks
            .lock()
            .unwrap()
            .entry(id.into())
            .or_default()
            .clone();
        TabLock {
            server: self,
            id: id.into(),
            guard: Some(lock.lock_owned().await),
        }
    }

    /// Serialize a legacy page, one stable tab, or the creation/reuse decision.
    pub(crate) async fn serialize_tool_call_for(
        &self,
        tool: &str,
        args: &Map<String, Value>,
    ) -> Option<SiteCall<'_>> {
        let calls = self.site_calls.as_ref()?;
        let activity = self.ready_browser().await;
        let (serial, tab) = if !self.supports_tab_id() {
            (Some(calls.lock().await), None)
        } else if matches!(Call::new(tool, args), Call::New) {
            (Some(self.new_tab_reuse_lock.lock().await), None)
        } else {
            (
                None,
                Some(self.lock_tab(tabs::target_tab_id(tool, args)?).await),
            )
        };
        Some(SiteCall {
            _serial: serial,
            _tab: tab,
            _activity: activity,
        })
    }

    /// Checks tab housekeeping for one tape.
    #[cfg(test)]
    pub(crate) fn is_safe_tab_call(
        &self,
        tool: &str,
        args: &Map<String, Value>,
        tape: &str,
    ) -> bool {
        self.is_safe_tab_call_for_owner(tool, args, &TabOwner::new(tape, None))
    }

    /// Checks a tab housekeeping call for a tape or its logical conversation thread.
    pub(crate) fn is_safe_tab_call_for_owner(
        &self,
        tool: &str,
        args: &Map<String, Value>,
        owner: &TabOwner,
    ) -> bool {
        if !self.config.sites || tool != tabs::BROWSER_TABS {
            return false;
        }
        match Call::new(tool, args) {
            Call::List => true,
            Call::Select(Some(_)) => !self.supports_tab_id(),
            Call::New => tabs::url_argument(args).is_none(),
            Call::Close(target) => {
                let status = self.status.lock().unwrap();
                status.state == "ready"
                    && status.usage.as_ref().is_some_and(|usage| {
                        let usage = usage.lock().unwrap();
                        match &usage.tabs.multi {
                            Some(tabs) => tabs
                                .slot(tabs::target_tab_id(tool, args))
                                .is_some_and(|tab| tab.owned_by(owner)),
                            None => usage.tabs.owns_for_close(
                                target,
                                &owner.tape,
                                owner.thread.as_deref(),
                            ),
                        }
                    })
            }
            _ => false,
        }
    }

    /// Checks for owned tabs without waiting on the connection or site-call lock.
    pub(crate) fn has_owned_tabs(&self, target: Option<&str>) -> bool {
        let status = self.status.lock().unwrap();
        status.state == "ready"
            && status
                .usage
                .as_ref()
                .is_some_and(|usage| usage.lock().unwrap().tabs.has_owned(target))
    }

    /// Pins a ready connection with matching tabs without restarting its idle timer.
    pub(crate) async fn ready_with_owned_tabs(&self, target: Option<&str>) -> Option<Guard> {
        let state = self.state.lock().await;
        let State::Ready(ready) = &*state else {
            return None;
        };
        let owned = ready.usage.lock().unwrap().tabs.has_owned(target);
        owned.then(|| ready.housekeeping_guard())
    }

    /// Pins a ready connection with a tab owned by the tape or its logical thread.
    pub(crate) async fn ready_with_owner_tabs(&self, owner: &TabOwner) -> Option<Guard> {
        let state = self.state.lock().await;
        let State::Ready(ready) = &*state else {
            return None;
        };
        let owned = {
            let usage = ready.usage.lock().unwrap();
            usage.tabs.has_owned(Some(&owner.tape))
                || usage.tabs.has_owned_thread(owner.thread.as_deref())
        };
        owned.then(|| ready.housekeeping_guard())
    }

    pub(crate) fn clear_detached_tabs(&self, tape: &str, thread: Option<&str>) {
        if self.config.sites
            && let Some(usage) = &self.status.lock().unwrap().usage
        {
            usage.lock().unwrap().tabs.clear_detached(tape, thread);
        }
    }

    async fn select_tab(
        &self,
        conn: &Guard,
        index: usize,
        owner: Option<&TabOwner>,
    ) -> Result<CallToolResponse, BoxError> {
        self.call_browser_tool(
            conn,
            tabs::BROWSER_TABS,
            Map::from_iter([
                ("action".into(), Value::from("select")),
                ("index".into(), Value::from(index)),
            ]),
            Call::Select(Some(index)),
            owner,
        )
        .await
        .map(|(response, _)| response)
    }

    /// Switch only when another task owns the active tab. Never steal focus
    /// from a tab supplied by the owner.
    pub(crate) async fn switch_back(&self, owner: &TabOwner) -> Result<(), BoxError> {
        let Some(conn) = self.ready_with_owner_tabs(owner).await else {
            return Ok(());
        };
        if let Some(index) = conn.tabs().switch_back(owner) {
            let response = self.select_tab(&conn, index, Some(owner)).await?;
            let after = conn.tabs();
            if !matches!(response, CallToolResponse::Complete(result) if result.is_error != Some(true))
                || after.current_index() != Some(index)
                || !after.owns_for_close(
                    CloseTarget::Index(index),
                    &owner.tape,
                    owner.thread.as_deref(),
                )
            {
                return Err("无法切回本任务的标签页，请先用 browser_tabs(list) 核对页面。".into());
            }
        }
        Ok(())
    }

    /// Reattributes tabs on a ready site-enabled connection without waiting for a call or connect.
    pub(crate) fn transfer_tabs(&self, from: &str, to: &str) {
        if !self.config.sites {
            return;
        }
        let status = self.status.lock().unwrap();
        if status.state == "ready"
            && let Some(usage) = &status.usage
        {
            usage.lock().unwrap().tabs.transfer(from, to);
        }
    }

    pub(crate) async fn ready_browser(&self) -> Option<Guard> {
        let state = self.state.lock().await;
        let State::Ready(ready) = &*state else {
            return None;
        };
        Some(ready.guard())
    }

    /// The reported page and a guard on the connection that reported it, if still open.
    pub(crate) async fn current_page(&self) -> Option<(Guard, String)> {
        let state = self.state.lock().await;
        let State::Ready(ready) = &*state else {
            return None;
        };
        let page = ready.usage.lock().unwrap().page.clone()?;
        Some((ready.guard(), page))
    }

    /// Calls one tool. A call scoped to an observed page or tab fails if its connection closed.
    /// Other calls connect first if needed.
    ///
    /// The request, not the connect, gets `call_timeout`. A request that times out, whose
    /// connection breaks, or that the server refuses for its credentials closes the
    /// connection and marks the server failed, so a hung server restarts on next use. The
    /// call is not retried, since it may have run.
    pub(crate) async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        on_connection: Option<Guard>,
        owner_tape: Option<&TabOwner>,
    ) -> Result<CallToolResponse, BoxError> {
        self.call_reviewed(name, arguments, on_connection, owner_tape, None)
            .await
    }

    pub(crate) async fn call_reviewed(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        on_connection: Option<Guard>,
        owner_tape: Option<&TabOwner>,
        review: Option<network::Review>,
    ) -> Result<CallToolResponse, BoxError> {
        let stable_ids = self.supports_tab_id();
        let conn = if let Some(conn) = on_connection {
            let open = matches!(&*self.state.lock().await, State::Ready(ready)
                if Arc::ptr_eq(&ready.usage, &conn.usage));
            if !open {
                return Err(format!(
                    "MCP server '{}' disconnected before the call. Check the current page or tab before retrying.",
                    self.config.name
                )
                .into());
            }
            conn
        } else {
            self.ensure_ready().await?
        };
        if !self.config.sites {
            return self
                .bounded(&conn, Request::Call(name), conn.call_tool(name, arguments))
                .await;
        }

        if self.shared_background() {
            self.require_hidden_tabs()?;
            if !stable_ids || owner_tape.is_none() {
                return Err("SharedBackgroundUnavailable: task and stable tab ID required.".into());
            }
        }
        if stable_ids != conn.supports_tab_id() {
            return Err("Browser tab protocol changed. Check the current tools with mcp_search before retrying.".into());
        }
        if stable_ids {
            if let Some(owner) = owner_tape {
                return self
                    .dispatch_tabs(&conn, name, arguments, owner, review)
                    .await;
            }
            return self.call_by_id(&conn, name, arguments, None).await;
        }
        let call = Call::new(name, &arguments);
        let url = tabs::url_argument(&arguments);
        if matches!(call, Call::New)
            && !tabs::has_isolated_context(&arguments)
            && url.is_none_or(Value::is_string)
            && let Some(response) = self
                .reuse_browser_tab(&conn, url.and_then(Value::as_str), owner_tape)
                .await?
        {
            return Ok(response);
        }

        let prior_tabs = matches!(call, Call::New).then(|| {
            let usage = conn.usage.lock().unwrap();
            (
                usage.tabs.has_known_tabs(),
                usage.tabs.is_known_empty()
                    || usage.tabs.can_prune_startup_blank_for_owner(owner_tape),
            )
        });
        let (mut response, reported_tabs) = self
            .call_browser_tool(&conn, name, arguments, call, owner_tape)
            .await?;
        if let CallToolResponse::Complete(result) = &mut response {
            if conn.just_detached() {
                return Ok(response);
            }
            if let Some((had_known_tabs, prune_blank)) = prior_tabs {
                if result.is_error == Some(true)
                    && !reported_tabs
                    && had_known_tabs
                    && let Some(owner) = owner_tape
                {
                    self.probe_failed_new(&conn, owner).await;
                } else if prune_blank
                    && reported_tabs
                    && result.is_error != Some(true)
                    && let Some(index) = conn.tabs().startup_blank_to_close_for_owner(owner_tape)
                {
                    self.prune_startup_blank(&conn, index, result).await;
                }
                if conn.just_detached() {
                    result.content.push(ContentBlock::text(DETACH_NOTE));
                }
            } else if matches!(call, Call::Close(_) | Call::CloseBrowser)
                && self.uses_extension_window()
                && conn.tabs().is_known_empty()
            {
                self.close_empty(&conn).await;
            }
        }
        Ok(response)
    }

    /// Dispatch with the caller's stripe held. Register a created tab even when
    /// its initial navigation failed, before releasing the creation lock.
    async fn call_by_id(
        &self,
        conn: &Guard,
        name: &str,
        args: Map<String, Value>,
        owner: Option<&TabOwner>,
    ) -> Result<CallToolResponse, BoxError> {
        self.call_id_reviewed(conn, name, args, owner, None).await
    }

    async fn call_id_reviewed(
        &self,
        conn: &Guard,
        name: &str,
        args: Map<String, Value>,
        owner: Option<&TabOwner>,
        review: Option<network::Review>,
    ) -> Result<CallToolResponse, BoxError> {
        // Capture the validated origin under the tab lock before begin_multi
        // marks the URL uncertain for the duration of a click or input.
        let source = review
            .as_ref()
            .and_then(|_| conn.page_for(tabs::target_tab_id(name, &args)));
        let mut call = conn
            .begin_multi(name, &args, owner)
            .ok_or("browser tab protocol changed")?;
        let mut response = match review {
            Some(review) if self.shared_background() => {
                self.network_review(conn, name, args, review, source)
                    .await?
            }
            _ => {
                self.bounded(conn, Request::Call(name), conn.call_tool(name, args))
                    .await?
            }
        };
        if let CallToolResponse::Complete(result) = &mut response {
            if conn.observe_multi(&call, result) {
                result.content.push(ContentBlock::text(DETACH_NOTE));
            } else if call.needs_probe(result) {
                let args = Map::from_iter([("action".into(), Value::from("list"))]);
                call.probe();
                if let Ok(Ok(CallToolResponse::Complete(list))) = time::timeout(
                    tabs::CLEANUP_TIMEOUT.min(self.config.call_timeout),
                    conn.call_tool(tabs::BROWSER_TABS, args),
                )
                .await
                {
                    conn.observe_multi(&call, &list);
                }
            }
        }
        Ok(response)
    }

    /// Refresh under the creation lock. Only navigation needs a second lock,
    /// and the candidate must still be eligible after waiting for its stripe.
    async fn reuse_by_id(
        &self,
        conn: &Guard,
        url: Option<&str>,
        owner: &TabOwner,
    ) -> Result<Option<CallToolResponse>, BoxError> {
        let list = self
            .call_by_id(
                conn,
                tabs::BROWSER_TABS,
                Map::from_iter([("action".into(), Value::from("list"))]),
                Some(owner),
            )
            .await?;
        let CallToolResponse::Complete(mut result) = list else {
            return Ok(Some(list));
        };
        let candidate = {
            let usage = conn.usage.lock().unwrap();
            if url.is_some_and(|url| usage.tabs.blocked(url, Some(owner))) {
                return Err(
                    format!("已拦截重复开页，禁止再次新开同站点标签页。{DETACH_NOTE}").into(),
                );
            }
            if result.is_error == Some(true) {
                return Ok(Some(CallToolResponse::Complete(result)));
            }
            if !usage.tabs.last_reported() {
                return Err("标签页已变化，请先核对标签页列表。".into());
            }
            usage
                .tabs
                .multi
                .as_ref()
                .and_then(|tabs| tabs.reuse(url, owner))
        };
        let Some(candidate) = candidate else {
            return Ok(None);
        };
        let id = match &candidate {
            Reuse::Exact(id, reused_url) => {
                result.content.push(ContentBlock::text(format!(
                    "\n### Note\n已复用已有标签页 {id}（{reused_url}），后续请直接传入 tabId=\"{id}\" 操作，未新开标签页。"
                )));
                return Ok(Some(CallToolResponse::Complete(result)));
            }
            Reuse::Blank(id) | Reuse::SameSite(id) => id,
        };
        if url.is_some() && !self.can_call_internally(tabs::BROWSER_NAVIGATE) {
            return Ok(None);
        }
        let _stripe = self.lock_tab(id).await;
        {
            let mut usage = conn.usage.lock().unwrap();
            if url.is_some_and(|url| usage.tabs.blocked(url, Some(owner))) {
                return Err(DETACH_NOTE.into());
            }
            let tabs = usage
                .tabs
                .multi
                .as_mut()
                .ok_or("browser tab protocol changed")?;
            if tabs.reuse(url, owner).as_ref() != Some(&candidate) {
                return Err("标签页已变化，请先核对标签页列表。".into());
            }
            if matches!(candidate, Reuse::Blank(_)) {
                tabs.tabs_by_id.get_mut(id).unwrap().owner = Some(owner.clone());
            }
        }
        let Some(url) = url else {
            result.content.push(ContentBlock::text(format!(
                "\n### Note\n已复用空白标签页 {id}，未新开标签页。"
            )));
            return Ok(Some(CallToolResponse::Complete(result)));
        };
        let mut response = self
            .call_by_id(
                conn,
                tabs::BROWSER_NAVIGATE,
                Map::from_iter([
                    ("url".into(), Value::from(url)),
                    ("tabId".into(), Value::from(id.clone())),
                ]),
                Some(owner),
            )
            .await?;
        if matches!(candidate, Reuse::SameSite(_))
            && let CallToolResponse::Complete(result) = &mut response
            && result.is_error != Some(true)
        {
            result.content.push(ContentBlock::text(format!(
                "\n### Note\n已复用本任务自建的同站点标签页 {id}，未新开标签页。"
            )));
        }
        Ok(Some(response))
    }

    async fn call_browser_tool(
        &self,
        conn: &Guard,
        name: &str,
        arguments: Map<String, Value>,
        call: Call,
        owner: Option<&TabOwner>,
    ) -> Result<(CallToolResponse, bool), BoxError> {
        let requested_url = tabs::url_argument(&arguments)
            .filter(|_| matches!(call, Call::New | Call::Navigate))
            .and_then(Value::as_str)
            .and_then(sites::normalize_argument_url)
            .filter(|url| url != tabs::BLANK);
        // A cancelled call may have run. Keep the old page only once the server answers.
        let previous = conn.take_page();
        let mut response = self
            .bounded(conn, Request::Call(name), conn.call_tool(name, arguments))
            .await;
        let mut reported_tabs = false;
        if let Ok(CallToolResponse::Complete(result)) = &mut response {
            reported_tabs = conn.observe_tabs(
                name,
                call,
                result,
                owner,
                requested_url.as_deref(),
                previous,
            );
            if conn.just_detached() {
                result.content.push(ContentBlock::text(DETACH_NOTE));
            }
        } else if response.is_ok()
            || response
                .as_ref()
                .is_err_and(|error| connect::error_code(error).is_some())
        {
            conn.usage.lock().unwrap().page = previous;
        }
        Ok((response?, reported_tabs))
    }

    async fn reuse_browser_tab(
        &self,
        conn: &Guard,
        target_url: Option<&str>,
        owner: Option<&TabOwner>,
    ) -> Result<Option<CallToolResponse>, BoxError> {
        let can_navigate = self.can_call_internally(tabs::BROWSER_NAVIGATE);
        let (response, reported_tabs) = self
            .call_browser_tool(
                conn,
                tabs::BROWSER_TABS,
                Map::from_iter([("action".into(), Value::from("list"))]),
                Call::List,
                owner,
            )
            .await?;
        let CallToolResponse::Complete(result) = response else {
            return Ok(Some(response));
        };
        let live = conn.tabs();
        if target_url.is_some_and(|url| live.blocked(url, owner)) {
            return Err("已拦截重复开页。Edge 扩展调试器已脱离，原标签页和弹窗可能仍留在 Edge 中，列表里无法核实。禁止再次新开同站点标签页，请直接向主人说明情况，等待新指示。".into());
        }
        if live.just_detached && target_url.is_none() {
            return Ok(Some(CallToolResponse::Complete(result)));
        }
        if result.is_error == Some(true) || !reported_tabs {
            return Ok(None);
        }

        let (index, mut note) = if let Some(url) = target_url {
            if let Some(index) = live.reusable_tab_for_owner(url, owner) {
                let reused_url = live.url_at(index).unwrap_or(url);
                (
                    index,
                    format!(
                        "Reused existing tab {index} already open at {reused_url} instead of opening a duplicate tab."
                    ),
                )
            } else if can_navigate && conn.claim_lone_blank(owner) {
                let (response, _) = self
                    .call_browser_tool(
                        conn,
                        tabs::BROWSER_NAVIGATE,
                        Map::from_iter([("url".into(), Value::from(url))]),
                        Call::Navigate,
                        owner,
                    )
                    .await?;
                return Ok(Some(response));
            } else if can_navigate && let Some(index) = live.same_site_tab(url, owner) {
                if live.current_index() != Some(index) {
                    let selected = self.select_tab(conn, index, owner).await?;
                    let after = conn.tabs();
                    if !matches!(&selected, CallToolResponse::Complete(r) if r.is_error != Some(true))
                        || after.just_detached
                    {
                        return Ok(Some(selected));
                    }
                    if after.current_index() != Some(index)
                        || after.same_site_tab(url, owner) != Some(index)
                    {
                        return Err("标签页已变化，请先核对标签页列表。".into());
                    }
                }
                let (mut response, _) = self
                    .call_browser_tool(
                        conn,
                        tabs::BROWSER_NAVIGATE,
                        Map::from_iter([("url".into(), Value::from(url))]),
                        Call::Navigate,
                        owner,
                    )
                    .await?;
                if let CallToolResponse::Complete(result) = &mut response
                    && !conn.just_detached()
                {
                    result.content.push(ContentBlock::text(format!(
                        "\n### Note\n已复用本任务自建的同站点标签页 {index}，未新开标签页。"
                    )));
                }
                return Ok(Some(response));
            } else {
                return Ok(None);
            }
        } else if live.lone_reusable_blank_for_owner(owner) {
            (
                0,
                "Reused existing blank tab 0 instead of opening another blank tab.".into(),
            )
        } else {
            return Ok(None);
        };

        let mut result = if live.current_index() == Some(index) {
            result
        } else {
            let selected = self.select_tab(conn, index, owner).await;
            if conn.just_detached() {
                return selected.map(Some);
            }
            let result = match selected {
                Ok(CallToolResponse::Complete(result)) if result.is_error != Some(true) => result,
                Ok(CallToolResponse::Complete(_)) => return Ok(None),
                Ok(response) => return Ok(Some(response)),
                Err(error) if connect::error_code(&error).is_some() => return Ok(None),
                Err(error) => return Err(error),
            };
            if let Some(url) = target_url {
                let after = conn.tabs();
                let Some(selected_index) = after
                    .current_index()
                    .filter(|&i| after.is_reusable_at_for_owner(i, url, owner))
                else {
                    return Ok(None);
                };
                let reused_url = after.url_at(selected_index).unwrap_or(url);
                note = format!(
                    "Reused existing tab {selected_index} already open at {reused_url} instead of opening a duplicate tab."
                );
            }
            result
        };
        if target_url.is_none() && !conn.claim_lone_blank(owner) {
            return Ok(None);
        }
        result
            .content
            .push(ContentBlock::text(format!("\n### Note\n{note}")));
        Ok(Some(CallToolResponse::Complete(result)))
    }

    async fn probe_failed_new(&self, conn: &Guard, owner: &TabOwner) {
        // Playwright creates the tab before navigating, so a navigation error can omit it.
        let arguments = Map::from_iter([("action".into(), Value::from("list"))]);
        if let Ok(Ok(CallToolResponse::Complete(result))) = time::timeout(
            tabs::CLEANUP_TIMEOUT.min(self.config.call_timeout),
            conn.call_tool(tabs::BROWSER_TABS, arguments),
        )
        .await
            && result.is_error != Some(true)
        {
            conn.observe_tabs(
                tabs::BROWSER_TABS,
                Call::FailedNewProbe,
                &result,
                Some(owner),
                None,
                None,
            );
        }
    }

    async fn prune_startup_blank(&self, conn: &Guard, index: usize, result: &mut CallToolResult) {
        let arguments = Map::from_iter([
            ("action".into(), Value::from("close")),
            ("index".into(), Value::from(index)),
        ]);
        let previous = conn.take_page();
        // Housekeeping failure must leave the successful new call and its connection usable.
        let response = time::timeout(
            tabs::CLEANUP_TIMEOUT.min(self.config.call_timeout),
            conn.call_tool(tabs::BROWSER_TABS, arguments),
        )
        .await;
        if let Ok(Ok(CallToolResponse::Complete(closed))) = response {
            let reported_tabs = conn.observe_tabs(
                tabs::BROWSER_TABS,
                Call::Close(CloseTarget::Index(index)),
                &closed,
                None,
                None,
                previous,
            );
            if closed.is_error != Some(true) && reported_tabs {
                tabs::rewrite_tab_sections(&mut result.content, &closed.content);
            }
        } else {
            conn.usage.lock().unwrap().page = previous;
            tracing::debug!(server = %self.config.name, index, "startup browser tab close did not complete");
        }
    }

    /// Reads one resource, connecting first if needed. Bounded like [`Server::call_tool`].
    pub(crate) async fn read_resource(&self, uri: &str) -> Result<ReadResourceResponse, BoxError> {
        let conn = self.ensure_ready().await?;
        let request = conn.read_resource(uri);
        self.bounded(&conn, Request::Read(uri), request).await
    }

    /// Gets one prompt with `arguments`, connecting first if needed. Bounded like
    /// [`Server::call_tool`].
    pub(crate) async fn get_prompt(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<GetPromptResponse, BoxError> {
        let conn = self.ensure_ready().await?;
        let request = conn.get_prompt(name, arguments);
        self.bounded(&conn, Request::Prompt(name), request).await
    }

    /// Lists the server's resources live, following `nextCursor` up to [`MAX_RESOURCES`],
    /// and keeps the result as the latest listing. One `call_timeout` bounds every page.
    pub(crate) async fn list_resources(&self) -> Result<Arc<ResourceListing>, BoxError> {
        let conn = self.ensure_ready().await?;
        let request = async {
            let mut listing = ResourceListing::default();
            let mut cursor = None;
            // A page may be empty, so the page count is capped too.
            for _ in 0..MAX_RESOURCES {
                let page = conn.list_resources(cursor.take()).await?;
                listing.resources.extend(page.resources);
                cursor = page.next_cursor;
                if listing.resources.len() >= MAX_RESOURCES || cursor.is_none() {
                    break;
                }
            }
            listing.truncated = listing.resources.len() > MAX_RESOURCES || cursor.is_some();
            listing.resources.truncate(MAX_RESOURCES);
            Ok(listing)
        };
        let listing = Arc::new(self.bounded(&conn, Request::List, request).await?);
        *self.resources.lock().unwrap() = Some(listing.clone());
        Ok(listing)
    }

    /// The latest resource listing in this process, if any.
    pub(crate) fn latest_resources(&self) -> Option<Arc<ResourceListing>> {
        self.resources.lock().unwrap().clone()
    }

    /// Runs one request on `conn` within `call_timeout`.
    ///
    /// A request that times out, whose connection breaks, or that the server refuses for its
    /// credentials closes the connection and marks the server failed, so a hung server
    /// restarts on next use. The request is not retried.
    async fn bounded<T>(
        &self,
        conn: &Guard,
        request: Request<'_>,
        future: impl Future<Output = Result<T, BoxError>>,
    ) -> Result<T, BoxError> {
        let limit = match request {
            Request::Catalog => self.config.startup_timeout,
            _ => self.config.call_timeout,
        };
        let server = &self.config.name;
        // Progress notifications do not extend the fixed deadline.
        match time::timeout(limit, future).await {
            Err(_) => {
                let stderr = conn.stderr_tail();
                let reason = match request {
                    Request::Call(_) => "a call timed out",
                    Request::Read(_) | Request::Prompt(_) | Request::List | Request::Catalog => {
                        "a request timed out"
                    }
                };
                self.lose(conn, reason, &stderr, false).await;
                let limit = seconds(limit);
                let message = match request {
                    Request::Call(name) => format!(
                        "calling '{name}' on '{server}' timed out after {limit} s; it may or may \
                         not have completed"
                    ),
                    Request::Read(uri) => {
                        format!("reading '{uri}' from '{server}' timed out after {limit} s")
                    }
                    Request::Prompt(name) => {
                        format!("getting prompt '{name}' from '{server}' timed out after {limit} s")
                    }
                    Request::List => {
                        format!("listing resources on '{server}' timed out after {limit} s")
                    }
                    Request::Catalog => {
                        format!("listing the catalog of '{server}' timed out after {limit} s")
                    }
                };
                Err(message.into())
            }
            Ok(Err(error)) if connect::is_denied(&*error) => {
                let reason = error.to_string();
                self.lose(conn, &reason, "", true).await;
                Err(self.refused(&reason).into())
            }
            Ok(Err(error)) if connect::is_lost(&error) => {
                let stderr = conn.stderr_tail();
                self.lose(conn, "the connection was lost", &stderr, false)
                    .await;
                let message = match request {
                    Request::Call(_) => format!(
                        "connection to '{server}' was lost during the call; it may or may not \
                         have completed"
                    ),
                    Request::Read(_) | Request::Prompt(_) | Request::List | Request::Catalog => {
                        format!("connection to '{server}' was lost during the request")
                    }
                };
                Err(with_stderr(message, &stderr).into())
            }
            Ok(result) => result,
        }
    }

    /// The current status. Never waits for a connect in progress.
    pub(crate) fn status(&self) -> StatusSnapshot {
        let status = self.status.lock().unwrap();
        let now = Instant::now();
        StatusSnapshot {
            state: status.state,
            tools: status.tools,
            protocol: status.protocol.clone(),
            last_error: status.last_error.clone(),
            denied: status.denied,
            retry_in: status
                .retry_at
                .map(|retry_at| retry_at.saturating_duration_since(now)),
            idle: status
                .usage
                .as_ref()
                .and_then(|usage| usage.lock().unwrap().idle(now)),
            fetched_at: status.fetched_at,
            changed: self.changed(&status),
            expired: expired(&status),
        }
    }

    /// Whether a list-changed notification arrived since the latest listing started.
    fn changed(&self, status: &Status) -> bool {
        self.changes.count() != status.seen
    }

    /// Closes an open connection, giving it `grace` to exit cleanly.
    pub(crate) async fn shutdown(&self, grace: Duration) {
        let Some(ready) = take_ready(&mut *self.state.lock().await) else {
            return;
        };
        self.show_idle();
        ready.conn.terminate(grace).await;
    }

    /// Whether live runs or holds still require this server to stay open.
    /// Isolated companions serve subagents only, so unrelated parent topic work
    /// does not pin an idle companion browser.
    fn has_live_runs(&self) -> bool {
        if self.is_companion() {
            self.tab_runs.has_live_child_work()
        } else {
            self.tab_runs.has_live_work()
        }
    }

    /// Terminates an isolated headless browser companion once no subagent runs,
    /// holds, in-flight calls, or creation flights remain on it.
    pub(crate) async fn close_companion_if_idle(&self, force_on_error: bool) {
        if !self.is_companion() || self.tab_runs.has_live_child_work() {
            return;
        }
        let ready = {
            let mut state = self.state.lock().await;
            if self.tab_runs.has_live_child_work() {
                return;
            }
            let idle = matches!(&*state, State::Ready(ready) if {
                let usage = ready.usage.lock().unwrap();
                usage.in_flight == 0
                    && usage.flights.is_empty()
                    && (force_on_error || !usage.tabs.has_tracked_tabs())
            });
            if !idle {
                return;
            }
            let Some(ready) = take_ready(&mut state) else {
                return;
            };
            self.show_idle();
            ready
        };
        tracing::debug!(server = %self.config.name, "closing idle isolated browser companion");
        ready.conn.terminate(CLOSE_GRACE).await;
    }

    /// Defer disconnect until the last real call, run and approval have released the session.
    pub(crate) async fn close_empty_if_idle(&self) {
        if self.is_companion() {
            self.close_companion_if_idle(false).await;
            return;
        }
        if !self.uses_extension_window() || self.tab_runs.has_live_work() {
            return;
        }
        let conn = {
            let state = self.state.lock().await;
            let State::Ready(ready) = &*state else { return };
            let empty = {
                let usage = ready.usage.lock().unwrap();
                usage.in_flight == 0
                    && !usage.tabs.just_detached
                    && usage.tabs.is_known_empty()
                    && usage
                        .tabs
                        .multi
                        .as_ref()
                        .is_some_and(|tabs| tabs.empty_after_close)
            };
            if !empty {
                return;
            }
            ready.housekeeping_guard()
        };
        self.close_empty(&conn).await;
    }

    /// Disconnects an extension session once its current connection reports no tabs.
    pub(crate) async fn close_empty(&self, conn: &Guard) {
        let mut state = self.state.lock().await;
        let live = self.tab_runs.has_live_work();
        let empty = matches!(&*state, State::Ready(ready)
        if Arc::ptr_eq(&ready.usage, &conn.usage)
            && {
                let usage = ready.usage.lock().unwrap();
                usage.tabs.is_known_empty() && !usage.tabs.just_detached
                    && (usage.tabs.multi.is_none() || !live && usage.in_flight == 1)
            });
        if !empty {
            return;
        }
        let Some(ready) = take_ready(&mut state) else {
            return;
        };
        self.show_idle();
        drop(state);
        tracing::debug!(server = %self.config.name, "closing empty browser extension session");
        ready.conn.terminate(CLOSE_GRACE).await;
    }

    /// Lets a server that failed connect again on next use, as after the owner logs in.
    pub(crate) async fn reset(&self) {
        let mut state = self.state.lock().await;
        if matches!(&*state, State::Failed(_)) {
            *state = State::Idle;
            self.show_idle();
        }
    }

    /// Checks whether a ready connection has passed its idle timeout without waiting for it.
    pub(crate) fn is_idle_due(&self, now: Instant) -> bool {
        self.state
            .try_lock()
            .is_ok_and(|state| self.idle_due(&state, now))
    }

    fn idle_due(&self, state: &State, now: Instant) -> bool {
        let (Some(limit), State::Ready(ready)) = (self.config.idle_timeout, state) else {
            return false;
        };
        ready
            .usage
            .lock()
            .unwrap()
            .idle(now)
            .is_some_and(|idle| idle > limit)
    }

    /// Closes the connection if nothing is in flight and it has been unused for longer than
    /// `idle_timeout` at `now`. Returns whether it closed. Skips a server that is connecting.
    pub(crate) async fn reap(&self, now: Instant) -> bool {
        let Ok(mut state) = self.state.try_lock() else {
            return false;
        };
        if !self.idle_due(&state, now) || self.config.sites && self.has_live_runs() {
            return false;
        }
        let Some(ready) = take_ready(&mut state) else {
            return false;
        };
        self.show_idle();
        drop(state);
        tracing::debug!(server = %self.config.name, "closing idle MCP connection");
        ready.conn.terminate(CLOSE_GRACE).await;
        true
    }

    /// Starts, negotiates, and lists tools, prompts, resource templates, and the first page of
    /// resources within `startup_timeout`.
    async fn connect(&self) -> Result<(Box<dyn Connection>, ServerEntry), ConnectError> {
        let startup = self.config.startup_timeout;
        let attempt = async {
            let conn = self
                .connector
                .connect(&self.config, self.changes.clone())
                .await?;
            match self.list(&*conn).await {
                Ok(entry) => Ok((conn, entry)),
                Err(error) => Err(ConnectError {
                    message: format!("listing tools failed: {error}"),
                    stderr: conn.stderr_tail(),
                    denied: connect::is_denied(&*error),
                }),
            }
        };
        time::timeout(startup, attempt).await.map_err(|_| {
            ConnectError::new(format!("did not start within {} s", seconds(startup)))
        })?
    }

    /// Lists tools, prompts, resource templates, and the first page of resources on `conn`
    /// into a catalog entry. It expires with the first of its lists whose `ttlMs` runs out,
    /// and never when none gives one. Fails only when listing tools fails.
    async fn list(&self, conn: &dyn Connection) -> Result<ServerEntry, BoxError> {
        let Fetched {
            items: mut tools,
            ttl,
        } = conn.list_tools().await?;
        let info = conn.info();
        let discovered = self.discover(conn, &info).await;
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        let listed = tools.len();
        tools.dedup_by(|later, first| later.name == first.name);
        if tools.len() < listed {
            tracing::warn!(
                server = %self.config.name,
                dropped = listed - tools.len(),
                "MCP server listed duplicate tool names; keeping the first of each"
            );
        }
        let fetched_at = unix_millis();
        let ttl = earliest(ttl, discovered.ttl);
        Ok(ServerEntry {
            config_hash: catalog::config_hash(&self.config.transport),
            fetched_at,
            expires_at: ttl.map(|ttl| {
                let ttl = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
                fetched_at.saturating_add(ttl)
            }),
            protocol: info.protocol,
            server_info: info.server_info,
            instructions: info.instructions,
            tools: tools
                .iter()
                .filter_map(|tool| serde_json::to_value(tool).ok())
                .collect(),
            prompts: discovered.prompts,
            resource_templates: discovered.resource_templates,
            has_resources: discovered.has_resources,
        })
    }

    /// Lists what the server declared and the config allows: every prompt, every resource
    /// template, and the first page of resources, which only tells whether there are any.
    /// A failed listing counts as empty, so tools still work.
    async fn discover(&self, conn: &dyn Connection, info: &PeerInfo) -> Discovered {
        let server = &self.config.name;
        let mut discovered = Discovered::default();
        if self.config.prompts && info.prompts {
            match conn.list_prompts().await {
                Ok(Fetched { items, ttl }) => {
                    discovered.prompts = items
                        .iter()
                        .filter_map(|prompt| serde_json::to_value(prompt).ok())
                        .collect();
                    discovered.ttl = earliest(discovered.ttl, ttl);
                }
                Err(error) => {
                    tracing::warn!(server = %server, %error, "cannot list MCP prompts");
                }
            }
        }
        if self.config.resources && info.resources {
            match conn.list_resource_templates().await {
                Ok(Fetched { items, ttl }) => {
                    discovered.resource_templates = items
                        .iter()
                        .filter_map(|template| serde_json::to_value(template).ok())
                        .collect();
                    discovered.ttl = earliest(discovered.ttl, ttl);
                }
                Err(error) => {
                    tracing::warn!(server = %server, %error, "cannot list MCP resource templates");
                }
            }
            let listed = match conn.list_resources(None).await {
                Ok(page) => !page.resources.is_empty(),
                Err(error) => {
                    tracing::warn!(server = %server, %error, "cannot list MCP resources");
                    false
                }
            };
            discovered.has_resources = listed || !discovered.resource_templates.is_empty();
        }
        discovered
    }

    /// Closes `conn` and marks the server failed for `reason`, unless the connection was
    /// already replaced.
    async fn lose(&self, conn: &Guard, reason: &str, stderr: &str, denied: bool) {
        let mut state = self.state.lock().await;
        let current =
            matches!(&*state, State::Ready(ready) if Arc::ptr_eq(&ready.usage, &conn.usage));
        if !current {
            return;
        }
        let failure = Failure {
            message: reason.to_owned(),
            stderr: stderr.to_owned(),
            denied,
            attempts: 1,
            retry_at: Instant::now() + backoff(1),
        };
        self.show_failed(&failure);
        tracing::warn!(server = %self.config.name, reason, "closing MCP connection after a call");
        let State::Ready(ready) = mem::replace(&mut *state, State::Failed(failure)) else {
            return;
        };
        drop(state);
        ready.conn.terminate(CLOSE_GRACE).await;
    }

    fn unavailable(&self, failure: &Failure, now: Instant) -> String {
        if failure.denied {
            return self.refused(&failure.message);
        }
        let message = format!(
            "MCP server '{}' is unavailable: {}. Retrying after {} s.",
            self.config.name,
            failure.message,
            seconds(failure.retry_at.saturating_duration_since(now))
        );
        with_stderr(message, &failure.stderr)
    }

    /// What the model hears when only the owner can restore access: how to log in for an
    /// OAuth server, or which setting holds the refused token otherwise.
    fn refused(&self, reason: &str) -> String {
        let name = &self.config.name;
        let oauth = matches!(
            &self.config.transport,
            Transport::Http {
                auth: HttpAuth::OAuth { .. },
                ..
            }
        );
        if oauth {
            format!(
                "MCP server '{name}' needs the owner to log in ({reason}). Ask the owner to run \
                 `cortana mcp-login {name}` on the machine running Cortana, or to send \
                 `/mcp login {name}` in Telegram. Do not retry until they have."
            )
        } else {
            format!(
                "MCP server '{name}' refused Cortana's credentials ({reason}). Ask the owner to \
                 update the token in the server's headers, or to set auth = \"oauth\" and log in \
                 with `cortana mcp-login {name}`. Do not retry until they have."
            )
        }
    }

    /// Shows `connecting` until dropped. A connect that is cancelled before it settles puts
    /// the previous state back.
    fn connecting(&self) -> Connecting<'_> {
        let mut status = self.status.lock().unwrap();
        let previous = mem::replace(&mut status.state, "connecting");
        Connecting {
            status: &self.status,
            previous,
        }
    }

    /// Shows a new connection, whose listing started at `generation` of the changes.
    fn show_ready(&self, entry: &ServerEntry, usage: &Arc<StdMutex<Usage>>, generation: u64) {
        *self.status.lock().unwrap() = Status {
            state: "ready",
            supports_tab_id: declares_tab_id(&self.config, entry),
            tools: entry.tools.len(),
            protocol: entry.protocol.clone(),
            last_error: None,
            denied: false,
            retry_at: None,
            usage: Some(usage.clone()),
            fetched_at: Some(entry.fetched_at),
            seen: generation,
            expires: deadline(entry, entry.fetched_at),
        };
    }

    /// Shows a listing of the open connection that started at `generation` of the changes.
    fn show_listed(&self, entry: &ServerEntry, generation: u64) {
        let mut status = self.status.lock().unwrap();
        let supports = declares_tab_id(&self.config, entry);
        if status.supports_tab_id != supports
            && let Some(usage) = &status.usage
        {
            let mut usage = usage.lock().unwrap();
            usage.tabs = self.tab_state(supports);
            usage.page = None;
            usage.snapshot = Snapshot::default();
            usage.page_epoch += 1;
        }
        status.supports_tab_id = supports;
        status.tools = entry.tools.len();
        status.fetched_at = Some(entry.fetched_at);
        status.seen = generation;
        status.expires = deadline(entry, entry.fetched_at);
    }

    fn show_failed(&self, failure: &Failure) {
        let mut status = self.status.lock().unwrap();
        status.state = "failed";
        status.protocol = None;
        status.last_error = Some(failure.message.clone());
        status.denied = failure.denied;
        status.retry_at = Some(failure.retry_at);
        status.usage = None;
    }

    fn show_idle(&self) {
        let mut status = self.status.lock().unwrap();
        status.state = "idle";
        status.protocol = None;
        status.last_error = None;
        status.denied = false;
        status.retry_at = None;
        status.usage = None;
    }
}

/// What [`Server::discover`] found besides tools.
#[derive(Default)]
struct Discovered {
    prompts: Vec<Value>,
    resource_templates: Vec<Value>,
    has_resources: bool,
    /// The earliest `ttlMs` of the prompt and template lists.
    ttl: Option<Duration>,
}

/// Whether the latest listing has expired.
fn expired(status: &Status) -> bool {
    status.expires.is_some_and(|at| Instant::now() >= at)
}

/// The shorter of two list lifetimes; a list without one never expires.
fn earliest(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    [a, b].into_iter().flatten().min()
}

/// When `entry` expires on the process clock, given that it is `now` in milliseconds since
/// the Unix epoch. `None` when it never expires, or so late the clock cannot hold it.
fn deadline(entry: &ServerEntry, now: u64) -> Option<Instant> {
    let left = entry.expires_at?.saturating_sub(now);
    Instant::now().checked_add(Duration::from_millis(left))
}

struct Connecting<'a> {
    status: &'a StdMutex<Status>,
    previous: &'static str,
}

impl Drop for Connecting<'_> {
    fn drop(&mut self) {
        let mut status = self.status.lock().unwrap();
        if status.state == "connecting" {
            status.state = self.previous;
        }
    }
}

/// Takes the open connection out of `state`, leaving it idle. Other states stay as they are.
fn take_ready(state: &mut State) -> Option<Ready> {
    match mem::replace(state, State::Idle) {
        State::Ready(ready) => Some(ready),
        other => {
            *state = other;
            None
        }
    }
}

/// Wait before the next attempt after `attempts` consecutive failures: 1 s doubling up to
/// 60 s.
pub(crate) fn backoff(attempts: u32) -> Duration {
    let seconds = 1_u64
        .checked_shl(attempts.saturating_sub(1))
        .unwrap_or(u64::MAX);
    Duration::from_secs(seconds).min(MAX_BACKOFF)
}

fn with_stderr(message: String, stderr: &str) -> String {
    match stderr.trim() {
        "" => message,
        stderr => format!("{message}\nServer stderr:\n{stderr}"),
    }
}

/// Whole seconds, rounded up.
fn seconds(duration: Duration) -> u64 {
    duration.as_secs() + u64::from(duration.subsec_nanos() > 0)
}

/// Now, in milliseconds since the Unix epoch.
pub(crate) fn unix_millis() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
