//! Lifecycle hooks observe the loop and intercept work before it starts.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value};

use crate::{BoxError, Error, LlmRequest, LlmResponse, RunOutput, Tape, ToolCall, ToolResult};

/// Information shared with hooks and tools during a run.
#[derive(Clone)]
pub struct RunContext {
    /// Identifier attached to the run's tape entries.
    pub run_id: String,
    /// Tape on which the run is executing.
    pub tape: Tape,
    /// Read-only state supplied by the caller.
    pub state: Arc<Map<String, Value>>,
    /// Current step, starting at one. Zero means no step has started.
    pub step: usize,
}

/// A before-tool hook's decision for a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolDecision {
    /// Continue to the next hook or execute the tool.
    Proceed,
    /// Return an error result with this message.
    Deny(String),
    /// Use this successful result in place of executing the tool.
    Replace(String),
}

/// An observer or interceptor registered on an agent.
///
/// Hooks run in registration order. A decision stops the remaining before
/// hooks for that call. An error stops hook dispatch and fails the run.
#[async_trait]
pub trait Hook: Send + Sync {
    /// Observe a run before its input is recorded.
    async fn on_run_start(&self, _run: &RunContext, _prompt: &str) -> Result<(), BoxError> {
        Ok(())
    }

    /// Observe the start of a step before its tape is read.
    async fn on_step_start(&self, _run: &RunContext) -> Result<(), BoxError> {
        Ok(())
    }

    /// Edit the request or return final text to skip the model call.
    async fn before_llm_call(
        &self,
        _run: &RunContext,
        _request: &mut LlmRequest,
    ) -> Result<Option<String>, BoxError> {
        Ok(None)
    }

    /// Observe the response, including a zero-usage response supplied by a hook.
    async fn after_llm_call(
        &self,
        _run: &RunContext,
        _request: &LlmRequest,
        _response: &LlmResponse,
    ) -> Result<(), BoxError> {
        Ok(())
    }

    /// Edit tool arguments or decide the result before execution.
    ///
    /// The call ID and name are fixed by the recorded assistant message.
    /// Calls rejected by [`LlmRequest::disable_tool_calls`] skip this hook.
    async fn before_tool_call(
        &self,
        _run: &RunContext,
        _call: &mut ToolCall,
    ) -> Result<ToolDecision, BoxError> {
        Ok(ToolDecision::Proceed)
    }

    /// Observe a recorded tool result, including errors, denials, and replacements.
    async fn after_tool_call(
        &self,
        _run: &RunContext,
        _call: &ToolCall,
        _result: &ToolResult,
    ) -> Result<(), BoxError> {
        Ok(())
    }

    /// Observe the loop's outcome after the run event has been attempted.
    async fn on_run_end(
        &self,
        _run: &RunContext,
        _outcome: Result<&RunOutput, &Error>,
    ) -> Result<(), BoxError> {
        Ok(())
    }

    /// Observe a run that ended without completing [`Self::on_run_end`], such as task
    /// cancellation or a failure before finalization after [`Self::on_run_start`] succeeded.
    ///
    /// Called synchronously during drop; implementations must not block.
    fn on_run_cancel(&self, _run: &RunContext) {}
}
