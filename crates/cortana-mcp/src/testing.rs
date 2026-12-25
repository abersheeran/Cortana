use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use cortana_core::{
    BoxError, EntryKind, InMemoryTapeStore, RunContext, Tape, ToolCall, ToolContext,
};
use rmcp::{
    ErrorData, ServiceError,
    model::{
        CallToolResponse, CallToolResult, ContentBlock, GetPromptResponse, GetPromptResult,
        InputRequiredResult, Prompt, PromptMessage, ReadResourceResponse, ReadResourceResult,
        Resource, ResourceContents, ResourceTemplate, Tool,
    },
};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, oneshot};

use crate::{
    config::{McpConfig, ServerConfig, Transport},
    connect::{Changes, ConnectError, Connection, Connector, Fetched, PeerInfo, ResourcePage},
    gateway::Mcp,
    policy::{
        Approval, ApprovalRequest, DeferredApproval, DeferredDecision, DeferredResult, Owner,
        SiteActionReview, Target,
    },
};

/// A per-test directory under the system temp directory, removed on drop. Not created up
/// front, so tests also cover creating missing parents.
pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Self(std::env::temp_dir().join(format!(
            "cortana-mcp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        )))
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A connector whose servers live in memory.
///
/// Calls with a result in [`Offer::results`] use it. Others answer `called <name>`, except
/// for these tool names: `invalid` fails with `-32602`,
/// `slow` never answers, `elicit` asks for input, `failing` returns an `isError` result,
/// and `big` returns 50,000 characters.
///
/// Prompts and resources come from its [`Offer`], whose `ttl` every listing carries. Reading `fake://slow` never answers,
/// `fake://elicit` asks for input, and a URI with no contents fails with `-32002`. Getting the
/// prompt `elicit` asks for input, and one with no messages fails with `-32602`.
#[derive(Default)]
pub(crate) struct FakeConnector {
    /// Tools every connection lists, in this order, as they are when it answers.
    tools: Arc<Mutex<Vec<Tool>>>,
    /// Prompts and resources every connection offers, as they are when it answers.
    offer: Arc<Mutex<Offer>>,
    /// Connection attempts so far.
    connects: AtomicUsize,
    /// When set, attempts fail with this message.
    fail: Mutex<Option<String>>,
    /// When set, attempts signal `entered` and wait for `release` before settling.
    hold: AtomicBool,
    pub entered: Notify,
    pub release: Notify,
    links: Mutex<Vec<Arc<FakeLink>>>,
}

impl FakeConnector {
    pub(crate) fn new(tools: &[&'static str]) -> Arc<Self> {
        Self::with_tools(
            tools
                .iter()
                .map(|&name| Tool::new(name, format!("The {name} tool."), Map::new()))
                .collect(),
        )
    }

    pub(crate) fn with_tools(tools: Vec<Tool>) -> Arc<Self> {
        Arc::new(Self {
            tools: Arc::new(Mutex::new(tools)),
            ..Self::default()
        })
    }

    /// Replaces the listed tools, for current and later connections.
    pub(crate) fn set_tools(&self, tools: &[&'static str]) {
        *self.tools.lock().unwrap() = tools
            .iter()
            .map(|&name| Tool::new(name, format!("The {name} tool."), Map::new()))
            .collect();
    }

    /// Changes what the server offers, for current and later connections.
    pub(crate) fn offer(&self, change: impl FnOnce(&mut Offer)) {
        change(&mut self.offer.lock().unwrap());
    }

    pub(crate) fn connects(&self) -> usize {
        self.connects.load(Ordering::SeqCst)
    }

    /// Makes later attempts wait for `release` after signalling `entered`.
    pub(crate) fn hold(&self, hold: bool) {
        self.hold.store(hold, Ordering::SeqCst);
    }

    pub(crate) fn fail(&self, message: Option<&str>) {
        *self.fail.lock().unwrap() = message.map(str::to_owned);
    }

    /// The state of the `index`th successful connection.
    pub(crate) fn link(&self, index: usize) -> Arc<FakeLink> {
        self.links.lock().unwrap()[index].clone()
    }

    /// Number of successful connections made so far.
    pub(crate) fn link_count(&self) -> usize {
        self.links.lock().unwrap().len()
    }
}

#[async_trait]
impl Connector for FakeConnector {
    async fn connect(
        &self,
        _server: &ServerConfig,
        changes: Changes,
    ) -> Result<Box<dyn Connection>, ConnectError> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        if self.hold.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        let fail = self.fail.lock().unwrap().clone();
        if let Some(message) = fail {
            return Err(ConnectError {
                message,
                stderr: "fake stderr".to_owned(),
                denied: false,
            });
        }
        let link = Arc::new(FakeLink {
            changes,
            ..FakeLink::default()
        });
        self.links.lock().unwrap().push(link.clone());
        Ok(Box::new(FakeConnection {
            tools: self.tools.clone(),
            offer: self.offer.clone(),
            link,
        }))
    }
}

/// The prompts and resources of a fake server.
#[derive(Default)]
pub(crate) struct Offer {
    /// Explicit results by tool name.
    pub results: BTreeMap<String, CallToolResult>,
    /// Expected calls and their results, consumed in order before using `results`.
    pub scripted_calls: VecDeque<(String, Value, CallToolResult)>,
    /// Listed prompts; `None` leaves the capability undeclared.
    pub prompts: Option<Vec<Prompt>>,
    /// Listed resources; `None` leaves the capability undeclared.
    pub resources: Option<Vec<Resource>>,
    /// Listed resource templates, when resources are declared.
    pub templates: Vec<ResourceTemplate>,
    /// Resources per page; 0 lists them on one page.
    pub page_size: usize,
    /// What reading each URI returns.
    pub contents: BTreeMap<String, Vec<ResourceContents>>,
    /// What getting each prompt returns.
    pub messages: BTreeMap<String, Vec<PromptMessage>>,
    /// The `ttlMs` hint of every list; `None` gives none.
    pub ttl: Option<Duration>,
}

/// What a test can see and change about one fake connection.
#[derive(Default)]
pub(crate) struct FakeLink {
    /// When set, calls fail as if the transport closed.
    lost: AtomicBool,
    /// Set once the connection is terminated.
    terminated: AtomicBool,
    /// Every call's tool name and arguments, in order.
    calls: Mutex<Vec<(String, Map<String, Value>)>>,
    /// Pauses the next scripted response until the test releases it.
    held_call: Mutex<Option<Arc<Notify>>>,
    /// Every URI read, in order.
    reads: Mutex<Vec<String>>,
    /// Every prompt got, with its arguments, in order.
    prompts: Mutex<Vec<(String, Map<String, Value>)>>,
    /// How many resource pages were listed.
    pages: AtomicUsize,
    /// How many times the tools were listed.
    tool_lists: AtomicUsize,
    /// What the server's list-changed notifications bump.
    changes: Changes,
}

impl FakeLink {
    pub(crate) fn lose(&self) {
        self.lost.store(true, Ordering::SeqCst);
    }

    pub(crate) fn terminated(&self) -> bool {
        self.terminated.load(Ordering::SeqCst)
    }

    pub(crate) fn calls(&self) -> Vec<(String, Map<String, Value>)> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) fn hold_next_call(&self) -> Arc<Notify> {
        let release = Arc::new(Notify::new());
        assert!(
            self.held_call
                .lock()
                .unwrap()
                .replace(release.clone())
                .is_none()
        );
        release
    }

    pub(crate) fn reads(&self) -> Vec<String> {
        self.reads.lock().unwrap().clone()
    }

    pub(crate) fn prompts(&self) -> Vec<(String, Map<String, Value>)> {
        self.prompts.lock().unwrap().clone()
    }

    pub(crate) fn pages(&self) -> usize {
        self.pages.load(Ordering::SeqCst)
    }

    pub(crate) fn tool_lists(&self) -> usize {
        self.tool_lists.load(Ordering::SeqCst)
    }

    /// Sends a list-changed notification, as the server would on this connection.
    pub(crate) fn notify(&self) {
        self.changes.bump();
    }

    fn lost(&self) -> Result<(), BoxError> {
        if self.lost.load(Ordering::SeqCst) {
            return Err(Box::new(ServiceError::TransportClosed));
        }
        Ok(())
    }
}

struct FakeConnection {
    tools: Arc<Mutex<Vec<Tool>>>,
    offer: Arc<Mutex<Offer>>,
    link: Arc<FakeLink>,
}

#[async_trait]
impl Connection for FakeConnection {
    fn info(&self) -> PeerInfo {
        let offer = self.offer.lock().unwrap();
        PeerInfo {
            protocol: Some("2025-11-25".to_owned()),
            server_info: Some(json!({"name": "fake", "version": "1.0.0"})),
            instructions: Some("A fake server.".to_owned()),
            resources: offer.resources.is_some(),
            prompts: offer.prompts.is_some(),
        }
    }

    async fn list_tools(&self) -> Result<Fetched<Tool>, BoxError> {
        self.link.lost()?;
        self.link.tool_lists.fetch_add(1, Ordering::SeqCst);
        let items = self.tools.lock().unwrap().clone();
        let ttl = self.offer.lock().unwrap().ttl;
        Ok(Fetched { items, ttl })
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResponse, BoxError> {
        self.link
            .calls
            .lock()
            .unwrap()
            .push((name.to_owned(), arguments.clone()));
        if self.link.lost.load(Ordering::SeqCst) {
            return Err(Box::new(ServiceError::TransportClosed));
        }
        let scripted = self.offer.lock().unwrap().scripted_calls.pop_front();
        if let Some((tool, args, result)) = scripted {
            assert_eq!((name, Value::Object(arguments)), (tool.as_str(), args));
            let held = self.link.held_call.lock().unwrap().take();
            if let Some(release) = held {
                release.notified().await;
            }
            return Ok(result.into());
        }
        if let Some(result) = self.offer.lock().unwrap().results.get(name).cloned() {
            return Ok(result.into());
        }
        let text = match name {
            "invalid" => {
                let error = ErrorData::invalid_params("bad arguments", None);
                return Err(Box::new(ServiceError::McpError(error)));
            }
            "slow" => std::future::pending().await,
            "elicit" => return Ok(elicitation("Which repository?").into()),
            "failing" => {
                let text = ContentBlock::text("boom");
                return Ok(CallToolResult::error(vec![text]).into());
            }
            "big" => "x".repeat(50_000),
            _ => format!("called {name}"),
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
    }

    async fn list_prompts(&self) -> Result<Fetched<Prompt>, BoxError> {
        self.link.lost()?;
        let offer = self.offer.lock().unwrap();
        let items = offer.prompts.clone().unwrap_or_default();
        Ok(Fetched {
            items,
            ttl: offer.ttl,
        })
    }

    async fn list_resource_templates(&self) -> Result<Fetched<ResourceTemplate>, BoxError> {
        self.link.lost()?;
        let offer = self.offer.lock().unwrap();
        Ok(Fetched {
            items: offer.templates.clone(),
            ttl: offer.ttl,
        })
    }

    async fn list_resources(&self, cursor: Option<String>) -> Result<ResourcePage, BoxError> {
        self.link.lost()?;
        self.link.pages.fetch_add(1, Ordering::SeqCst);
        let offer = self.offer.lock().unwrap();
        let all = offer.resources.clone().unwrap_or_default();
        let start = cursor.map_or(0, |cursor| cursor.parse().unwrap());
        let size = match offer.page_size {
            0 => all.len(),
            size => size,
        };
        let end = all.len().min(start + size);
        Ok(ResourcePage {
            resources: all[start..end].to_vec(),
            next_cursor: (end < all.len()).then(|| end.to_string()),
        })
    }

    async fn read_resource(&self, uri: &str) -> Result<ReadResourceResponse, BoxError> {
        self.link.reads.lock().unwrap().push(uri.to_owned());
        self.link.lost()?;
        match uri {
            "fake://slow" => std::future::pending().await,
            "fake://elicit" => return Ok(elicitation("Which week?").into()),
            _ => (),
        }
        let contents = self.offer.lock().unwrap().contents.get(uri).cloned();
        match contents {
            Some(contents) => Ok(ReadResourceResult::new(contents).into()),
            None => {
                let error = ErrorData::resource_not_found(format!("no resource {uri}"), None);
                Err(Box::new(ServiceError::McpError(error)))
            }
        }
    }

    async fn get_prompt(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<GetPromptResponse, BoxError> {
        self.link
            .prompts
            .lock()
            .unwrap()
            .push((name.to_owned(), arguments));
        self.link.lost()?;
        if name == "elicit" {
            return Ok(elicitation("Which week?").into());
        }
        let messages = self.offer.lock().unwrap().messages.get(name).cloned();
        match messages {
            Some(messages) => Ok(GetPromptResult::new(messages).into()),
            None => {
                let error = ErrorData::invalid_params(format!("no prompt {name}"), None);
                Err(Box::new(ServiceError::McpError(error)))
            }
        }
    }

    fn stderr_tail(&self) -> String {
        "fake stderr".to_owned()
    }

    async fn terminate(&self, _grace: Duration) {
        self.link.terminated.store(true, Ordering::SeqCst);
    }
}

/// An `input_required` answer holding one form elicitation with `message`.
pub(crate) fn elicitation(message: &str) -> InputRequiredResult {
    serde_json::from_value(json!({
        "resultType": "input_required",
        "inputRequests": {
            "repo": {
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": message,
                    "requestedSchema": {"type": "object", "properties": {}}
                }
            }
        }
    }))
    .unwrap()
}

/// An owner that answers approvals from a script and records what it was asked and told.
#[derive(Default)]
pub(crate) struct FakeOwner {
    /// Answers in order; an empty script denies.
    answers: Mutex<VecDeque<Approval>>,
    asked: Mutex<Vec<Asked>>,
    topic_sites: Mutex<Vec<(String, String, String)>>,
    reviews: Mutex<VecDeque<SiteActionReview>>,
    reviewed: Mutex<Vec<Reviewed>>,
    review_gate: tokio::sync::RwLock<()>,
    /// Text of each notice.
    notes: Mutex<Vec<String>>,
    /// While [`FakeOwner::hold`] holds it, approvals are recorded but not answered.
    gate: tokio::sync::RwLock<()>,
}

/// What the owner saw for an approval request.
#[derive(Clone)]
pub(crate) struct Asked {
    pub(crate) name: String,
    pub(crate) site: Option<String>,
    pub(crate) page: Option<String>,
    pub(crate) sites: bool,
    pub(crate) can_remember: bool,
    pub(crate) reason: Option<String>,
    pub(crate) context: Option<crate::BrowserPageContext>,
}

/// Site and page reported to the action reviewer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reviewed {
    pub(crate) server: String,
    pub(crate) tool: String,
    pub(crate) site: Option<String>,
    pub(crate) page: Option<String>,
    pub(crate) arguments: Value,
}

impl FakeOwner {
    pub(crate) fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Keeps approvals waiting until the returned guard drops.
    pub(crate) async fn hold(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.gate.write().await
    }

    pub(crate) fn answer(&self, approval: Approval) {
        self.answers.lock().unwrap().push_back(approval);
    }

    pub(crate) fn grant_site(&self, tape: &str, server: &str, site: &str) {
        self.topic_sites
            .lock()
            .unwrap()
            .push((tape.into(), server.into(), site.into()));
    }

    pub(crate) fn clear_topic_sites(&self) {
        self.topic_sites.lock().unwrap().clear();
    }

    /// Keeps site reviews waiting after recording their inputs.
    pub(crate) async fn hold_review(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.review_gate.write().await
    }

    pub(crate) fn answer_review(&self, review: SiteActionReview) {
        self.reviews.lock().unwrap().push_back(review);
    }

    pub(crate) fn reviewed(&self) -> Vec<Reviewed> {
        self.reviewed.lock().unwrap().clone()
    }

    pub(crate) fn defer(
        &self,
        id: &str,
    ) -> (
        oneshot::Sender<DeferredDecision>,
        oneshot::Receiver<DeferredResult>,
    ) {
        let (answer, decision) = oneshot::channel();
        let (result, receive) = oneshot::channel();
        self.answer(Approval::Pending(DeferredApproval {
            id: id.to_owned(),
            decision,
            result,
        }));
        (answer, receive)
    }

    pub(crate) fn asked(&self) -> Vec<String> {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.name.clone())
            .collect()
    }

    pub(crate) fn requests(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }

    pub(crate) fn notes(&self) -> Vec<String> {
        self.notes.lock().unwrap().clone()
    }
}

#[async_trait]
impl Owner for FakeOwner {
    fn is_subagent(&self, run: &RunContext) -> bool {
        run.tape.name().starts_with("cortana:subagent:")
    }
    fn use_isolated_browser(&self, run: &RunContext) -> bool {
        self.is_subagent(run)
            && run.state.get("browser_mode").and_then(Value::as_str) != Some("shared")
    }
    fn is_site_allowed(&self, run: &RunContext, server: &str, site: &str) -> bool {
        self.topic_sites
            .lock()
            .unwrap()
            .iter()
            .any(|(tape, name, approved)| {
                tape == run.tape.name() && name == server && crate::site_matches(site, approved)
            })
    }

    async fn review_site_action(
        &self,
        _ctx: &ToolContext,
        server: &str,
        target: &Target<'_>,
    ) -> SiteActionReview {
        self.reviewed.lock().unwrap().push(Reviewed {
            server: server.to_owned(),
            tool: target.name.to_owned(),
            site: target.site.map(str::to_owned),
            page: target.page.map(str::to_owned),
            arguments: target.arguments.clone(),
        });
        drop(self.review_gate.read().await);
        self.reviews
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(SiteActionReview::Allow)
    }

    async fn approve(&self, _run: &RunContext, request: &ApprovalRequest<'_>) -> Approval {
        self.asked.lock().unwrap().push(Asked {
            name: request.target.name.to_owned(),
            site: request.target.site.map(str::to_owned),
            page: request.target.page.map(str::to_owned),
            sites: request.sites,
            can_remember: request.can_remember,
            reason: request.reason.map(str::to_owned),
            context: request.target.page_context.cloned(),
        });
        drop(self.gate.read().await);
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Approval::Deny(None))
    }

    async fn notify(&self, _run: &RunContext, text: &str) -> Result<(), BoxError> {
        self.notes.lock().unwrap().push(text.to_owned());
        Ok(())
    }
}

/// Sends each server to its own fake connector, by server name.
pub(crate) struct Routes(pub Vec<(&'static str, Arc<FakeConnector>)>);

#[async_trait]
impl Connector for Routes {
    async fn connect(
        &self,
        server: &ServerConfig,
        changes: Changes,
    ) -> Result<Box<dyn Connection>, ConnectError> {
        let route = self
            .0
            .iter()
            .find(|(name, _)| *name == server.name.as_ref());
        match route {
            Some((_, connector)) => connector.connect(server, changes).await,
            None => Err(ConnectError::new("no fake server by that name")),
        }
    }
}

/// A stdio transport for `fake-mcp` with `args`; changing the arguments changes the catalog's
/// config hash.
pub(crate) fn transport(args: &[&str]) -> Transport {
    Transport::Stdio {
        command: "fake-mcp".into(),
        args: args.iter().map(|&arg| arg.to_owned()).collect(),
        env: BTreeMap::new(),
        cwd: None,
    }
}

/// A server called `name` with default settings.
pub(crate) fn server(name: &str) -> ServerConfig {
    ServerConfig::new(name.parse().unwrap(), transport(&[]))
}

/// Lets spawned tasks, such as owner notices, run.
pub(crate) async fn settle() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

/// A gateway over fake servers in its own directory, with a tool context on an in-memory tape.
pub(crate) struct Harness {
    pub dir: TempDir,
    pub owner: Arc<FakeOwner>,
    pub mcp: Mcp,
    pub ctx: ToolContext,
}

impl Harness {
    pub(crate) fn new(servers: Vec<ServerConfig>, connector: Arc<dyn Connector>) -> Self {
        Self::with_config(servers, connector, |_| {})
    }

    /// A gateway whose config `edit` changes after the defaults are set.
    pub(crate) fn with_config(
        servers: Vec<ServerConfig>,
        connector: Arc<dyn Connector>,
        edit: impl FnOnce(&mut McpConfig),
    ) -> Self {
        Self::in_dir(TempDir::new(), servers, connector, edit)
    }

    /// A fresh gateway on the same catalog and approvals files.
    pub(crate) fn reopen(self, servers: Vec<ServerConfig>, connector: Arc<dyn Connector>) -> Self {
        Self::in_dir(self.dir, servers, connector, |_| {})
    }

    fn in_dir(
        dir: TempDir,
        servers: Vec<ServerConfig>,
        connector: Arc<dyn Connector>,
        edit: impl FnOnce(&mut McpConfig),
    ) -> Self {
        let mut config = McpConfig {
            servers,
            catalog_path: dir.path("catalog.json"),
            approvals_path: dir.path("approvals.json"),
            resources_dir: dir.path("resources"),
            images_dir: dir.path("mcp-images"),
            max_result_chars: 1_000,
            ..McpConfig::default()
        };
        edit(&mut config);
        let owner = FakeOwner::new();
        let mcp = Mcp::open_with(config, owner.clone(), connector).unwrap();
        let tape = Tape::new("test", Arc::new(InMemoryTapeStore::default()));
        let ctx = ToolContext {
            run: RunContext {
                run_id: "run".to_owned(),
                tape,
                state: Arc::default(),
                step: 1,
            },
            call: ToolCall {
                id: "call".to_owned(),
                name: "mcp_call".to_owned(),
                arguments: Value::Null,
            },
        };
        Self {
            dir,
            owner,
            mcp,
            ctx,
        }
    }

    pub(crate) async fn search(&self, args: Value) -> Result<String, String> {
        self.run(0, args).await
    }

    pub(crate) async fn call(&self, args: Value) -> Result<String, String> {
        self.run(1, args).await
    }

    pub(crate) async fn read(&self, args: Value) -> Result<String, String> {
        self.run(2, args).await
    }

    async fn run(&self, index: usize, args: Value) -> Result<String, String> {
        let tool = self.mcp.tools()[index].clone();
        tool.call(&self.ctx, args)
            .await
            .map_err(|error| error.to_string())
    }

    /// Payloads of the tape events called `name`, in order.
    pub(crate) async fn events(&self, name: &str) -> Vec<Value> {
        let entries = self.ctx.run.tape.entries().await.unwrap();
        entries
            .into_iter()
            .filter_map(|entry| match entry.kind {
                EntryKind::Event { name: event, data } if event == name => Some(data),
                _ => None,
            })
            .collect()
    }
}
