use async_trait::async_trait;
use cortana_core::{BoxError, RunContext, ToolContext};
use rmcp::model::ResourceTemplate;
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use crate::{
    config::{ApprovalDefault, ServerConfig},
    glob,
    names::hash64,
};

/// An accessibility node identified by the browser, independent of the agent's description.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct InspectedElement {
    /// Requested snapshot reference.
    pub reference: String,
    /// Whether the snapshot resolved the reference unambiguously.
    pub found: bool,
    /// Accessibility role, such as button or checkbox.
    pub role: String,
    /// Redacted accessible name.
    pub name: String,
    /// Relevant accessibility states.
    pub states: Vec<String>,
    /// Named or semantic containers, outermost first.
    pub ancestors: Vec<String>,
}

/// Bounded, untrusted evidence about the page at the time of a browser review.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct BrowserPageContext {
    /// Origin of the evidence: cache, snapshot, targeted or unavailable.
    pub source: String,
    /// Redacted page title, when reported.
    pub page_title: Option<String>,
    /// Targets in argument order, including unresolved references.
    pub elements: Vec<InspectedElement>,
    /// The focused element when reported.
    pub active: Option<InspectedElement>,
    /// Redacted nearby snapshot lines and open dialog or form names.
    pub nearby: Vec<String>,
}

impl BrowserPageContext {
    /// Whether the inspection could not verify all targets.
    pub fn unverified(&self) -> bool {
        matches!(self.source.as_str(), "" | "unavailable") || self.elements.iter().any(|e| !e.found)
    }
}

/// Owner-facing description of a reviewed browser operation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SiteActionSummary {
    /// The control or object affected by this operation.
    pub element: Option<String>,
    /// What the action is intended to accomplish.
    pub purpose: Option<String>,
    /// Expected impact, including any sensitive access or external effects.
    pub consequence: Option<String>,
    /// Reason to ask for confirmation.
    pub reason: Option<String>,
}

/// A tool call or resource read that the policy decides on and the owner may be asked about.
#[derive(Clone, Copy, Debug)]
pub struct Target<'a> {
    /// Original MCP tool name, or the URI of a resource read.
    pub name: &'a str,
    /// Display title, if the server gave one.
    pub title: Option<&'a str>,
    /// Tool description from the server.
    pub description: &'a str,
    /// Arguments of this call.
    pub arguments: &'a Value,
    /// Normalized host and optional port, when site approval is available for this call.
    pub site: Option<&'a str>,
    /// The server's current page URL, when it supplied [`Target::site`].
    pub page: Option<&'a str>,
    /// Untrusted evidence from the current page for site-enabled browser operations.
    pub page_context: Option<&'a BrowserPageContext>,
    /// The server marked the tool `readOnlyHint: true`.
    pub read_only: bool,
    /// The tool's `destructiveHint`, which MCP treats as true when absent.
    pub destructive: bool,
    /// The server marked the tool `openWorldHint: true`. An absent hint counts as closed.
    pub open_world: bool,
    /// What is read, when this is a resource read rather than a tool call.
    pub resource: Option<ResourceTarget<'a>>,
}

/// A resource read in a [`Target`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceTarget<'a> {
    /// The URI to read.
    pub uri: &'a str,
    /// The `uriTemplate` the URI matches, which keys "always allow".
    pub template: Option<&'a str>,
    /// Size in bytes that the server declared for the resource.
    pub size: Option<u64>,
    /// The resource is text and its declared size exceeds `max_result_chars`, so the result
    /// will likely be truncated.
    pub truncated: bool,
}

impl ResourceTarget<'_> {
    /// The declared size as `N KB`, or `N.N MB` from 1 MB, rounded up.
    pub fn size_text(&self) -> Option<String> {
        self.size.map(size_text)
    }
}

/// A byte count as `N KB`, or `N.N MB` from 1 MB, rounded up.
pub(crate) fn size_text(bytes: u64) -> String {
    const KB: u64 = 1_024;
    const MB: u64 = KB * KB;
    let kilobytes = bytes.div_ceil(KB);
    if kilobytes < KB {
        return format!("{kilobytes} KB");
    }
    let tenths = bytes.saturating_mul(10).div_ceil(MB);
    format!("{}.{} MB", tenths / 10, tenths % 10)
}

