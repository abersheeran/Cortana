//! The gateway: every configured server behind one handle, with the meta-tools, the catalog
//! hook, the source of mounted tools, the `/mcp` status, owner prompts, and approval
//! revocation.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex, OnceLock, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use cortana_core::{
    BoxError, Error, Hook, LlmRequest, RunContext, RunOutput, Tape, Tool, ToolSource,
};
use rmcp::model::GetPromptResponse;
use serde_json::{Map, Value};
use tokio::{
    task::{AbortHandle, JoinSet},
    time::{self, Instant, MissedTickBehavior},
};

use reqwest::Url;

use crate::{
    approvals::Approvals,
    auth::{self, Authorization},
    catalog::{self, CatalogStore, ServerEntry},
    config::{HttpAuth, IsolatedBrowser, McpConfig, ServerConfig, Transport},
    connect::{Connector, Transports},
    credentials::Credentials,
    glob, http, images,
    mount::{self, Mounts},
    names::{ServerName, split_id},
    policy::Owner,
    prompts::{self, PromptInfo},
    render::{self, CatalogLine, clip, one_line},
    server::{Server, unix_millis},
    tabs::{self, Runs, SHUTDOWN_TAB_CLEANUP_TIMEOUT, TabHold},
    tools::{self, Pinned, Subject, listing, parse_call},
};

/// How long [`Mcp::shutdown`] gives each connection to close cleanly.
/// Exceeds `rmcp`'s 3 s child-drop grace so graceful stdio teardown completes
/// before process-group fallback termination fires.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(4);
/// How often idle connections are checked against `idle_timeout`.
const REAP_EVERY: Duration = Duration::from_secs(30);
/// Characters of a server's last error in `/mcp`.
const ERROR_CHARS: usize = 200;
/// Suffix [`Mcp::revoke`] adds to a removed key that an `allow` glob still lets through.
const STILL_ALLOWED: &str = "  (配置中的 allow 规则仍会放行)";

/// Every owner-configured MCP server behind `mcp_search`, `mcp_call`, and `mcp_read`.
///
/// A cheap-to-clone handle. Opening reads the caches and starts no process; servers connect
/// on first use and close after `idle_timeout`.
#[derive(Clone)]
pub struct Mcp(Arc<Inner>);

/// State shared by the handle, its tools, and its hook.
pub(crate) struct Inner {
    /// Enabled servers in config order.
    pub(crate) servers: Vec<Arc<Server>>,
    /// Dedicated isolated browser companion servers, keyed by primary server name.
    /// Each companion owns a pure in-memory catalog and scrubbed extension environment.
    pub(crate) companions: HashMap<String, Arc<Server>>,
    catalog: Arc<CatalogStore>,
    pub(crate) approvals: Approvals,
    /// OAuth logins of HTTP servers.
    credentials: Arc<Credentials>,
    pub(crate) owner: Arc<dyn Owner>,
    pub(crate) max_result_chars: usize,
    /// Where binary resources are written.
    pub(crate) resources_dir: PathBuf,
    /// Where recent tool-result images are written.
    pub(crate) images_dir: PathBuf,
    /// The image limit for one tool result or model request.
    pub(crate) max_images: usize,
    /// When each server and tool or resource last told the owner about an input request,
    /// keyed by server, `tool` or `uri`, and name.
    pub(crate) notified: StdMutex<HashMap<(String, &'static str, String), Instant>>,
    /// The idle reaper, started by the first connection.
    reaper: StdMutex<Option<AbortHandle>>,
    /// The always-loaded tools, fixed when first needed.
    pinned: OnceLock<Vec<Pinned>>,
    /// Most tools a topic mounts.
    pub(crate) max_mounted: usize,
    /// The topics' mount decisions and the mounted tools of running runs.
    pub(crate) mounts: Mounts,
    /// Active runs and deferred approvals that still need a tape's browser tabs.
    pub(crate) tab_runs: Runs,
}

impl Inner {
    /// The enabled server called `name`.
    pub(crate) fn server(&self, name: &str) -> Option<&Arc<Server>> {
        self.servers
            .iter()
            .find(|server| server.config.name.as_ref() == name)
    }

    /// Every primary server plus every isolated browser companion, for lifecycle management
    /// (idle reaping, tab cleanup, and shutdown).
    pub(crate) fn all_servers(&self) -> impl Iterator<Item = &Arc<Server>> {
        self.servers.iter().chain(self.companions.values())
    }

