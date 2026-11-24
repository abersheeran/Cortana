use std::sync::Arc;

use async_trait::async_trait;
use cortana_channel_telegram::{Handler, Incoming};
use cortana_claude_code::ClaudeCode;
use cortana_core::{
    Agent, BoxError, Hook, Model, RunContext, RunEvent, RunOptions, TapeStore, ToolCall,
    ToolDecision,
};
use cortana_live::{Live, LiveConfig, Sleeper};
use cortana_memory::{DreamReport, Memory};
use cortana_topic::Topic;

pub(super) struct App {
    pub(super) agent: Arc<Agent>,
    pub(super) live: Live,
}

pub(super) struct AppSettings {
    pub context_tokens: usize,
    pub persona: String,
    pub live: LiveConfig,
    pub claude_code: Option<ClaudeCode>,
}

impl App {
    pub(super) fn new(
        model: Arc<dyn Model>,
        judge: Arc<dyn Model>,
        store: Arc<dyn TapeStore>,
        memory: Memory,
        settings: AppSettings,
    ) -> Result<Self, BoxError> {
        let live = Live::open(
            settings.live,
            Arc::new(MemorySleeper {
                memory: memory.clone(),
                model: model.clone(),
                store: store.clone(),
            }),
        )?;
        let topic = Topic {
            judge,
            summarizer: model.clone(),
            context_tokens: settings.context_tokens,
        };
        let mut builder = Agent::builder(model)
            .store(store.clone())
            .system_prompt(settings.persona)
            .tool(memory.tool())
            .tool(memory.search_tool())
            .hook(topic.hook())
            .hook(memory.hook())
            .hook(live.hook());
        if settings.claude_code.is_some() {
            builder = builder.hook(Arc::new(BackgroundClaudeCode));
        }
        for tool in memory
            .transcript_tools(store)
            .into_iter()
            .chain(live.tools())
            .chain(settings.claude_code.iter().flat_map(ClaudeCode::tools))
        {
            builder = builder.tool(tool);
        }
        Ok(Self {
            agent: Arc::new(builder.build()),
            live,
        })
    }

    pub(super) async fn respond(
        &self,
        tape: &str,
        input: &str,
        on_event: Option<&mut (dyn FnMut(RunEvent) + Send)>,
    ) -> Result<String, BoxError> {
        if input.trim() == "/dream" {
            return self.live.sleep().await;
        }
        let _turn = self.live.turn(tape).await;
        let tape = self.agent.tape(tape);
        let result = self
            .agent
            .run(
                &tape,
                input,
                RunOptions {
                    on_event,
                    ..Default::default()
                },
            )
            .await?;
        Ok(result.text)
    }
}

/// Keeps Claude Code turns in background tasks so they never block a conversation.
struct BackgroundClaudeCode;

const FOREGROUND_CLAUDE_CODE: &str = "Claude Code only runs in scheduled tasks because a turn can take many minutes and would keep the owner waiting. Create a background task with task_create. Give it a self-contained prompt with the goal, the directory or session to continue, and how to check the result. Then tell the owner the work has started.";

#[async_trait]
impl Hook for BackgroundClaudeCode {
    async fn before_tool_call(
        &self,
        run: &RunContext,
        call: &mut ToolCall,
    ) -> Result<ToolDecision, BoxError> {
        // Task runs report the conversation they came from; a conversation is its own origin.
        if call.name == "claude_code" && cortana_live::origin(run) == run.tape.name() {
            return Ok(ToolDecision::Deny(FOREGROUND_CLAUDE_CODE.into()));
        }
        Ok(ToolDecision::Proceed)
    }
}

struct MemorySleeper {
    memory: Memory,
    model: Arc<dyn Model>,
    store: Arc<dyn TapeStore>,
}

#[async_trait]
impl Sleeper for MemorySleeper {
    async fn sleep(&self) -> Result<String, BoxError> {
        consolidate(&self.memory, self.model.clone(), self.store.clone()).await
    }
}

#[async_trait]
impl Handler for App {
    async fn handle(&self, message: Incoming) -> Option<String> {
        if message.text.split_whitespace().next() == Some("/start") {
            return Some("Hi, I'm Cortana. Send me a message to get started.".into());
        }
        match self
            .respond(
                &format!("telegram:{}", message.chat_id),
                &message.text,
                None,
            )
            .await
        {
            Ok(mut text) if message.text.trim() == "/dream" => {
                if let Some((end, _)) = text.char_indices().nth(600) {
                    text.truncate(end);
                    text.push('…');
                }
                Some(text)
            }
            Ok(text) => Some(text),
            Err(error) => Some(format!("Error: {error}")),
        }
    }
}

pub(super) async fn consolidate(
    memory: &Memory,
    model: Arc<dyn Model>,
    store: Arc<dyn TapeStore>,
) -> Result<String, BoxError> {
    let report = memory.dream(model, store).await?;
    Ok(summarize(&report))
}

fn summarize(report: &DreamReport) -> String {
    if report.skipped {
        return "No new conversations to consolidate.".into();
    }
    let conversations = if report.tapes == 1 {
        "conversation"
    } else {
        "conversations"
    };
    format!(
        "Consolidated {} entries across {} {conversations} in {} steps ({} input tokens, {} output tokens).\n{}",
        report.entries,
        report.tapes,
        report.steps,
        report.usage.input_tokens,
        report.usage.output_tokens,
        report.text
    )
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;
