//! Agent assembly and the run loop over model calls, tools, hooks, and tape.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use futures::future::join_all;
use serde_json::{Map, Value, json};

use crate::{
    AssistantMessage, BoxError, Context, Delta, EntryKind, Error, Hook, InMemoryTapeStore,
    LastAnchor, LlmRequest, LlmResponse, Message, Model, RunContext, Tape, TapeStore, Tool,
    ToolCall, ToolContext, ToolDecision, ToolResult, ToolSource, ToolSpec, Usage,
    tape::unix_millis,
};

const FINAL_STEP_PROMPT: &str = "This is the last step allowed for this request, so tool calls are disabled. Do not call tools. Reply now from what you have already done: give your findings and conclusions so far, and say what remains unfinished so the user can ask you to continue.";

/// Incremental output delivered to the caller during a run.
#[derive(Clone, Debug, PartialEq)]
pub enum RunEvent {
    /// A fragment of visible text.
    Text(String),
    /// A fragment of model reasoning.
    Reasoning(String),
    /// Discard previously emitted streaming text and reasoning for the current step before retrying.
    Reset,
    /// A tool call before execution or rejection.
    ToolStart(ToolCall),
    /// A tool result after it has been recorded and observed by after-hooks.
    ToolEnd(ToolResult),
}

/// Caller inputs for a single run.
#[derive(Default)]
pub struct RunOptions<'a> {
    /// Read-only JSON state shared by hooks and tools.
    pub state: Arc<Map<String, Value>>,
    /// Optional synchronous callback for events, borrowed for the run's duration.
    pub on_event: Option<&'a mut (dyn FnMut(RunEvent) + Send)>,
}

impl RunOptions<'_> {
    fn emit(&mut self, event: RunEvent) {
        if let Some(callback) = &mut self.on_event {
            callback(event);
        }
    }
}

/// The final answer and accounting for a successful run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunOutput {
    /// Identifier attached to the run's tape entries.
    pub run_id: String,
    /// Text of the final assistant reply.
    pub text: String,
    /// Number of steps taken.
    pub steps: usize,
    /// Total token usage across the run.
    pub usage: Usage,
}

/// Assembled components for running conversations on tapes.
pub struct Agent {
    model: Arc<dyn Model>,
    system_prompt: String,
    tools: BTreeMap<String, RegisteredTool>,
    tool_sources: Vec<Arc<dyn ToolSource>>,
    hooks: Vec<Arc<dyn Hook>>,
    store: Arc<dyn TapeStore>,
    context: Arc<dyn Context>,
    max_steps: Option<usize>,
}

struct RegisteredTool {
    spec: ToolSpec,
    tool: Arc<dyn Tool>,
}

struct CancelGuard<'a> {
    run: RunContext,
    hooks: &'a [Arc<dyn Hook>],
    started: usize,
    ended: usize,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        for hook in &self.hooks[self.ended..self.started] {
            hook.on_run_cancel(&self.run);
        }
    }
}

/// Assembles an [Agent] from a model and optional components.
#[must_use]
pub struct AgentBuilder {
    agent: Agent,
}

impl AgentBuilder {
    /// Set the system prompt sent on every step.
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.agent.system_prompt = prompt.into();
        self
    }

    /// Register a tool by its spec name. A later registration replaces it.
    pub fn tool(mut self, tool: Arc<dyn Tool>) -> Self {
        let spec = tool.spec();
        let name = spec.name.clone();
        self.agent.tools.insert(name, RegisteredTool { spec, tool });
        self
    }

    /// Register a source of per-step tools after the earlier ones. See [ToolSource].
    pub fn tool_source(mut self, source: Arc<dyn ToolSource>) -> Self {
        self.agent.tool_sources.push(source);
        self
    }

    /// Register a hook at the end of the dispatch order.
    pub fn hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.agent.hooks.push(hook);
        self
    }

    /// Provide the store used by [Agent::tape].
    pub fn store(mut self, store: Arc<dyn TapeStore>) -> Self {
        self.agent.store = store;
        self
    }

    /// Select how tape entries are projected into model context.
    pub fn context(mut self, context: Arc<dyn Context>) -> Self {
        self.agent.context = context;
        self
    }

    /// Set a hard limit on the number of steps in a run.
    ///
    /// The last permitted step keeps the tool definitions, disables tool calls,
    /// and asks the model to wrap up in text. A successful run whose
    /// [`RunOutput::steps`] equals the limit wrapped up on that step.
    /// With a limit of one, the only step is the wrap-up. A limit of zero permits no steps.
    pub fn max_steps(mut self, max_steps: usize) -> Self {
        self.agent.max_steps = Some(max_steps);
        self
    }

    /// Finish assembling the agent.
    pub fn build(self) -> Agent {
        self.agent
    }
}