impl Target<'_> {
    /// Warnings to show on the approval card, in display order.
    pub fn warnings(&self) -> Vec<Warning> {
        let mut warnings = Vec::new();
        if !self.read_only && self.destructive {
            warnings.push(Warning::Destructive);
        }
        if self.open_world {
            warnings.push(Warning::OpenWorld);
        }
        warnings
    }
}

/// What to do with a call before it reaches the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Run without asking.
    Allow(Basis),
    /// Ask the owner first.
    Ask {
        /// Whether this decision can grant future calls. Per-call approval rules always ask again.
        can_remember: bool,
    },
    /// The tool is filtered out, so it is neither visible nor callable.
    Deny,
}

/// Why a call runs without asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Basis {
    /// The server's `allow` globs match the tool.
    ConfigAllow,
    /// The owner chose "always allow" for this exact tool definition.
    Approval,
    /// A saved site approval on this server covers the call's site.
    Site,
    /// An in-memory topic or task grant on this server covers the call's site.
    TopicSite,
    /// Routine browser tab housekeeping on a site-enabled server.
    BrowserTab,
    /// A built-in browser observation or viewport tool on a site-enabled server.
    BrowserSafe,
    /// The tool is read-only, does not reach the open world, and the server trusts such tools.
    ReadOnly,
    /// The server's default approval is `allow`.
    ServerAllow,
}

/// Outcome of reviewing an interaction on an already-allowed site.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SiteActionReview {
    /// Routine browsing or an action within the owner's request. Proceed under the site grant.
    Allow,
    /// Proceed under explicit global authorization bypass (`bypass = true`) without owner review.
    Bypass,
    /// The action needs separate confirmation from the owner for this call.
    Ask {
        /// Short owner-facing explanation shown on the approval card.
        reason: Option<String>,
        /// Optional structured explanation returned by the reviewer.
        summary: Option<SiteActionSummary>,
    },
}

/// A caution shown on an approval card. The application chooses the wording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warning {
    /// The tool may change external data.
    Destructive,
    /// The tool may reach the open network.
    OpenWorld,
}

/// The owner's answer to an approval request.
#[derive(Debug)]
pub enum Approval {
    /// Run this call.
    Allow,
    /// Run this call under explicit global authorization bypass (`bypass = true`) without
    /// prompting the owner or mutating saved approvals.
    Bypass,
    /// Run this call and save approval for its tool definition or resource when eligible.
    /// Site-enabled tool calls and requests that require per-call approval run once.
    AllowAlways,
    /// Run this call and save an eligible site approval. Without a site, run once.
    AllowSite,
    /// Refuse this call, optionally telling Cortana what to do instead.
    Deny(Option<String>),
    /// The owner can answer after the tool returns.
    Pending(DeferredApproval),
    /// The same request already has an open approval.
    AlreadyPending {
        /// Identifier of the existing approval.
        id: String,
    },
}

impl Approval {
    pub(crate) fn immediate(self) -> DeferredDecision {
        match self {
            Self::Allow => DeferredDecision::Allow,
            Self::Bypass => DeferredDecision::Bypass,
            Self::AllowAlways => DeferredDecision::AllowAlways,
            Self::AllowSite => DeferredDecision::AllowSite,
            Self::Deny(note) => DeferredDecision::Deny(note),
            Self::Pending(_) | Self::AlreadyPending { .. } => unreachable!("pending approval"),
        }
    }
}

/// The owner's response to a pending request.
#[derive(Debug)]
pub enum DeferredDecision {
    /// Run this request once.
    Allow,
    /// Run this request once under explicit global authorization bypass (`bypass = true`).
    Bypass,
    /// Run this request and save an eligible tool, template, or URI approval.
    /// Site-enabled tool calls and requests that require per-call approval run once.
    AllowAlways,
    /// Run this request and save an eligible site approval.
    AllowSite,
    /// Refuse the request, optionally giving directions.
    Deny(Option<String>),
}

/// Result returned after the owner responds to a pending request.
#[derive(Debug, PartialEq, Eq)]
pub struct DeferredResult {
    /// Keeps this browser session alive until the receiver finishes its continuation.
    pub tab_hold: Option<crate::TabHold>,
    /// Whether the owner approved the request.
    pub approved: bool,
    /// The owner's directions when declining, if provided.
    pub owner_note: Option<String>,
    /// The tool output, execution error, or denial message.
    pub output: String,
    /// Whether the operation failed or was denied.
    pub is_error: bool,
}