    /// Resolves which server handles `name` for `run`, routing subagents in `isolated` browser
    /// mode to the dedicated companion (or failing closed when unavailable).
    pub(crate) fn resolve_server_for_run(
        &self,
        name: &str,
        run: &RunContext,
    ) -> Result<&Arc<Server>, String> {
        let child = self.owner.is_subagent(run);
        let Some(primary) = self.server(name) else {
            return Err(if child {
                "Server unavailable.".into()
            } else {
                self.unknown_server(name)
            });
        };
        if !child {
            return Ok(primary);
        }
        if !primary.config.sites {
            return if self.owner.allows_subagent_server(name) {
                Ok(primary)
            } else {
                Err("Server unavailable.".into())
            };
        }
        if self.owner.use_isolated_browser(run) {
            match &primary.config.isolated_browser {
                IsolatedBrowser::Companion(_) => Ok(self
                    .companions
                    .get(name)
                    .expect("companion server created on open")),
                IsolatedBrowser::Unavailable(reason) => {
                    Err(format!("IsolatedBrowserUnavailable: {reason}"))
                }
                IsolatedBrowser::Inherit if primary.shared_background() => {
                    Err("IsolatedBrowserUnavailable: no isolated companion.".into())
                }
                IsolatedBrowser::Inherit => Ok(primary),
            }
        } else if primary.shared_background() {
            Ok(primary)
        } else {
            Err(
                "SharedBackgroundUnavailable: configure --shared-background for shared login."
                    .into(),
            )
        }
    }

    /// Target server a child run sees for `primary`, or `None` when disallowed or unavailable.
    pub(crate) fn child_target_server<'a>(
        &'a self,
        primary: &'a Arc<Server>,
        run: &RunContext,
    ) -> Option<&'a Arc<Server>> {
        let name = primary.config.name.as_ref();
        if !primary.config.sites {
            return self.owner.allows_subagent_server(name).then_some(primary);
        }
        if self.owner.use_isolated_browser(run) {
            match &primary.config.isolated_browser {
                IsolatedBrowser::Companion(_) => self.companions.get(name),
                IsolatedBrowser::Unavailable(_) => None,
                IsolatedBrowser::Inherit if primary.shared_background() => None,
                IsolatedBrowser::Inherit => Some(primary),
            }
        } else {
            primary.shared_background().then_some(primary)
        }
    }

    /// The error for a server name that is not configured, listing the ones that are.
    pub(crate) fn unknown_server(&self, name: &str) -> String {
        if self.servers.is_empty() {
            return format!("Unknown MCP server '{name}'. No MCP servers are configured.");
        }
        let names = self
            .servers
            .iter()
            .map(|server| server.config.name.as_ref())
            .collect::<Vec<_>>();
        format!(
            "Unknown MCP server '{name}'. Configured servers: {}.",
            names.join(", ")
        )
    }

    /// The cached entry of a server, unless it was fetched with another transport.
    pub(crate) fn entry(&self, config: &ServerConfig) -> Option<ServerEntry> {
        let hash = catalog::config_hash(&config.transport);
        self.catalog
            .get(config.name.as_ref())
            .filter(|entry| entry.config_hash == hash)
    }

    /// Whether the catalog covers the server under its current transport.
    pub(crate) fn is_discovered(&self, config: &ServerConfig) -> bool {
        let hash = catalog::config_hash(&config.transport);
        !self.catalog.is_stale(config.name.as_ref(), &hash)
    }

    /// The tools `always_load` registers natively, read from the catalog cache the first
    /// time they are needed and then fixed for the process.
    pub(crate) fn pinned(&self) -> &[Pinned] {
        self.pinned.get_or_init(|| tools::pinned(self))
    }

    /// Whether `always_load` registers the tool `id`.
    pub(crate) fn is_pinned(&self, id: &str) -> bool {
        self.pinned().iter().any(|pinned| pinned.id == id)
    }

    /// The `## MCP servers` section, built only from config and the catalog cache.
    pub(crate) fn child_server(&self, server: &Server) -> bool {
        (server.config.sites
            && server.supports_tab_id()
            && (!server.is_companion() || server.supports_isolated_context()))
            || self
                .owner
                .allows_subagent_server(server.config.name.as_ref())
    }

    fn catalog_section(&self, run: &RunContext) -> Option<String> {
        let child = self.owner.is_subagent(run);
        struct Row {
            discovered: bool,
            has_resources: bool,
            names: Vec<String>,
        }
        let targets: Vec<&Arc<Server>> = if child {
            self.servers
                .iter()
                .filter_map(|primary| self.child_target_server(primary, run))
                .filter(|server| self.child_server(server))
                .collect()
        } else {
            self.servers.iter().collect()
        };
        let rows = targets
            .iter()
            .map(|server| {
                let config = &server.config;
                let entry = server.entry();
                let names = entry.as_ref().map_or_else(Vec::new, |entry| {
                    listing(config, entry)
                        .tools
                        .iter()
                        .filter_map(|tool| Some(split_id(&tool.id)?.1.to_owned()))
                        .collect()
                });
                Row {
                    discovered: entry.is_some(),
                    has_resources: config.resources
                        && entry.as_ref().is_some_and(|entry| entry.has_resources),
                    names,
                }
            })
            .collect::<Vec<_>>();
        let lines = targets
            .iter()
            .zip(&rows)
            .map(|(server, row)| CatalogLine {
                name: server.config.name.as_ref(),
                // Only the owner's words reach the system prompt. Server instructions are
                // untrusted and appear only in `mcp_search` results.
                description: server.config.description.as_deref(),
                tool_count: row.names.len(),
                tool_names: &row.names,
                has_resources: !child && row.has_resources,
                discovered: row.discovered,
            })
            .collect::<Vec<_>>();
        render::catalog_section(&lines)
    }

    /// Whether `key` would still run without asking because an `allow` glob matches it.
    fn still_allowed(&self, key: &str) -> bool {
        if let Some((server, resource)) = key.split_once('@') {
            let Some(server) = self.server(server) else {
                return false;
            };
            let config = &server.config;
            let subject = format!("resource:{resource}");
            let hit = |patterns: &[String]| {
                patterns
                    .iter()
                    .any(|pattern| glob::matches(pattern, &subject))
            };
            return config.resources && hit(&config.policy.allow) && !hit(&config.policy.ask);
        }
        if key.contains('/') {
            return false;
        }
        let Some((server, tool)) = split_id(key) else {
            return false;
        };
        let Some(server) = self.server(server) else {
            return false;
        };
        let config = &server.config;
        // The key holds the cleaned name; the globs match the original one.
        let original = self.entry(config).and_then(|entry| {
            listing(config, &entry)
                .tools
                .into_iter()
                .find(|listed| listed.id == key)
                .map(|listed| listed.name.to_owned())
        });
        let name = original.as_deref().unwrap_or(tool);
        let hit = |patterns: &[String]| patterns.iter().any(|pattern| glob::matches(pattern, name));
        config.allows_tool(name) && hit(&config.policy.allow) && !hit(&config.policy.ask)
    }
}

