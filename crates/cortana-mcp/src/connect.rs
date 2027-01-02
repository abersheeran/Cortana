//! The seam between per-server state and MCP transports, so tests can use in-memory servers.
//!
//! This is the only module that sends requests through rmcp's `Peer`.

use std::{
    error::Error,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use cortana_core::BoxError;
use rmcp::{
    ClientHandler, Peer, ServiceError,
    model::{
        CallToolRequestParams, CallToolResponse, ClientConfig, GetPromptRequestParams,
        GetPromptResponse, PaginatedRequestParams, Prompt, ProtocolVersion,
        ReadResourceRequestParams, ReadResourceResponse, Resource, ResourceTemplate,
        ServerNotification, SubscriptionFilter, Tool,
    },
    service::{ClientInitializeError, MergedList, NotificationContext, RoleClient},
    transport::{
        auth::AuthError,
        streamable_http_client::{AuthRequiredError, InsufficientScopeError, StreamableHttpError},
    },
};
use serde_json::{Map, Value};

use crate::{
    config::{ServerConfig, Transport},
    credentials::Credentials,
    http::HttpConnection,
    names::ServerName,
    stdio::{StdioProcess, client_config, extension_window_transport},
};

/// Opens connections to servers.
#[async_trait]
pub(crate) trait Connector: Send + Sync {
    /// Starts or reaches `server` and completes the MCP handshake. The connection bumps
    /// `changes` whenever the server says a list it uses changed.
    async fn connect(
        &self,
        server: &ServerConfig,
        changes: Changes,
    ) -> Result<Box<dyn Connection>, ConnectError>;
}

/// One open connection to a server.
#[async_trait]
pub(crate) trait Connection: Send + Sync {
    /// What the server reported while connecting.
    fn info(&self) -> PeerInfo;

    /// Every tool, following pagination.
    async fn list_tools(&self) -> Result<Fetched<Tool>, BoxError>;

    /// Sends one `tools/call`. An `input_required` answer is returned, never answered.
    async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResponse, BoxError>;

    /// Private continuation for a shared-background call. Ordinary MCP tools
    /// and model arguments cannot set request metadata.
    async fn network_call(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        _review: Value,
    ) -> Result<CallToolResponse, BoxError> {
        self.call_tool(name, arguments).await
    }

    /// Every prompt, following pagination.
    async fn list_prompts(&self) -> Result<Fetched<Prompt>, BoxError>;

    /// Every resource template, following pagination.
    async fn list_resource_templates(&self) -> Result<Fetched<ResourceTemplate>, BoxError>;

    /// One page of `resources/list` from `cursor`, and the cursor of the next page.
    async fn list_resources(&self, cursor: Option<String>) -> Result<ResourcePage, BoxError>;

    /// Sends one `resources/read`. An `input_required` answer is returned, never answered.
    async fn read_resource(&self, uri: &str) -> Result<ReadResourceResponse, BoxError>;

    /// Sends one `prompts/get`. An `input_required` answer is returned, never answered.
    async fn get_prompt(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<GetPromptResponse, BoxError>;

    /// The last 4 KB the server wrote to stderr; empty when it has none.
    fn stderr_tail(&self) -> String;

    /// Closes the connection, waiting up to `grace` for a clean exit before forcing it.
    async fn terminate(&self, grace: Duration);
}

/// What a server reported about itself while connecting.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PeerInfo {
    /// Negotiated protocol version.
    pub protocol: Option<String>,
    /// The server's `serverInfo`.
    pub server_info: Option<Value>,
    /// The server's instructions.
    pub instructions: Option<String>,
    /// The server declared the `resources` capability.
    pub resources: bool,
    /// The server declared the `prompts` capability.
    pub prompts: bool,
}

/// Every item of one list, and how long the server says the list stays current.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Fetched<T> {
    /// The items of every page, in the server's order.
    pub items: Vec<T>,
    /// The `ttlMs` of the page that expires first; `None` when any page gave none.
    pub ttl: Option<Duration>,
}

impl<T> From<MergedList<T>> for Fetched<T> {
    fn from(list: MergedList<T>) -> Self {
        Self {
            items: list.items,
            ttl: list.ttl_ms.map(Duration::from_millis),
        }
    }
}

/// How many list-changed notifications one server has sent, across its connections, so its
/// catalog can tell it is out of date.
#[derive(Clone, Debug, Default)]
pub(crate) struct Changes(Arc<AtomicU64>);

