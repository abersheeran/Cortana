//! Cortana's embeddable model, tool, hook, and tape loop.
//!
//! Build an [Agent] from caller-supplied components. Each step reconstructs model
//! context from a [Tape], and each [Hook] can observe or intercept the loop.
#![warn(missing_docs)]

mod agent;
mod context;
mod error;
mod hook;
mod message;
mod model;
mod store;
mod tape;
mod tool;

pub use agent::{Agent, AgentBuilder, RunEvent, RunOptions, RunOutput};
pub use context::{Context, LastAnchor};
pub use error::{BoxError, Error, ModelError};
pub use hook::{Hook, RunContext, ToolDecision};
pub use message::{AssistantMessage, Image, Message, ToolCall, ToolResult};
pub use model::{Delta, LlmRequest, LlmResponse, Model, ToolSpec, Usage};
pub use store::{InMemoryTapeStore, JsonlTapeStore};
pub use tape::{EntryKind, Tape, TapeEntry, TapeStore};
pub use tool::{Tool, ToolContext, ToolError, ToolSource, tool};