/// Starts the idle reaper unless it runs. It holds only a weak reference, so it ends with the
/// last handle.
pub(crate) fn start_reaper(inner: &Arc<Inner>) {
    let mut reaper = inner.reaper.lock().unwrap_or_else(PoisonError::into_inner);
    if reaper.is_some() {
        return;
    }
    let weak = Arc::downgrade(inner);
    let task = tokio::spawn(async move {
        let mut ticks = time::interval_at(Instant::now() + REAP_EVERY, REAP_EVERY);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            for server in inner.all_servers() {
                if server.is_companion() {
                    server.close_companion_if_idle(false).await;
                }
                if server.is_idle_due(Instant::now()) {
                    tabs::cleanup_idle(&inner, server, tabs::CLEANUP_TIMEOUT).await;
                }
                let busy = if server.is_companion() {
                    inner.tab_runs.has_live_child_work()
                } else {
                    inner.tab_runs.has_live_work()
                };
                if !server.config.sites || !busy {
                    server.reap(Instant::now()).await;
                }
            }
        }
    });
    *reaper = Some(task.abort_handle());
}

impl McpConfig {
    /// Check server names and HTTP transport settings without opening storage or connecting.
    pub fn validate(&self) -> Result<(), BoxError> {
        let mut names = HashSet::new();
        for server in &self.servers {
            if !names.insert(server.name.as_ref()) {
                return Err(
                    format!("MCP server '{}' is configured more than once", server.name).into(),
                );
            }
            // Reject contradictory launch modes before discovery can start a
            // legacy server. Without sites, dispatch would skip tab ownership.
            if let crate::Transport::Stdio { args, env, .. } = &server.transport {
                let has = |flag: &str| {
                    args.iter()
                        .take_while(|s| s.as_str() != "--")
                        .any(|s| s == flag)
                };
                let hidden = has("--shared-background");
                let endpoint = env
                    .keys()
                    .any(|key| key.eq_ignore_ascii_case("CORTANA_SHARED_CDP_WS"));
                let dedicated = env
                    .keys()
                    .any(|key| key.eq_ignore_ascii_case("CORTANA_SHARED_PROFILE_DIR"));
                if (dedicated && endpoint)
                    || ((dedicated || endpoint) && !hidden)
                    || (hidden
                        && (!server.sites
                            || has("--no-shared-background")
                            || has("--extension")
                            || has("--headless")
                            || has("--no-background")
                            || has("--resume-session")))
                {
                    return Err("SharedBackgroundUnavailable: require sites=true and exclusive --shared-background mode.".into());
                }
            }
            check(server).map_err(|error| format!("MCP server '{}': {error}", server.name))?;
        }
        Ok(())
    }
}

impl Mcp {
    /// Reads the catalog cache and the approvals, and prepares one server per configured
    /// entry. Starts no process.
    ///
    /// Fails when a server name repeats, an HTTP server's URL, headers, or `redirect_uri`
    /// are invalid, or a cache file cannot be read or its directory created. Unreadable JSON
    /// is not an error: the catalog is rebuilt and the owner is asked again.
    pub fn open(config: McpConfig, owner: Arc<dyn Owner>) -> Result<Self, BoxError> {
        let credentials = Arc::new(Credentials::new(config.credentials_path.clone()));
        let launchers_dir = config
            .catalog_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(
                || PathBuf::from("mcp-launchers"),
                |parent| parent.join("mcp-launchers"),
            );
        let connector = Transports {
            credentials,
            launchers_dir,
        };
        Self::open_with(config, owner, Arc::new(connector))
    }