impl Changes {
    /// Records that the server changed a list.
    pub(crate) fn bump(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    /// The notifications so far.
    pub(crate) fn count(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Cortana's side of a session: describes Cortana to the server, and counts the server's
/// list-changed notifications for the lists the config uses.
///
/// A notification carries no list, so nothing in it is trusted: it only marks the catalog
/// out of date, and the next use lists again. Tools always count; prompts and resources
/// only when their setting is on.
#[derive(Clone, Debug, Default)]
pub(crate) struct Watcher {
    changes: Changes,
    prompts: bool,
    resources: bool,
}

impl Watcher {
    /// Watches the lists `server` uses, counting into `changes`.
    pub(crate) fn new(server: &ServerConfig, changes: Changes) -> Self {
        Self {
            changes,
            prompts: server.prompts,
            resources: server.resources,
        }
    }

    /// The `subscriptions/listen` filter for the watched lists.
    fn filter(&self) -> SubscriptionFilter {
        let mut filter = SubscriptionFilter::builder().tools_list_changed();
        if self.prompts {
            filter = filter.prompts_list_changed();
        }
        if self.resources {
            filter = filter.resources_list_changed();
        }
        filter.build()
    }

    /// Counts `notification` if it says a watched list changed.
    fn notice(&self, notification: &ServerNotification) {
        let watched = match notification {
            ServerNotification::ToolListChangedNotification(_) => true,
            ServerNotification::PromptListChangedNotification(_) => self.prompts,
            ServerNotification::ResourceListChangedNotification(_) => self.resources,
            _ => false,
        };
        if watched {
            self.changes.bump();
        }
    }
}

/// Before 2026-07-28, servers send list changes on the session, unscoped.
impl ClientHandler for Watcher {
    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.changes.bump();
    }

    async fn on_prompt_list_changed(&self, _context: NotificationContext<RoleClient>) {
        if self.prompts {
            self.changes.bump();
        }
    }

    async fn on_resource_list_changed(&self, _context: NotificationContext<RoleClient>) {
        if self.resources {
            self.changes.bump();
        }
    }

    fn get_info(&self) -> ClientConfig {
        client_config()
    }
}

/// On a 2026-07-28 session, opens a `subscriptions/listen` stream for the watched lists the
/// server advertises as changing, and counts each change until the stream ends, which it
/// does with the session.
///
/// Runs in the background, so a server that never acknowledges does not hold up the
/// connect. rmcp checks the subscription id and the acknowledged filter, and cancels the
/// stream on a notification outside them.
fn subscribe(peer: &Peer<RoleClient>, server: &ServerName, watcher: &Watcher) {
    let Some(info) = peer.peer_info() else {
        return;
    };
    if info.protocol_version < ProtocolVersion::V_2026_07_28 {
        return;
    }
    let filter = watcher.filter().supported_by(&info.capabilities);
    if filter == SubscriptionFilter::default() {
        return;
    }
    let (peer, server, watcher) = (peer.clone(), server.to_string(), watcher.clone());
    tokio::spawn(async move {
        let mut subscription = match peer.listen(filter).await {
            Ok(subscription) => subscription,
            Err(error) => {
                tracing::warn!(server, %error, "cannot subscribe to MCP list changes");
                return;
            }
        };
        loop {
            match subscription.next().await {
                Ok(Some(notification)) => watcher.notice(&notification),
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(server, %error, "MCP list subscription failed");
                    break;
                }
            }
        }
        tracing::debug!(server, end = ?subscription.end(), "MCP list subscription ended");
    });
}

/// One page of a server's resources.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ResourcePage {
    /// The resources on this page, in the server's order.
    pub resources: Vec<Resource>,
    /// Where the next page starts; `None` on the last page.
    pub next_cursor: Option<String>,
}

/// Why a connection could not be opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectError {
    /// One-line reason.
    pub message: String,
    /// What the server wrote to stderr before failing, if anything.
    pub stderr: String,
    /// Whether the server refused Cortana's credentials, or there were none to send, so
    /// only the owner can fix it.
    pub denied: bool,
}

impl ConnectError {
    /// A failure with no stderr.
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stderr: String::new(),
            denied: false,
        }
    }

    /// A failure only the owner can fix by logging in or changing the credentials.
    pub(crate) fn denied(message: impl Into<String>) -> Self {
        Self {
            denied: true,
            ..Self::new(message)
        }
    }
}

/// Whether a request failed because the connection broke, rather than because the server
/// answered with an error.
pub(crate) fn is_lost(error: &BoxError) -> bool {
    matches!(
        error.downcast_ref::<ServiceError>(),
        Some(
            ServiceError::TransportSend(_)
                | ServiceError::TransportClosed
                | ServiceError::Cancelled { .. }
        )
    )
}