impl Agent {
    /// Start a builder with an in-memory store, [LastAnchor] context, and unlimited steps.
    ///
    /// Use [AgentBuilder::max_steps] to set a hard limit.
    pub fn builder(model: Arc<dyn Model>) -> AgentBuilder {
        AgentBuilder {
            agent: Self {
                model,
                system_prompt: String::new(),
                tools: BTreeMap::new(),
                tool_sources: Vec::new(),
                hooks: Vec::new(),
                store: Arc::new(InMemoryTapeStore::default()),
                context: Arc::new(LastAnchor),
                max_steps: None,
            },
        }
    }

    /// Open a named tape on the agent's store.
    pub fn tape(&self, name: impl Into<Arc<str>>) -> Tape {
        Tape::new(name, Arc::clone(&self.store))
    }

    /// Process a user prompt until the model supplies a final answer.
    ///
    /// Callers serialize runs on the same tape. Dropping the future cancels the
    /// run and preserves tape records already written.
    /// Once the input is recorded, the run event captures the loop outcome
    /// before end hooks run.
    pub async fn run(
        &self,
        tape: &Tape,
        prompt: &str,
        options: RunOptions<'_>,
    ) -> Result<RunOutput, Error> {
        self.run_with_meta(tape, prompt, Map::new(), options).await
    }

    /// Process a user prompt with caller metadata on its initial tape entry.
    /// The generated run ID takes precedence over a caller-supplied `run_id`.
    pub async fn run_with_meta(
        &self,
        tape: &Tape,
        prompt: &str,
        input_meta: Map<String, Value>,
        options: RunOptions<'_>,
    ) -> Result<RunOutput, Error> {
        self.run_inner(tape, Some((prompt, input_meta)), options)
            .await
    }

    /// Continue from the tape's existing context without recording a new user message.
    /// Start hooks receive an empty prompt. Callers serialize runs on the same tape.
    pub async fn continue_run(
        &self,
        tape: &Tape,
        options: RunOptions<'_>,
    ) -> Result<RunOutput, Error> {
        self.run_inner(tape, None, options).await
    }

    async fn run_inner(
        &self,
        tape: &Tape,
        input: Option<(&str, Map<String, Value>)>,
        mut options: RunOptions<'_>,
    ) -> Result<RunOutput, Error> {
        // Pending step and hook futures drop before this guard.
        let mut guard = CancelGuard {
            run: RunContext {
                run_id: new_run_id(),
                tape: tape.clone(),
                state: Arc::clone(&options.state),
                step: 0,
            },
            hooks: &self.hooks,
            started: 0,
            ended: 0,
        };
        let prompt = input.as_ref().map_or("", |(prompt, _)| *prompt);
        for hook in &self.hooks {
            hook.on_run_start(&guard.run, prompt)
                .await
                .map_err(hook_error("on_run_start"))?;
            guard.started += 1;
        }

        if let Some((prompt, mut input_meta)) = input {
            input_meta.insert("run_id".into(), json!(guard.run.run_id));
            tape.append(
                EntryKind::Message(Message::User(prompt.to_owned())),
                Value::Object(input_meta),
            )
            .await
            .map_err(Error::Store)?;
        }
        let mut usage = Usage::default();
        let mut last_input_tokens = None;
        let outcome = self
            .run_steps(
                &mut guard.run,
                &mut usage,
                &mut last_input_tokens,
                &mut options,
            )
            .await
            .map(|text| RunOutput {
                run_id: guard.run.run_id.clone(),
                text,
                steps: guard.run.step,
                usage,
            });

        let mut data = json!({
            "run_id": guard.run.run_id,
            "status": if outcome.is_ok() { "ok" } else { "error" },
            "steps": guard.run.step,
            "usage": usage,
        });
        if let Some(tokens) = last_input_tokens {
            data["last_input_tokens"] = json!(tokens);
        }
        if let Err(error) = &outcome {
            data["error"] = json!(error.to_string());
            if let Some(error) = error.model_error() {
                data["retryable"] = json!(error.is_retryable());
                if let Some(status) = error.status() {
                    data["status_code"] = json!(status);
                }
            }
        }
        let event = EntryKind::Event {
            name: "run".into(),
            data,
        };
        let _ = record(&guard.run, event).await;

        for hook in &self.hooks {
            let result = hook.on_run_end(&guard.run, outcome.as_ref()).await;
            guard.ended += 1;
            if let Err(error) = result {
                return outcome.and(Err(hook_error("on_run_end")(error)));
            }
        }
        outcome
    }