    pub(crate) fn open_with(
        config: McpConfig,
        owner: Arc<dyn Owner>,
        connector: Arc<dyn Connector>,
    ) -> Result<Self, BoxError> {
        config.validate()?;
        let catalog = Arc::new(CatalogStore::open(config.catalog_path)?);
        let approvals = Approvals::open(config.approvals_path)?;
        let tab_runs = Runs::default();
        let mut companions = HashMap::new();
        let servers = config
            .servers
            .into_iter()
            .map(|config| {
                if config.sites
                    && let IsolatedBrowser::Companion(companion_transport) =
                        &config.isolated_browser
                {
                    let mut companion_cfg = config.clone();
                    companion_cfg.transport = companion_transport.clone();
                    companion_cfg.mount = false;
                    companion_cfg.always_load.clear();
                    companion_cfg.resources = false;
                    companion_cfg.prompts = false;
                    companion_cfg.isolated_browser = IsolatedBrowser::Inherit;
                    companion_cfg.scrub_extension_env = true;
                    let mut companion = Server::new(
                        companion_cfg,
                        Arc::new(CatalogStore::ephemeral()),
                        connector.clone(),
                    );
                    companion.tab_runs = tab_runs.clone();
                    companions.insert(config.name.to_string(), Arc::new(companion));
                }
                let mut server = Server::new(config, catalog.clone(), connector.clone());
                server.tab_runs = tab_runs.clone();
                Arc::new(server)
            })
            .collect();
        Ok(Self(Arc::new(Inner {
            servers,
            companions,
            catalog,
            approvals,
            credentials: Arc::new(Credentials::new(config.credentials_path)),
            owner,
            max_result_chars: config.max_result_chars,
            resources_dir: config.resources_dir,
            images_dir: config.images_dir,
            max_images: config.max_images,
            notified: StdMutex::default(),
            reaper: StdMutex::default(),
            pinned: OnceLock::new(),
            max_mounted: config.max_mounted,
            mounts: Mounts::default(),
            tab_runs,
        })))
    }

    /// Whether any configured server opts in to site approvals and browser tracking.
    pub fn has_site_servers(&self) -> bool {
        self.0.servers.iter().any(|server| server.config.sites)
    }