/// Whether a failure means the server refused Cortana's credentials with HTTP 401 or 403,
/// or there are no OAuth credentials to send.
///
/// Walks the source chain. rmcp's initialize error does not link its transport error as a
/// source, so it is unwrapped here.
pub(crate) fn is_denied(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(error) = error.downcast_ref::<ClientInitializeError>() {
            return match error {
                ClientInitializeError::TransportError { error, .. } => is_denied(error),
                ClientInitializeError::LegacyFallbackFailed { discover, fallback } => {
                    is_denied(&**fallback) || is_denied(&**discover)
                }
                _ => false,
            };
        }
        if error.is::<AuthRequiredError>() || error.is::<InsufficientScopeError>() {
            return true;
        }
        if let Some(AuthError::AuthorizationRequired | AuthError::TokenRefreshRejected(_)) =
            error.downcast_ref::<AuthError>()
        {
            return true;
        }
        match error.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
            // An unchallenged 401 or 403 keeps only its status line and body.
            Some(StreamableHttpError::UnexpectedServerResponse(text))
                if text.starts_with("HTTP 401") || text.starts_with("HTTP 403") =>
            {
                return true;
            }
            // Not linked as a source either.
            Some(StreamableHttpError::Client(error)) => return refused(error),
            _ => {}
        }
        if error.downcast_ref::<reqwest::Error>().is_some_and(refused) {
            return true;
        }
        current = error.source();
    }
    false
}

fn refused(error: &reqwest::Error) -> bool {
    error.status().is_some_and(|status| {
        status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN
    })
}

/// The JSON-RPC error code of a request the server answered with an error, such as `-32602`
/// for invalid params.
pub(crate) fn error_code(error: &BoxError) -> Option<i32> {
    match error.downcast_ref::<ServiceError>() {
        Some(ServiceError::McpError(data)) => Some(data.code.0),
        _ => None,
    }
}

/// Connects to servers over their configured transport: spawns stdio processes and reaches
/// HTTP endpoints with the stored OAuth credentials.
pub(crate) struct Transports {
    /// OAuth credentials for remote servers.
    pub(crate) credentials: Arc<Credentials>,
    /// Private browser launchers for Playwright extension servers.
    pub(crate) launchers_dir: PathBuf,
}

#[async_trait]
impl Connector for Transports {
    async fn connect(
        &self,
        server: &ServerConfig,
        changes: Changes,
    ) -> Result<Box<dyn Connection>, ConnectError> {
        let watcher = Watcher::new(server, changes);
        match &server.transport {
            Transport::Stdio { .. } => {
                let spawn = if server.scrub_extension_env {
                    None
                } else {
                    match extension_window_transport(server, &self.launchers_dir) {
                        Ok(spawn) => spawn,
                        Err(error) => {
                            tracing::warn!(server = %server.name, %error, "cannot write browser window launcher");
                            None
                        }
                    }
                };
                let transport = spawn.as_ref().unwrap_or(&server.transport);
                let process = StdioProcess::start_with(
                    &server.name,
                    transport,
                    watcher.clone(),
                    server.scrub_extension_env,
                )
                .await?;
                subscribe(process.peer(), &server.name, &watcher);
                Ok(Box::new(process))
            }
            Transport::Http { .. } => {
                let connection =
                    HttpConnection::start(server, &self.credentials, watcher.clone()).await?;
                subscribe(connection.peer(), &server.name, &watcher);
                Ok(Box::new(connection))
            }
        }
    }
}

fn peer_info(peer: &Peer<RoleClient>) -> PeerInfo {
    let Some(info) = peer.peer_info() else {
        return PeerInfo::default();
    };
    PeerInfo {
        protocol: Some(info.protocol_version.to_string()),
        server_info: info
            .server_info
            .as_ref()
            .and_then(|server| serde_json::to_value(server).ok()),
        instructions: info.instructions.clone(),
        resources: info.capabilities.resources.is_some(),
        prompts: info.capabilities.prompts.is_some(),
    }
}

async fn list_tools(peer: &Peer<RoleClient>) -> Result<Fetched<Tool>, BoxError> {
    Ok(peer.list_all_tools_with_cache_hint().await?.into())
}