impl DeferredResult {
    pub(crate) fn from_output(result: Result<String, String>) -> Self {
        Self {
            tab_hold: None,
            approved: true,
            owner_note: None,
            is_error: result.is_err(),
            output: result.unwrap_or_else(|error| error),
        }
    }

    pub(crate) fn denied(owner_note: Option<String>, noun: &str) -> Self {
        let output = match owner_note.as_deref() {
            Some(note) => format!("The owner denied this {noun}. Reason: {note}"),
            None => format!("The owner denied this {noun}."),
        };
        Self {
            tab_hold: None,
            approved: false,
            owner_note,
            output,
            is_error: true,
        }
    }

    pub(crate) fn into_output(self) -> Result<String, BoxError> {
        if self.is_error {
            Err(self.output.into())
        } else {
            Ok(self.output)
        }
    }
}

/// Channels for an approval card the owner can answer after the tool returns.
#[derive(Debug)]
pub struct DeferredApproval {
    /// Identifier to include in the tool's pending response.
    pub id: String,
    /// Owner decision. Dropping its sender cancels the request.
    pub decision: oneshot::Receiver<DeferredDecision>,
    /// Where to return the outcome of the approved or denied request.
    pub result: oneshot::Sender<DeferredResult>,
}

/// A call that needs the owner's decision.
#[derive(Clone, Copy, Debug)]
pub struct ApprovalRequest<'a> {
    /// Server name.
    pub server: &'a str,
    /// Owner-written purpose of the server.
    pub server_description: Option<&'a str>,
    /// Whether this tool call uses site-based approval options.
    pub sites: bool,
    /// Whether to offer lasting approval. Per-call approval rules permit only this call.
    pub can_remember: bool,
    /// Owner-facing explanation for requesting approval, when available.
    pub reason: Option<&'a str>,
    /// Optional owner-facing description of the browser operation.
    pub action_summary: Option<&'a SiteActionSummary>,
    /// The call being decided.
    pub target: Target<'a>,
}

/// Reaches the owner of a run's origin conversation.
#[async_trait]
pub trait Owner: Send + Sync {
    /// Whether this run must use only mediated child targets.
    fn is_subagent(&self, _run: &RunContext) -> bool {
        false
    }

    /// Whether a subagent run should use a server's isolated companion browser instead of the
    /// owner's primary shared browser session.
    fn use_isolated_browser(&self, run: &RunContext) -> bool {
        self.is_subagent(run)
    }

    /// Additional server names mediated by the host's desktop gate.
    fn allows_subagent_server(&self, _server: &str) -> bool {
        false
    }

    /// Optional private image directory for an isolated run.
    fn image_dir(&self, _run: &RunContext) -> Option<std::path::PathBuf> {
        None
    }