    /// `mcp_search`, `mcp_call`, and `mcp_read`, in that order, then each server's
    /// `always_load` tools under their `server__tool` names.
    ///
    /// The always-loaded tools come from the catalog cache the first time this or
    /// [`Mcp::status`] runs and stay fixed for the process; call [`Mcp::preload`] first so a
    /// server without a cache can supply them. Each takes the MCP tool's own arguments and is
    /// approved and recorded like `mcp_call`.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        tools::tools(&self.0)
    }

    /// Child access is limited to discovery and calls. No resources or native mounts.
    pub fn subagent_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools().into_iter().take(2).collect()
    }

    /// Connects, in parallel, the servers that set `always_load` but have no cached catalog
    /// under their current transport, so [`Mcp::tools`] can register their tools. Run it once
    /// at startup before [`Mcp::tools`]. Other servers still connect on first use, and an
    /// expired cache is not listed again here. A failure only shows up in `/mcp` and the log.
    pub async fn preload(&self) {
        let scope = self
            .0
            .servers
            .iter()
            .filter(|server| {
                !server.config.always_load.is_empty() && !self.0.is_discovered(&server.config)
            })
            .collect::<Vec<_>>();
        if scope.is_empty() {
            return;
        }
        start_reaper(&self.0);
        tools::discover(&self.0, &scope).await;
    }

    /// A hook that appends the `## MCP servers` catalog and attaches recent tool-result images
    /// on model calls, and forgets the tools [`Mcp::tool_source`] gave a run when it ends.
    ///
    /// The section comes only from config and the catalog cache, so it changes only when they
    /// do, and the hook never connects or fails. Without servers it omits the catalog.
    pub fn hook(&self) -> Arc<dyn Hook> {
        Arc::new(CatalogHook(self.0.clone()))
    }

    /// The source of the tools each topic mounts, for `AgentBuilder::tool_source`.
    ///
    /// A tool on a server with `mount = true` that the model called through `mcp_call`, and
    /// that the server answered, is recorded as an `mcp_mount` event on the tape. From the next
    /// step until the next anchor, at most `max_mounted` such tools are registered under their
    /// `server__tool` names, with the description and `inputSchema` of the catalog cache, and
    /// are approved and recorded like `mcp_call`. Within a run the list only grows: a tool the
    /// server drops stays until the run ends and fails with `tool no longer available`. Tools
    /// `always_load` registers are never mounted. The source never connects or fails, and
    /// returns nothing when no server sets `mount`. Register [`Mcp::hook`] too, which forgets a
    /// run's tools when it ends.
    pub fn tool_source(&self) -> Arc<dyn ToolSource> {
        Arc::new(mount::Source(self.0.clone()))
    }

    /// The tools the current topic of `tape` has mounted, in the order they were mounted, as
    /// the next run registers them, for `/mcp`. A tape that cannot be read has none.
    pub async fn mounted(&self, tape: &Tape) -> Vec<String> {
        match tape.entries().await {
            Ok(entries) => mount::available(&self.0, &entries),
            Err(_) => {
                tracing::warn!("cannot read the mounted MCP tools");
                Vec::new()
            }
        }
    }

    /// A snapshot for `/mcp`. Never waits for a server that is connecting. `mounted` is left
    /// empty; fill it from [`Mcp::mounted`] for the conversation asking.
    pub fn status(&self) -> Status {
        let servers = self
            .0
            .servers
            .iter()
            .map(|server| {
                let config = &server.config;
                let live = server.status();
                let entry = self.0.entry(config);
                let (tools, dropped) = entry.as_ref().map_or((0, 0), |entry| {
                    let listing = listing(config, entry);
                    (listing.tools.len(), listing.dropped)
                });
                let prompts = entry
                    .as_ref()
                    .filter(|_| config.prompts)
                    .map_or(0, |entry| prompts::infos(config.name.as_ref(), entry).len());
                let has_resources =
                    config.resources && entry.as_ref().is_some_and(|entry| entry.has_resources);
                let always_loaded = self
                    .0
                    .pinned()
                    .iter()
                    .filter(|pinned| pinned.server == config.name.as_ref())
                    .count();
                let logged_in = match &config.transport {
                    Transport::Http {
                        url,
                        auth: HttpAuth::OAuth { .. },
                        ..
                    } => Some(self.0.credentials.has_tokens(config.name.as_ref(), url)),
                    _ => None,
                };
                ServerStatus {
                    name: config.name.to_string(),
                    transport: transport_name(&config.transport),
                    state: live.state,
                    logged_in,
                    protocol: live.protocol,
                    tools,
                    tools_total: live.fetched_at.is_some().then_some(live.tools),
                    dropped,
                    prompts,
                    has_resources,
                    always_loaded,
                    cached_at: live.fetched_at,
                    changed: live.changed,
                    expired: live.expired,
                    last_error: live.last_error,
                    denied: live.denied,
                    retry_in: live.retry_in,
                    idle: live.idle,
                }
            })
            .collect::<Vec<_>>();
        self.0.approvals.refresh();
        Status {
            configured: servers.len(),
            enabled: servers.len(),
            servers,
            mounted: Vec::new(),
            approvals: self.0.approvals.keys(),
            sites: self.0.approvals.site_keys(),
        }
    }

    /// The configured purpose of a named server, if supplied by the owner.
    pub fn server_description(&self, name: &str) -> Option<&str> {
        self.0.server(name)?.config.description.as_deref()
    }

    /// The prompts of `server`, or of every server for `None`, for `/mcp prompts` and
    /// `/mcp prompt`, in config order and then the server's order.
    ///
    /// Comes from the catalog cache; a server it does not cover yet is connected first. A
    /// server with `prompts = false` offers none. Fails for an unknown server.
    pub async fn prompts(&self, server: Option<&str>) -> Result<Vec<PromptInfo>, BoxError> {
        let scope = match server {
            Some(name) => {
                let found = self
                    .0
                    .server(name)
                    .ok_or_else(|| self.0.unknown_server(name))?;
                if !found.config.prompts {
                    return Err(format!("Prompts are turned off for MCP server '{name}'.").into());
                }
                vec![found]
            }
            None => self
                .0
                .servers
                .iter()
                .filter(|server| server.config.prompts)
                .collect(),
        };
        tools::discover(&self.0, &scope).await;
        Ok(scope
            .iter()
            .filter_map(|server| {
                let entry = self.0.entry(&server.config)?;
                Some(prompts::infos(server.config.name.as_ref(), &entry))
            })
            .flatten()
            .collect())
    }

    /// Gets the prompt `name` from `server` with `arguments` and renders its messages as one
    /// owner message within `max_result_chars`, for `/mcp prompt`.
    ///
    /// The text starts with an `[MCP prompt]` source line, and every message follows in a quote
    /// block with its role as a label. Needs no approval, since only the owner runs prompts.
    /// Fails for an unknown server, one with `prompts = false`, a request error, or a server
    /// asking for interactive input, which the error explains in Chinese.
    pub async fn render_prompt(
        &self,
        server: &str,
        name: &str,
        arguments: BTreeMap<String, String>,
    ) -> Result<String, BoxError> {
        let found = self
            .0
            .server(server)
            .ok_or_else(|| self.0.unknown_server(server))?;
        if !found.config.prompts {
            return Err(format!("Prompts are turned off for MCP server '{server}'.").into());
        }
        start_reaper(&self.0);
        let arguments = arguments
            .into_iter()
            .map(|(key, value)| (key, Value::String(value)))
            .collect::<Map<_, _>>();
        match found.get_prompt(name, arguments).await? {
            GetPromptResponse::Complete(result) => Ok(prompts::render(
                server,
                name,
                &result.messages,
                self.0.max_result_chars,
            )),
            GetPromptResponse::InputRequired(request) => {
                Err(tools::notice(server, Subject::Prompt(name), &request).into())
            }
            _ => Err(format!(
                "Server '{server}' answered prompt {name} in a form Cortana does not support."
            )
            .into()),
        }
    }

    /// Starts an OAuth login to `server`, for `cortana mcp-login` and `/mcp login`.
    ///
    /// Discovers the server's authorization server, registers Cortana with it unless the
    /// server sets `client_id`, and listens for the browser on a random loopback port unless
    /// it sets `redirect_uri`. Fails for an unknown server, one without `auth = "oauth"`, or
    /// an authorization server Cortana cannot use. A successful login lets a server that
    /// failed connect again at once.
    pub async fn authorize(&self, server: &str) -> Result<Authorization, BoxError> {
        let Some(found) = self.0.server(server) else {
            return Err(self.0.unknown_server(server).into());
        };
        Ok(auth::authorize(found.clone(), &self.0.credentials).await?)
    }

    /// Removes one saved approval, or every record for `None`, and returns the
    /// removed keys in sorted order. An unknown key removes nothing.
    ///
    /// Tool keys use `server__tool`, resource keys use `server@uri`, and site keys use
    /// `server/site`. Removed tool or resource keys still allowed by a configured `allow` glob
    /// end with `"  (配置中的 allow 规则仍会放行)"`.
    pub async fn revoke(&self, key: Option<&str>) -> Result<Vec<String>, BoxError> {
        let removed = self.revoke_keys(key).await?;
        Ok(removed
            .into_iter()
            .map(|key| {
                if self.0.still_allowed(&key) {
                    format!("{key}{STILL_ALLOWED}")
                } else {
                    key
                }
            })
            .collect())
    }

    /// Removes saved approvals as in [`Mcp::revoke`] and returns their unformatted keys.
    pub async fn revoke_keys(&self, key: Option<&str>) -> Result<Vec<String>, BoxError> {
        if let Some(key) = key
            && !key.contains('@')
        {
            if let Some((server, site)) = key.split_once('/') {
                server
                    .parse::<ServerName>()
                    .map_err(|error| format!("'{key}' has an invalid MCP server name: {error}"))?;
                if site.is_empty() || site.contains('/') {
                    return Err(
                        format!("'{key}' is not a site key of the form server/site.").into(),
                    );
                }
            } else {
                parse_call(key)?;
            }
        }
        self.0.approvals.revoke(key).await
    }

    /// Closes tabs owned by a tape once it has no active run or deferred approval.
    /// Only ready browser connections are used.
    pub async fn cleanup_tabs(&self, tape: &str) {
        tabs::cleanup_tape(&self.0, tape).await;
    }

    /// Clears debugger-detach warnings for a new owner instruction on this tape or thread.
    pub fn clear_detached_tabs(&self, tape: &str, thread: Option<&str>) {
        for server in self.0.all_servers() {
            server.clear_detached_tabs(tape, thread);
        }
    }

    /// Gives a follow-up tape ownership of the source tape's tabs on ready browser connections.
    /// The source must have no active run or deferred approval, and the tapes must differ.
    pub fn transfer_tabs(&self, from_tape: &str, to_tape: &str) {
        self.transfer_tabs_with_holds(from_tape, to_tape, &[]);
    }

    /// Moves this gateway's approval holds to the continuation tape and, if
    /// the source is now idle, transfers its tabs atomically with those holds.
    pub fn transfer_tabs_with_holds(&self, from_tape: &str, to_tape: &str, holds: &[TabHold]) {
        tabs::transfer_tabs(&self.0, from_tape, to_tape, holds);
    }

    /// Stops the idle reaper, attempts to close owned browser tabs, and gives each
    /// connection 2 s to exit cleanly. A later call reconnects.
    pub async fn shutdown(&self) {
        let reaper = self
            .0
            .reaper
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(reaper) = reaper {
            reaper.abort();
        }
        let mut closing = JoinSet::new();
        for server in self.0.all_servers() {
            let server = server.clone();
            let inner = self.0.clone();
            closing.spawn(async move {
                tabs::cleanup_all(&inner, &server, SHUTDOWN_TAB_CLEANUP_TIMEOUT).await;
                server.shutdown(SHUTDOWN_GRACE).await;
            });
        }
        while closing.join_next().await.is_some() {}
    }
}