async fn call_tool(
    peer: &Peer<RoleClient>,
    name: &str,
    arguments: Map<String, Value>,
) -> Result<CallToolResponse, BoxError> {
    let params = CallToolRequestParams::new(name.to_owned()).with_arguments(arguments);
    Ok(peer.call_tool_once(params).await?)
}

async fn list_prompts(peer: &Peer<RoleClient>) -> Result<Fetched<Prompt>, BoxError> {
    Ok(peer.list_all_prompts_with_cache_hint().await?.into())
}

async fn list_resource_templates(
    peer: &Peer<RoleClient>,
) -> Result<Fetched<ResourceTemplate>, BoxError> {
    Ok(peer
        .list_all_resource_templates_with_cache_hint()
        .await?
        .into())
}

async fn list_resources(
    peer: &Peer<RoleClient>,
    cursor: Option<String>,
) -> Result<ResourcePage, BoxError> {
    let params = cursor.map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
    let result = peer.list_resources(params).await?;
    Ok(ResourcePage {
        resources: result.resources,
        next_cursor: result.next_cursor,
    })
}

async fn read_resource(
    peer: &Peer<RoleClient>,
    uri: &str,
) -> Result<ReadResourceResponse, BoxError> {
    Ok(peer
        .read_resource_once(ReadResourceRequestParams::new(uri))
        .await?)
}

async fn get_prompt(
    peer: &Peer<RoleClient>,
    name: &str,
    arguments: Map<String, Value>,
) -> Result<GetPromptResponse, BoxError> {
    let params = GetPromptRequestParams::new(name).with_arguments(arguments);
    Ok(peer.get_prompt_once(params).await?)
}

#[async_trait]
impl Connection for StdioProcess {
    fn info(&self) -> PeerInfo {
        peer_info(self.peer())
    }

    async fn list_tools(&self) -> Result<Fetched<Tool>, BoxError> {
        list_tools(self.peer()).await
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResponse, BoxError> {
        call_tool(self.peer(), name, arguments).await
    }

    async fn network_call(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        review: Value,
    ) -> Result<CallToolResponse, BoxError> {
        let mut params = CallToolRequestParams::new(name.to_owned()).with_arguments(arguments);
        params.meta = Some(Map::from_iter([("cortana.local/network".into(), review)]).into());
        Ok(self.peer().call_tool_once(params).await?)
    }

    async fn list_prompts(&self) -> Result<Fetched<Prompt>, BoxError> {
        list_prompts(self.peer()).await
    }

    async fn list_resource_templates(&self) -> Result<Fetched<ResourceTemplate>, BoxError> {
        list_resource_templates(self.peer()).await
    }

    async fn list_resources(&self, cursor: Option<String>) -> Result<ResourcePage, BoxError> {
        list_resources(self.peer(), cursor).await
    }

    async fn read_resource(&self, uri: &str) -> Result<ReadResourceResponse, BoxError> {
        read_resource(self.peer(), uri).await
    }

    async fn get_prompt(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<GetPromptResponse, BoxError> {
        get_prompt(self.peer(), name, arguments).await
    }

    fn stderr_tail(&self) -> String {
        StdioProcess::stderr_tail(self)
    }

    async fn terminate(&self, grace: Duration) {
        StdioProcess::terminate(self, grace).await;
    }
}

#[async_trait]
impl Connection for HttpConnection {
    fn info(&self) -> PeerInfo {
        peer_info(self.peer())
    }

    async fn list_tools(&self) -> Result<Fetched<Tool>, BoxError> {
        list_tools(self.peer()).await
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResponse, BoxError> {
        call_tool(self.peer(), name, arguments).await
    }

    async fn list_prompts(&self) -> Result<Fetched<Prompt>, BoxError> {
        list_prompts(self.peer()).await
    }

    async fn list_resource_templates(&self) -> Result<Fetched<ResourceTemplate>, BoxError> {
        list_resource_templates(self.peer()).await
    }

    async fn list_resources(&self, cursor: Option<String>) -> Result<ResourcePage, BoxError> {
        list_resources(self.peer(), cursor).await
    }

    async fn read_resource(&self, uri: &str) -> Result<ReadResourceResponse, BoxError> {
        read_resource(self.peer(), uri).await
    }

    async fn get_prompt(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<GetPromptResponse, BoxError> {
        get_prompt(self.peer(), name, arguments).await
    }

    /// A remote server has no stderr.
    fn stderr_tail(&self) -> String {
        String::new()
    }

    async fn terminate(&self, grace: Duration) {
        HttpConnection::terminate(self, grace).await;
    }
}

#[cfg(test)]
#[path = "connect_tests.rs"]
mod tests;