    /// Validate arguments, snapshots and leases before owner review or approval prompts.
    async fn pre_authorize_gate(
        &self,
        _ctx: &ToolContext,
        _server: &str,
        _tool: &str,
        _args: &Map<String, Value>,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Check the live target immediately before dispatch, including approved retries.
    async fn pre_call_gate(
        &self,
        _ctx: &ToolContext,
        _server: &str,
        _tool: &str,
        _args: &mut Map<String, Value>,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Observe target snapshots before rendering, or `None` when the call failed.
    fn post_call_observe(
        &self,
        _ctx: &ToolContext,
        _server: &str,
        _tool: &str,
        _args: &Map<String, Value>,
        _text: Option<&str>,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Short display label for a newly created daily Chrome group.
    /// Never derive it from page contents or a raw task prompt.
    fn browser_group_label(&self, _run: &RunContext) -> Option<String> {
        None
    }

    /// Return the logical conversation thread used to share assistant-created tabs.
    fn tab_thread(&self, _run: &RunContext) -> Option<String> {
        None
    }

    /// Logical topic thread key for sharing assistant-created browser tab ownership across same-topic continuations.
    fn thread_key<'a>(&self, run: &'a RunContext) -> &'a str {
        run.tape.name()
    }

    /// Whether the run's topic or task holds an in-memory grant covering `site` on `server`.
    fn is_site_allowed(&self, _run: &RunContext, _server: &str, _site: &str) -> bool {
        false
    }

    /// Reviews a potentially consequential action before it runs under a site grant.
    async fn review_site_action(
        &self,
        _ctx: &ToolContext,
        _server: &str,
        _target: &Target<'_>,
    ) -> SiteActionReview {
        SiteActionReview::Allow
    }

    /// Recheck host authorization after the extension reserves a previously
    /// selected tab for this task. Never authorizes a network request.
    async fn selected_tab_authorized(
        &self,
        _run: &RunContext,
        _server: &str,
        _arguments: &Map<String, Value>,
    ) -> bool {
        false
    }

    /// Ask for a single click or input on a live owner-selected document.
    /// The control label and page title come from the untrusted page. Only
    /// the original tool arguments supply the text to be entered.
    async fn approve_live_action(
        &self,
        _run: &RunContext,
        _server: &str,
        _tool: &str,
        _arguments: &Map<String, Value>,
        _destinations: &[String],
    ) -> bool {
        false
    }

    /// Decide a document-scoped read, a legacy existing tab handoff or a
    /// single HTTP write. Only an eligible script may use the browser judge.
    async fn approve_network(
        &self,
        _run: &RunContext,
        _page: &str,
        _method: &str,
        _destinations: &[String],
        _resource_type: Option<&str>,
        _review_script: bool,
    ) -> bool {
        false
    }

    /// Asks the owner to decide on a request, synchronously or through a pending card.
    async fn approve(&self, run: &RunContext, request: &ApprovalRequest<'_>) -> Approval;

    /// Delivers a notice. Callers run this in the background and only log failures.
    async fn notify(&self, run: &RunContext, text: &str) -> Result<(), BoxError>;
}

/// Browser-specific grants available for this call.
#[derive(Default)]
pub(crate) struct BrowserGrants {
    /// The call is routine tab housekeeping for its tape.
    pub(crate) safe_tab_call: bool,
    /// A persisted approval covers the target site.
    pub(crate) site_approved: bool,
    /// An in-memory topic or task approval covers the target site.
    pub(crate) topic_site_approved: bool,
}

/// Browser tools hidden on site-enabled servers.
pub(crate) fn is_browser_excluded(tool: &str) -> bool {
    matches!(tool, "browser_run_code_unsafe" | "browser_close")
}

fn is_browser_always_ask(tool: &str) -> bool {
    matches!(tool, "browser_file_upload" | "browser_drop")
}

fn is_browser_safe_tool(tool: &str) -> bool {
    matches!(
        tool,
        "browser_snapshot"
            | "browser_take_screenshot"
            | "browser_find"
            | "browser_wait_for"
            | "browser_console_messages"
            | "browser_resize"
            | "browser_emulate_media"
    )
}

/// Whether an action relying on a site grant needs the owner's risk assessment.
pub(crate) fn needs_site_action_review(target: &Target<'_>) -> bool {
    if target.read_only {
        return false;
    }
    match target.name {
        "browser_navigate"
        | "browser_navigate_back"
        | "browser_tabs"
        | "browser_hover"
        | "browser_network_requests" => false,
        "browser_press_key" => !target
            .arguments
            .get("key")
            .and_then(Value::as_str)
            .is_some_and(|key| {
                [
                    "Escape",
                    "Esc",
                    "PageUp",
                    "PageDown",
                    "Home",
                    "End",
                    "ArrowUp",
                    "ArrowDown",
                    "ArrowLeft",
                    "ArrowRight",
                    "Tab",
                    "Shift+Tab",
                ]
                .iter()
                .any(|safe| key.eq_ignore_ascii_case(safe))
            }),
        _ => true,
    }
}

/// Decides whether a call runs, asks, or is refused. The first matching rule wins:
///
/// 1. filtered out by configuration or the browser exclusions: deny;
/// 2. an `ask` glob matches: ask;
/// 3. an `allow` glob matches: allow;
/// 4. site approval is off and the recorded hash equals the definition hash: allow;
/// 5. with site approval enabled, ask once per upload or drop, then allow routine tab
///    housekeeping, built-in observation and viewport tools, and approved sites;
/// 6. trusted, read-only, and not open-world: allow;
/// 7. otherwise the server's default approval.
pub(crate) fn decide(
    server: &ServerConfig,
    target: &Target<'_>,
    recorded: Option<&str>,
    current_hash: &str,
    browser: BrowserGrants,
) -> Decision {
    if !server.allows_tool(target.name) {
        return Decision::Deny;
    }
    let closed = target.read_only && !target.open_world;
    let browser_decision = if !server.sites {
        None
    } else if is_browser_always_ask(target.name) {
        Some(Decision::Ask {
            can_remember: false,
        })
    } else if browser.safe_tab_call {
        Some(Decision::Allow(Basis::BrowserTab))
    } else if is_browser_safe_tool(target.name) {
        Some(Decision::Allow(Basis::BrowserSafe))
    } else if target.site.is_none() {
        None
    } else if browser.site_approved {
        Some(Decision::Allow(Basis::Site))
    } else {
        browser
            .topic_site_approved
            .then_some(Decision::Allow(Basis::TopicSite))
    };
    rules(
        server,
        target.name,
        closed,
        recorded.filter(|_| !server.sites),
        current_hash,
        browser_decision,
    )
}

/// Decides whether a resource read runs or asks, in the order of [`decide`]:
///
/// 1. the server has `resources = false`: deny;
/// 2. an `ask` glob matches `resource:<uri>`: ask;
/// 3. an `allow` glob matches `resource:<uri>`: allow;
/// 4. the recorded approval hash equals the current template or URI hash: allow;
/// 5. trusted and `listed`, since a listed resource is read-only and closed: allow;
/// 6. otherwise the server's default approval, as for a URI built from a template or found
///    elsewhere.
pub(crate) fn decide_resource(
    server: &ServerConfig,
    uri: &str,
    listed: bool,
    recorded: Option<&str>,
    current_hash: &str,
) -> Decision {
    if !server.resources {
        return Decision::Deny;
    }
    rules(
        server,
        &format!("resource:{uri}"),
        listed,
        recorded,
        current_hash,
        None,
    )
}

/// Steps 2 to 7 of [`decide`] for `subject`, which the globs match. `closed` is whether it
/// is read-only and does not reach the open world.
fn rules(
    server: &ServerConfig,
    subject: &str,
    closed: bool,
    recorded: Option<&str>,
    current_hash: &str,
    browser_decision: Option<Decision>,
) -> Decision {
    let policy = &server.policy;
    let hit = |patterns: &[String]| {
        patterns
            .iter()
            .any(|pattern| glob::matches(pattern, subject))
    };
    if hit(&policy.ask) {
        Decision::Ask {
            can_remember: false,
        }
    } else if hit(&policy.allow) {
        Decision::Allow(Basis::ConfigAllow)
    } else if recorded == Some(current_hash) {
        Decision::Allow(Basis::Approval)
    } else if let Some(decision) = browser_decision {
        decision
    } else if policy.trust_read_only && closed {
        Decision::Allow(Basis::ReadOnly)
    } else {
        match policy.approval {
            ApprovalDefault::Allow => Decision::Allow(Basis::ServerAllow),
            ApprovalDefault::Ask => Decision::Ask { can_remember: true },
        }
    }
}

/// The approval hash of a resource template: its `uriTemplate`, name, description, and MIME
/// type. A server that changes any of them asks again.
pub(crate) fn template_hash(template: &ResourceTemplate) -> String {
    let definition = json!([
        template.uri_template,
        template.name,
        template.description,
        template.mime_type
    ]);
    hash64(&definition.to_string())
}

/// The approval hash of a URI that matches no template: the URI itself.
pub(crate) fn uri_hash(uri: &str) -> String {
    hash64(uri)
}

/// Hashes the parts of a tool definition an approval depends on, independent of key order.
///
/// A server that changes any of them invalidates "always allow", so the owner is asked again.
pub(crate) fn definition_hash(
    description: &str,
    schema: &Value,
    annotations: Option<&Value>,
) -> String {
    let definition = json!([description, sorted(schema), annotations.map(sorted)]);
    hash64(&definition.to_string())
}

/// Copies `value` with every object's keys in sorted order, whatever map type serde_json uses.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries = map.iter().collect::<Vec<_>>();
            entries.sort_unstable_by_key(|&(key, _)| key);
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key.clone(), sorted(value)))
                    .collect::<Map<_, _>>(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