/// Appends the catalog, attaches recent tool images, and forgets a run's mounted tools.
struct CatalogHook(Arc<Inner>);

#[async_trait]
impl Hook for CatalogHook {
    async fn on_run_start(&self, run: &RunContext, _: &str) -> Result<(), BoxError> {
        let child = self.0.owner.is_subagent(run);
        self.0.tab_runs.start_run(run, child);
        Ok(())
    }

    async fn before_llm_call(
        &self,
        run: &RunContext,
        request: &mut LlmRequest,
    ) -> Result<Option<String>, BoxError> {
        let child = self.0.owner.is_subagent(run);
        if child && run.step == 1 {
            let candidates = self
                .0
                .servers
                .iter()
                .filter(|s| s.config.sites)
                .filter_map(|s| self.0.child_target_server(s, run))
                .collect::<Vec<_>>();
            tools::discover(&self.0, &candidates).await;
        }
        if let Some(section) = self.0.catalog_section(run) {
            request.system.push_str("\n\n");
            request.system.push_str(&section);
        }
        images::hydrate(&self.0, run, request).await;
        Ok(None)
    }

    async fn on_run_end(
        &self,
        run: &RunContext,
        _outcome: Result<&RunOutput, &Error>,
    ) -> Result<(), BoxError> {
        mount::finish(&self.0, run);
        if self.0.tab_runs.finish(run) {
            tabs::cleanup_tape(&self.0, run.tape.name()).await;
        }
        Ok(())
    }

