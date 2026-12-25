//! Owner-configured MCP servers behind on-demand meta-tools.
#![warn(missing_docs)]

mod approvals;
mod auth;
mod catalog;
mod config;
mod connect;
mod credentials;
mod files;
mod gateway;
mod glob;
mod http;
mod images;
mod inspect;
mod mount;
mod names;
mod policy;
mod prompts;
mod render;
mod resources;
mod server;
mod sites;
mod stdio;
mod tabs;
#[cfg(test)]
mod testing;
mod tools;

pub use auth::{Authorization, LoginError};
pub use config::{
    ApprovalDefault, HttpAuth, IsolatedBrowser, McpConfig, ServerConfig, ServerPolicy, ToolFilter,
    Transport,
};
pub use gateway::{Mcp, ServerStatus, Status};
pub use names::{NameError, ServerName, resource_key, split_id, tool_id};
pub use policy::{
    Approval, ApprovalRequest, Basis, BrowserPageContext, Decision, DeferredApproval,
    DeferredDecision, DeferredResult, InspectedElement, Owner, ResourceTarget, SiteActionReview,
    SiteActionSummary, Target, Warning,
};
pub use prompts::{PromptArg, PromptInfo};
pub use tabs::TabHold;

/// Whether an approved normalized host and port cover a site, including its subdomains.
pub fn site_matches(site: &str, approved: &str) -> bool {
    sites::matches(site, approved)
}
