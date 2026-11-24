use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use cortana_channel_telegram::{Chat, Handler, Incoming};
use cortana_claude_code::ClaudeCode;
use cortana_core::{
    Agent, BoxError, EntryKind, Hook, Message, Model, RunContext, RunEvent, RunOptions, TapeStore,
    Tool, ToolCall, ToolDecision, tool,
};
use cortana_live::{Live, LiveConfig, Sleeper, origin};
use cortana_memory::{DreamReport, Memory};
use cortana_topic::Topic;
use serde_json::{Value, json};

pub(super) struct App {
    pub(super) agent: Arc<Agent>,
    pub(super) live: Live,
    conversations: Arc<Conversations>,
}

pub(super) struct AppSettings {
    pub context_tokens: usize,
    pub persona: String,
    pub live: LiveConfig,
    pub claude_code: Option<ClaudeCode>,
}

/// Owner input and delivery for a conversation during a response.
#[async_trait]
pub(super) trait Conversation: Send + Sync {
    /// Take the first queued message if it matches the predicate.
    fn next_if(&self, accept: &dyn Fn(&str) -> bool) -> Option<String>;

    /// Send a message to the owner during the response.
    async fn send(&self, text: &str) -> Result<(), BoxError>;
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
        let conversations = Arc::new(Conversations::default());
        let mut builder = Agent::builder(model)
            .store(store.clone())
            .system_prompt(settings.persona)
            .tool(memory.tool())
            .tool(memory.search_tool())
            .tool(conversations.reply_tool())
            .hook(Arc::new(ConversationTopic(topic)))
            .hook(memory.hook())
            .hook(live.hook())
            .hook(conversations.clone());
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
            conversations,
        })
    }

    /// Run an owner turn with optional access to queued input and early delivery.
    pub(super) async fn respond(
        &self,
        tape: &str,
        input: &str,
        conversation: Option<Arc<dyn Conversation>>,
        on_event: Option<&mut (dyn FnMut(RunEvent) + Send)>,
    ) -> Result<String, BoxError> {
        if command(input) == Some(ChatCommand::Dream) {
            return self.live.sleep().await;
        }
        let _turn = self.live.turn(tape).await;
        let _conversation =
            conversation.map(|conversation| self.conversations.register(tape, conversation));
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

    async fn telegram_reply(
        &self,
        chat_id: i64,
        input: &str,
        conversation: Arc<dyn Conversation>,
    ) -> String {
        let command = command(input);
        if command == Some(ChatCommand::Start) {
            return "Hi, I'm Cortana. Send me a message to get started.".into();
        }
        match self
            .respond(
                &format!("telegram:{chat_id}"),
                input,
                Some(conversation),
                None,
            )
            .await
        {
            Ok(mut text) if command == Some(ChatCommand::Dream) => {
                if let Some((end, _)) = text.char_indices().nth(600) {
                    text.truncate(end);
                    text.push('…');
                }
                text
            }
            Ok(text) => text,
            Err(error) => format!("Error: {error}"),
        }
    }
}

#[derive(PartialEq, Eq)]
enum ChatCommand {
    Dream,
    Start,
}

fn command(text: &str) -> Option<ChatCommand> {
    if text.trim() == "/dream" {
        Some(ChatCommand::Dream)
    } else if text.split_whitespace().next() == Some("/start") {
        Some(ChatCommand::Start)
    } else {
        None
    }
}

#[derive(Default)]
struct Conversations {
    active: Mutex<HashMap<String, Arc<dyn Conversation>>>,
}