    async fn run_steps(
        &self,
        run: &mut RunContext,
        usage: &mut Usage,
        last_input_tokens: &mut Option<u64>,
        options: &mut RunOptions<'_>,
    ) -> Result<String, Error> {
        if self.max_steps == Some(0) {
            return Err(Error::MaxSteps { limit: 0 });
        }
        for step in 1usize.. {
            run.step = step;
            for hook in &self.hooks {
                hook.on_step_start(run)
                    .await
                    .map_err(hook_error("on_step_start"))?;
            }
            let entries = run.tape.entries().await.map_err(Error::Store)?;
            let added = self.source_tools(run).await?;
            let final_step = self.max_steps == Some(step);
            let mut system = self.system_prompt.clone();
            if final_step {
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(FINAL_STEP_PROMPT);
            }
            let request = LlmRequest {
                system,
                messages: self.context.messages(&entries),
                user_images: Default::default(),
                tools: self
                    .tools
                    .values()
                    .chain(&added)
                    .map(|entry| entry.spec.clone())
                    .collect(),
                disable_tool_calls: final_step,
            };
            let (message, disable_tool_calls) = self
                .complete(run, request, usage, last_input_tokens, options)
                .await?;
            record(run, EntryKind::Message(Message::Assistant(message.clone()))).await?;
            if message.tool_calls.is_empty() {
                return Ok(message.content);
            }
            if final_step {
                return Err(Error::MaxSteps { limit: step });
            }
            self.run_tools(run, &added, message.tool_calls, disable_tool_calls, options)
                .await?;
        }
        unreachable!("step iteration is unbounded")
    }

    /// The source tools of this step, in source order, without names already taken.
    async fn source_tools(&self, run: &RunContext) -> Result<Vec<RegisteredTool>, Error> {
        let mut added: Vec<RegisteredTool> = Vec::new();
        for source in &self.tool_sources {
            for tool in source.tools(run).await.map_err(Error::ToolSource)? {
                let spec = tool.spec();
                let taken = self.tools.contains_key(&spec.name)
                    || added.iter().any(|entry| entry.spec.name == spec.name);
                if !taken {
                    added.push(RegisteredTool { spec, tool });
                }
            }
        }
        Ok(added)
    }