    fn on_run_cancel(&self, run: &RunContext) {
        mount::finish(&self.0, run);
        if self.0.tab_runs.finish(run)
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let inner = self.0.clone();
            let tape = run.tape.name().to_owned();
            runtime.spawn(async move { tabs::cleanup_tape(&inner, &tape).await });
        }
    }
}

fn transport_name(transport: &Transport) -> &'static str {
    match transport {
        Transport::Stdio { .. } => "stdio",
        Transport::Http { .. } => "http",
    }
}

/// Rejects what an HTTP server would otherwise only fail on at its first connection.
fn check(server: &ServerConfig) -> Result<(), String> {
    let Transport::Http { url, headers, auth } = &server.transport else {
        return Ok(());
    };
    http::endpoint(url)?;
    http::header_map(headers)?;
    if let HttpAuth::OAuth { redirect_uri, .. } = auth {
        if http::sets_authorization(headers) {
            return Err(
                "headers.Authorization: conflicts with auth = \"oauth\", which sends its own"
                    .into(),
            );
        }
        if let Some(redirect_uri) = redirect_uri {
            Url::parse(redirect_uri)
                .map_err(|error| format!("redirect_uri: not a valid URL ({error})"))?;
        }
    }
    Ok(())
}

/// The servers and approvals, for `/mcp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// Every enabled server in config order.
    pub servers: Vec<ServerStatus>,
    /// Servers in the owner's configuration. [`McpConfig`] holds only enabled servers, so
    /// this equals `enabled` unless the application raises it to count disabled ones.
    pub configured: usize,
    /// Enabled servers.
    pub enabled: usize,
    /// Tools loaded for the asking conversation, from [`Mcp::mounted`].
    pub mounted: Vec<String>,
    /// "Always allow" keys in sorted order.
    pub approvals: Vec<String>,
    /// Allowed website keys (`server/site`) in sorted order.
    pub sites: Vec<String>,
}

/// One server in [`Status`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerStatus {
    /// Server name.
    pub name: String,
    /// `stdio` or `http`.
    pub transport: &'static str,
    /// `idle`, `connecting`, `ready`, or `failed`.
    pub state: &'static str,
    /// For an OAuth server, whether a login is stored; `None` for other servers.
    pub logged_in: Option<bool>,
    /// Negotiated protocol version while connected.
    pub protocol: Option<String>,
    /// Visible tools after `include`, `exclude`, and `max_tools`.
    pub tools: usize,
    /// Tools the server listed, or `None` before its first listing.
    pub tools_total: Option<usize>,
    /// Tools that passed the filters but fell past `max_tools`.
    pub dropped: usize,
    /// Prompts in the cached listing; 0 with `prompts = false`.
    pub prompts: usize,
    /// Whether the last connection listed resources or resource templates; `false` with
    /// `resources = false`.
    pub has_resources: bool,
    /// Tools `always_load` registered natively for this process.
    pub always_loaded: usize,
    /// When the cached listing was fetched, in milliseconds since the Unix epoch.
    pub cached_at: Option<u64>,
    /// Whether a list-changed notification arrived since the last listing, so the next use
    /// lists again.
    pub changed: bool,
    /// Whether the `ttlMs` of the last listing has run out, so the next use lists again.
    pub expired: bool,
    /// Why the server is failed.
    pub last_error: Option<String>,
    /// Whether the server is failed because it refused the credentials or there were none.
    pub denied: bool,
    /// Time until a failed server may be retried.
    pub retry_in: Option<Duration>,
    /// How long an open connection has been unused; `None` while closed or in a call.
    pub idle: Option<Duration>,
}

impl Status {
    /// Plain text for Telegram and the terminal, with Chinese labels.
    ///
    /// ```text
    /// MCP 服务器：2 个启用
    /// - github  stdio  已连接 · 协议 2025-11-25 · 工具 41/57 · 空闲 3 分钟
    /// - notes   stdio  未连接 · 工具 6（缓存于 2 小时前）
    /// - linear  http   未连接 · OAuth 未登录 · 工具尚未发现 · 登录：cortana mcp-login linear 或 /mcp login linear
    /// 当前已加载：github__create_issue、github__list_issues
    /// 始终允许：github__add_issue_comment
    /// 已放行网站：edge/x.com
    /// 撤销：/mcp revoke <名字>，或 /mcp revoke --all
    /// ```
    pub fn render(&self) -> String {
        self.render_at(unix_millis())
    }