impl Conversations {
    fn register<'a>(
        &'a self,
        tape: &'a str,
        conversation: Arc<dyn Conversation>,
    ) -> RegisteredConversation<'a> {
        self.active
            .lock()
            .unwrap()
            .insert(tape.into(), conversation);
        RegisteredConversation {
            conversations: self,
            tape,
        }
    }

    fn get(&self, tape: &str) -> Option<Arc<dyn Conversation>> {
        self.active.lock().unwrap().get(tape).cloned()
    }

    fn reply_tool(self: &Arc<Self>) -> Arc<dyn Tool> {
        let conversations = self.clone();
        tool(
            "reply",
            "Send a message to the owner in this conversation right away while you keep working. Use it to answer messages the owner sent while you were working, such as a progress question. Your final reply is delivered automatically. Avoid repeating the message there.",
            json!({"type":"object", "additionalProperties":false, "required":["text"], "properties":{
                "text":{"type":"string"}
            }}),
            move |ctx, args| {
                let conversation = conversations.get(ctx.run.tape.name());
                async move {
                    let conversation = conversation.ok_or("reply only works while answering the owner in a conversation. Final replies are delivered automatically.")?;
                    let text = args
                        .as_object()
                        .filter(|fields| fields.len() == 1)
                        .and_then(|fields| fields.get("text"))
                        .and_then(Value::as_str)
                        .ok_or("reply expects an object with a single string field named text")?;
                    conversation.send(text).await?;
                    Ok("Sent.".into())
                }
            },
        )
    }
}

struct RegisteredConversation<'a> {
    conversations: &'a Conversations,
    tape: &'a str,
}

impl Drop for RegisteredConversation<'_> {
    fn drop(&mut self) {
        self.conversations.active.lock().unwrap().remove(self.tape);
    }
}

const INTERJECTION_FRAME: &str = "[Sent while you were working. Answer with reply now if it should reach the owner before your final reply. Start independent new work as a background task. Carry on unless this changes or stops your work.]\n";

#[async_trait]
impl Hook for Conversations {
    async fn on_step_start(&self, run: &RunContext) -> Result<(), BoxError> {
        let Some(conversation) = self.get(run.tape.name()) else {
            return Ok(());
        };
        while let Some(text) = conversation.next_if(&|text| command(text).is_none()) {
            run.tape
                .append(
                    EntryKind::Message(Message::User(format!("{INTERJECTION_FRAME}{text}"))),
                    json!({"run_id": run.run_id}),
                )
                .await?;
        }
        Ok(())
    }
}

struct ConversationTopic(Topic);

#[async_trait]
impl Hook for ConversationTopic {
    async fn on_run_start(&self, run: &RunContext, prompt: &str) -> Result<(), BoxError> {
        if origin(run) == run.tape.name() {
            self.0.on_run_start(run, prompt).await?;
        }
        Ok(())
    }
}

/// Keeps Claude Code turns in background tasks so they never block a conversation.
struct BackgroundClaudeCode;

const FOREGROUND_CLAUDE_CODE: &str = "Claude Code only runs in scheduled tasks because a turn can take many minutes and would keep the owner waiting. Create a background task with task_create. Give it a self-contained prompt with the owner's requirements as stated, the context they rely on, the directory or session to continue, and how to check the result. Leave the design to Claude Code. Then tell the owner the work has started.";

#[async_trait]
impl Hook for BackgroundClaudeCode {
    async fn before_tool_call(
        &self,
        run: &RunContext,
        call: &mut ToolCall,
    ) -> Result<ToolDecision, BoxError> {
        // Task runs report the conversation they came from; a conversation is its own origin.
        if call.name == "claude_code" && origin(run) == run.tape.name() {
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
    async fn handle(&self, message: Incoming, chat: Chat) -> Option<String> {
        Some(
            self.telegram_reply(chat.id(), &message.text, Arc::new(chat))
                .await,
        )
    }
}

#[async_trait]
impl Conversation for Chat {
    fn next_if(&self, accept: &dyn Fn(&str) -> bool) -> Option<String> {
        Chat::next_if(self, |message| accept(&message.text)).map(|message| message.text)
    }

    async fn send(&self, text: &str) -> Result<(), BoxError> {
        Chat::send(self, text).await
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