    async fn complete(
        &self,
        run: &RunContext,
        mut request: LlmRequest,
        usage: &mut Usage,
        last_input_tokens: &mut Option<u64>,
        options: &mut RunOptions<'_>,
    ) -> Result<(AssistantMessage, bool), Error> {
        let mut finish = None;
        for hook in &self.hooks {
            finish = hook
                .before_llm_call(run, &mut request)
                .await
                .map_err(hook_error("before_llm_call"))?;
            if finish.is_some() {
                break;
            }
        }
        let response = if let Some(text) = finish {
            options.emit(RunEvent::Text(text.clone()));
            LlmResponse {
                message: AssistantMessage {
                    content: text,
                    ..Default::default()
                },
                usage: Usage::default(),
            }
        } else {
            self.model
                .complete(&request, &mut |delta| {
                    options.emit(match delta {
                        Delta::Text(text) => RunEvent::Text(text),
                        Delta::Reasoning(text) => RunEvent::Reasoning(text),
                        Delta::Reset => RunEvent::Reset,
                    });
                })
                .await
                .map_err(Error::Model)?
        };
        *usage += response.usage;
        *last_input_tokens =
            (response.usage.input_tokens > 0).then_some(response.usage.input_tokens);
        for hook in &self.hooks {
            hook.after_llm_call(run, &request, &response)
                .await
                .map_err(hook_error("after_llm_call"))?;
        }
        Ok((response.message, request.disable_tool_calls))
    }

    async fn run_tools(
        &self,
        run: &RunContext,
        added: &[RegisteredTool],
        calls: Vec<ToolCall>,
        disable_tool_calls: bool,
        options: &mut RunOptions<'_>,
    ) -> Result<(), Error> {
        let mut pending = Vec::with_capacity(calls.len());
        for mut call in calls {
            if disable_tool_calls {
                pending.push((
                    call,
                    ToolDecision::Deny(
                        "tool calls are disabled for this step; reply directly in text".into(),
                    ),
                ));
                continue;
            }
            let (id, name) = (call.id.clone(), call.name.clone());
            let mut decision = ToolDecision::Proceed;
            for hook in &self.hooks {
                decision = hook
                    .before_tool_call(run, &mut call)
                    .await
                    .map_err(hook_error("before_tool_call"))?;
                call.id.clone_from(&id);
                call.name.clone_from(&name);
                if decision != ToolDecision::Proceed {
                    break;
                }
            }
            pending.push((call, decision));
        }
        for (call, _) in &pending {
            options.emit(RunEvent::ToolStart(call.clone()));
        }
        let results = join_all(pending.into_iter().map(|(call, decision)| async move {
            let result = self.execute_tool(run, added, &call, decision).await;
            (call, result)
        }))
        .await;
        for (call, result) in results {
            record(run, EntryKind::Message(Message::Tool(result.clone()))).await?;
            for hook in &self.hooks {
                hook.after_tool_call(run, &call, &result)
                    .await
                    .map_err(hook_error("after_tool_call"))?;
            }
            options.emit(RunEvent::ToolEnd(result));
        }
        Ok(())
    }

    async fn execute_tool(
        &self,
        run: &RunContext,
        added: &[RegisteredTool],
        call: &ToolCall,
        decision: ToolDecision,
    ) -> ToolResult {
        let outcome = match decision {
            ToolDecision::Deny(reason) => Err(reason.into()),
            ToolDecision::Replace(content) => Ok(content),
            ToolDecision::Proceed if call.arguments.is_string() => {
                Err("tool arguments are not valid JSON".into())
            }
            ToolDecision::Proceed => match self
                .tools
                .get(&call.name)
                .or_else(|| added.iter().find(|entry| entry.spec.name == call.name))
            {
                Some(tool) => {
                    let context = ToolContext {
                        run: run.clone(),
                        call: call.clone(),
                    };
                    tool.tool.call(&context, call.arguments.clone()).await
                }
                None => Err(format!("unknown tool '{}'", call.name).into()),
            },
        };
        let (content, is_error) = match outcome {
            Ok(content) => (content, false),
            Err(error) => (error.to_string(), true),
        };
        ToolResult {
            call_id: call.id.clone(),
            name: call.name.clone(),
            content,
            is_error,
            images: Vec::new(),
        }
    }
}

async fn record(run: &RunContext, kind: EntryKind) -> Result<(), Error> {
    run.tape
        .append(kind, json!({"run_id": run.run_id}))
        .await
        .map_err(Error::Store)?;
    Ok(())
}

fn hook_error(stage: &'static str) -> impl FnOnce(BoxError) -> Error {
    move |source| Error::Hook { stage, source }
}

fn new_run_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let millis = unix_millis();
    let pid = std::process::id();
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{millis:x}-{pid:x}-{sequence:x}")
}