    /// [`Status::render`] as of `now`, in milliseconds since the Unix epoch.
    pub(crate) fn render_at(&self, now: u64) -> String {
        let mut out = String::from("MCP 服务器：");
        if self.configured == 0 {
            out.push_str("未配置");
        } else {
            let _ = write!(out, "{} 个启用", self.enabled);
            let disabled = self.configured.saturating_sub(self.enabled);
            if disabled > 0 {
                let _ = write!(out, "，{disabled} 个禁用");
            }
        }
        let width = |field: fn(&ServerStatus) -> &str| {
            self.servers
                .iter()
                .map(|server| field(server).chars().count())
                .max()
                .unwrap_or_default()
        };
        let name_width = width(|server| &server.name);
        let transport_width = width(|server| server.transport);
        for server in &self.servers {
            let _ = write!(
                out,
                "\n- {:name_width$}  {:transport_width$}  {}",
                server.name,
                server.transport,
                server.describe(now)
            );
        }
        if !self.mounted.is_empty() {
            let _ = write!(out, "\n当前已加载：{}", self.mounted.join("、"));
        }
        if !self.approvals.is_empty() {
            let _ = write!(out, "\n始终允许：{}", self.approvals.join("、"));
        }
        if !self.sites.is_empty() {
            let _ = write!(out, "\n已放行网站：{}", self.sites.join("、"));
        }
        if !self.approvals.is_empty() || !self.sites.is_empty() {
            out.push_str("\n撤销：/mcp revoke <名字>，或 /mcp revoke --all");
        }
        out
    }
}

impl ServerStatus {
    fn describe(&self, now: u64) -> String {
        let mut parts = vec![state_label(self.state).to_owned()];
        match self.logged_in {
            Some(true) => parts.push("OAuth 已登录".to_owned()),
            Some(false) => parts.push("OAuth 未登录".to_owned()),
            None => {}
        }
        if let Some(protocol) = &self.protocol {
            parts.push(format!("协议 {protocol}"));
        }
        let mut tools = match self.tools_total {
            Some(total) if total != self.tools => format!("工具 {}/{total}", self.tools),
            Some(_) => format!("工具 {}", self.tools),
            None => "工具尚未发现".to_owned(),
        };
        if self.state != "ready"
            && let Some(at) = self.cached_at
        {
            let _ = write!(tools, "（{}）", cached(now, at));
        }
        parts.push(tools);
        if self.prompts > 0 {
            parts.push(format!("prompts {}", self.prompts));
        }
        if self.has_resources {
            parts.push("有资源".to_owned());
        }
        if self.always_loaded > 0 {
            parts.push(format!("常驻 {}", self.always_loaded));
        }
        if self.changed {
            parts.push("目录有变更，下次使用时刷新".to_owned());
        } else if self.expired {
            parts.push("目录已过期，下次使用时刷新".to_owned());
        }
        if self.dropped > 0 {
            parts.push(format!(
                "警告：超出 max_tools，另有 {} 个工具未列出",
                self.dropped
            ));
        }
        if self.state == "ready" {
            parts.push(match self.idle {
                Some(idle) => format!("空闲 {}", span(idle)),
                None => "调用中".to_owned(),
            });
        }
        if self.state == "failed" {
            if let Some(error) = &self.last_error {
                parts.push(format!("错误：{}", clip(&one_line(error), ERROR_CHARS)));
            }
            if !self.denied {
                parts.push(match self.retry_in.filter(|retry| !retry.is_zero()) {
                    Some(retry) => format!("{}后重试", span(retry)),
                    None => "下次使用时重试".to_owned(),
                });
            } else if self.logged_in.is_none() {
                parts.push("检查 headers 里的凭据".to_owned());
            }
        }
        let refused_login = self.denied && self.logged_in.is_some();
        if self.logged_in == Some(false) || refused_login {
            parts.push(format!(
                "登录：cortana mcp-login {0} 或 /mcp login {0}",
                self.name
            ));
        }
        parts.join(" · ")
    }
}

fn state_label(state: &str) -> &'static str {
    match state {
        "connecting" => "连接中",
        "ready" => "已连接",
        "failed" => "连接失败",
        _ => "未连接",
    }
}

/// A duration in its largest whole unit, rounded down, at least one second.
fn span(duration: Duration) -> String {
    let seconds = duration.as_secs().max(1);
    match seconds {
        ..60 => format!("{seconds} 秒"),
        60..3_600 => format!("{} 分钟", seconds / 60),
        3_600..86_400 => format!("{} 小时", seconds / 3_600),
        _ => format!("{} 天", seconds / 86_400),
    }
}

/// When a listing fetched at `at` was cached, relative to `now`, both in milliseconds since
/// the Unix epoch. The crate has no time zone, so it never prints a clock time.
fn cached(now: u64, at: u64) -> String {
    let elapsed = Duration::from_millis(now.saturating_sub(at));
    if elapsed < Duration::from_secs(60) {
        "刚刚缓存".to_owned()
    } else {
        format!("缓存于 {}前", span(elapsed))
    }
}

#[cfg(test)]
#[path = "gateway_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "multi_tests.rs"]
mod multi_tests;
