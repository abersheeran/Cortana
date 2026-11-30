use async_trait::async_trait;
use cortana_core::{BoxError, RunContext};
use rmcp::model::ResourceTemplate;
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use crate::{
    config::{ApprovalDefault, ServerConfig},
    glob,
    names::hash64,
};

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
    Ask,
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
    /// The tool is read-only, does not reach the open world, and the server trusts such tools.
    ReadOnly,
    /// The server's default approval is `allow`.
    ServerAllow,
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
    /// Run this call and later calls to the same tool definition.
    AllowAlways,
    /// Run this call and later calls on this site of this server. Without a site, run once.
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
    /// Run this request and save approval for the tool definition, template, or URI.
    AllowAlways,
    /// Run this request and save approval for its site, when available.
    AllowSite,
    /// Refuse the request, optionally giving directions.
    Deny(Option<String>),
}

/// Result returned after the owner responds to a pending request.
#[derive(Debug, PartialEq, Eq)]
pub struct DeferredResult {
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
    /// The call being decided.
    pub target: Target<'a>,
}

/// Reaches the owner of a run's origin conversation.
#[async_trait]
pub trait Owner: Send + Sync {
    /// Asks the owner to decide on a request, synchronously or through a pending card.
    async fn approve(&self, run: &RunContext, request: &ApprovalRequest<'_>) -> Approval;

    /// Delivers a notice. Callers run this in the background and only log failures.
    async fn notify(&self, run: &RunContext, text: &str) -> Result<(), BoxError>;
}

/// Decides whether a call runs, asks, or is refused. The first matching rule wins:
///
/// 1. filtered out by `include` / `exclude`: deny;
/// 2. an `ask` glob matches: ask;
/// 3. an `allow` glob matches: allow;
/// 4. the recorded approval hash equals the current definition hash: allow;
/// 5. site approval is enabled and a saved approval covers the call's site: allow;
/// 6. trusted, read-only, and not open-world: allow;
/// 7. otherwise the server's default approval.
pub(crate) fn decide(
    server: &ServerConfig,
    target: &Target<'_>,
    recorded: Option<&str>,
    current_hash: &str,
    site_approved: bool,
) -> Decision {
    if !server.filter.allows(target.name) {
        return Decision::Deny;
    }
    let closed = target.read_only && !target.open_world;
    let site_approved = server.sites && target.site.is_some() && site_approved;
    rules(
        server,
        target.name,
        closed,
        recorded,
        current_hash,
        site_approved,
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
        false,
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
    site_approved: bool,
) -> Decision {
    let policy = &server.policy;
    let hit = |patterns: &[String]| {
        patterns
            .iter()
            .any(|pattern| glob::matches(pattern, subject))
    };
    if hit(&policy.ask) {
        Decision::Ask
    } else if hit(&policy.allow) {
        Decision::Allow(Basis::ConfigAllow)
    } else if recorded == Some(current_hash) {
        Decision::Allow(Basis::Approval)
    } else if site_approved {
        Decision::Allow(Basis::Site)
    } else if policy.trust_read_only && closed {
        Decision::Allow(Basis::ReadOnly)
    } else {
        match policy.approval {
            ApprovalDefault::Allow => Decision::Allow(Basis::ServerAllow),
            ApprovalDefault::Ask => Decision::Ask,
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
