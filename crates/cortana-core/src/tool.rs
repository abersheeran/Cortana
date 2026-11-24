//! Tools are caller-supplied async operations with a model-facing schema.

use std::{future::Future, sync::Arc};

use async_trait::async_trait;
use serde_json::Value;

use crate::{BoxError, RunContext, ToolCall, ToolSpec};

/// A tool failure. Standard thread-safe errors convert through `?`.
pub type ToolError = BoxError;

/// The run and invocation available to a tool.
#[derive(Clone)]
pub struct ToolContext {
    /// Run information, including the tape and caller state.
    pub run: RunContext,
    /// The call with any argument changes made by hooks.
    pub call: ToolCall,
}

/// A callable operation that can be exposed to the model.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Describe the tool and its arguments.
    fn spec(&self) -> ToolSpec;

    /// Execute a call. Validate arguments against any tool-specific requirements here.
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<String, ToolError>;
}

/// Build a tool from an async-producing closure, such as `|ctx, args| async move { … }`.
///
/// The closure receives an owned context so its future can keep it across awaits.
pub fn tool<F, Fut>(
    name: impl Into<String>,
    description: impl Into<String>,
    parameters: Value,
    handler: F,
) -> Arc<dyn Tool>
where
    F: Fn(ToolContext, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<String, ToolError>> + Send,
{
    Arc::new(ClosureTool {
        spec: ToolSpec {
            name: name.into(),
            description: description.into(),
            parameters,
        },
        handler,
    })
}

struct ClosureTool<F> {
    spec: ToolSpec,
    handler: F,
}

#[async_trait]
impl<F, Fut> Tool for ClosureTool<F>
where
    F: Fn(ToolContext, Value) -> Fut + Send + Sync,
    Fut: Future<Output = Result<String, ToolError>> + Send,
{
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<String, ToolError> {
        (self.handler)(ctx.clone(), args).await
    }
}
