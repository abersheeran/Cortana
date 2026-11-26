use std::{
    collections::HashMap,
    path::PathBuf,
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
use cortana_mcp::{Authorization, Mcp, PromptInfo};
use cortana_memory::{DreamReport, Memory};
use cortana_shell::Shell;
use cortana_skills::Skills;
use cortana_topic::{Compactor, Topic};
use serde_json::{Value, json};
use tokio::{task::AbortHandle, time};

use crate::{
    loop_guard::LoopGuard,
    mcp_prompts::{clip, one_line},
    prompt_args, skill_commands,
};

pub(super) struct App {
    pub(super) agent: Arc<Agent>,
    pub(super) live: Live,
    conversations: Arc<Conversations>,
    mcp: Option<Mcp>,
    skills: Skills,
    home: Option<PathBuf>,
    ask: Option<Arc<dyn Ask>>,
    logins: Arc<Logins>,
}

pub(super) struct AppSettings {
    pub context_tokens: usize,
    /// Optional step limit per conversation reply or task run.
    pub max_steps: Option<usize>,
    pub persona: String,
    pub live: LiveConfig,
    pub claude_code: Option<ClaudeCode>,
    pub shell: Option<Shell>,
    pub mcp: Option<Mcp>,
    pub skills: Skills,
    pub home: Option<PathBuf>,
    /// Asks the owner for the required arguments `/mcp prompt` leaves out.
    pub ask: Option<Arc<dyn Ask>>,
}

/// Owner input and delivery for a conversation during a response.
#[async_trait]
pub(super) trait Conversation: Send + Sync {
    /// Take the first queued message if it matches the predicate.
    fn next_if(&self, accept: &dyn Fn(&str) -> bool) -> Option<String>;

    /// Send a message to the owner during the response.
    async fn send(&self, text: &str) -> Result<(), BoxError>;
}

/// A question to the owner of a conversation, answered with free text.
#[async_trait]
pub(super) trait Ask: Send + Sync {
    /// The owner's reply in the conversation on `tape`, verbatim, or `None` when they cancel.
    async fn ask(&self, tape: &str, question: &str) -> Result<Option<String>, BoxError>;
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
                context_tokens: settings.context_tokens,
            }),
        )?;
        let topic = Topic {
            judge,
            summarizer: model.clone(),
            context_tokens: settings.context_tokens,
        };
        let logins = Arc::new(Logins::default());
        let conversations = Arc::new(Conversations {
            active: Mutex::default(),
            logins: logins.clone(),
        });
        let mut builder = Agent::builder(model.clone())
            .store(store.clone())
            .system_prompt(settings.persona)
            .tool(memory.tool())
            .tool(memory.search_tool())
            .tool(conversations.reply_tool());
        if let Some(limit) = settings.max_steps {
            builder = builder.max_steps(limit);
        }
        if let Some(mcp) = &settings.mcp {
            // The catalog changes only with config and its cache, so it goes ahead of the
            // memory index and the clock to stay in the cached prompt prefix.
            builder = builder.hook(mcp.hook()).tool_source(mcp.tool_source());
        }
        builder = builder
            .hook(settings.skills.hook())
            .tool_source(settings.skills.tool_source())
            .hook(Arc::new(ConversationTopic(topic)))
            .hook(memory.hook())
            .hook(live.hook())
            .hook(Compactor::new(model, settings.context_tokens).hook())
            .hook(LoopGuard::wrap_up().hook())
            .hook(conversations.clone());
        if settings.claude_code.is_some() {
            builder = builder.hook(Arc::new(BackgroundClaudeCode));
        }
        for tool in memory
            .transcript_tools(store)
            .into_iter()
            .chain(live.tools())
            .chain(settings.claude_code.iter().flat_map(ClaudeCode::tools))
            .chain(settings.shell.iter().map(Shell::tool))
            .chain(settings.mcp.iter().flat_map(Mcp::tools))
        {
            builder = builder.tool(tool);
        }
        Ok(Self {
            agent: Arc::new(builder.build()),
            live,
            conversations,
            mcp: settings.mcp,
            skills: settings.skills,
            home: settings.home,
            ask: settings.ask,
            logins,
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
        // The address from an OAuth login carries an authorization code, so it never
        // reaches the model.
        if let Some(reply) = self.logins.finish(tape, input).await {
            return Ok(reply);
        }
        let prompt;
        let input = match command(input) {
            Some(ChatCommand::Dream) => return self.live.sleep().await,
            Some(ChatCommand::Skill) => {
                return Ok(skill_commands::respond(
                    &self.skills,
                    self.home.as_deref(),
                    tape,
                    skip_words(input, 1),
                    conversation.as_deref(),
                )
                .await);
            }
            // MCP commands never reach the model and do not count as activity, except that a
            // prompt from `/mcp prompt` runs as the owner's input.
            Some(ChatCommand::Mcp) => match self.mcp_command(tape, input).await {
                McpReply::Text(text) => return Ok(text),
                McpReply::Run(text) => {
                    prompt = text;
                    &prompt
                }
            },
            _ => input,
        };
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

    /// Answers `/mcp`, `/mcp login <server>`, `/mcp revoke <key>`, `/mcp revoke --all`, and
    /// `/mcp prompts [server]`, and renders `/mcp prompt <server> <name> [key=value …]` for a
    /// run; anything else gets usage.
    async fn mcp_command(&self, tape: &str, input: &str) -> McpReply {
        let Some(mcp) = &self.mcp else {
            return McpReply::Text(MCP_UNCONFIGURED.into());
        };
        let key = match input.split_whitespace().skip(1).collect::<Vec<_>>()[..] {
            [] => {
                let mut status = mcp.status();
                status.mounted = mcp.mounted(&self.agent.tape(tape)).await;
                return McpReply::Text(status.render());
            }
            ["login", server] => return McpReply::Text(self.logins.start(mcp, tape, server).await),
            ["revoke", "--all"] => None,
            ["revoke", key] => Some(key),
            ["prompts"] => return McpReply::Text(list_prompts(mcp, None).await),
            ["prompts", server] => return McpReply::Text(list_prompts(mcp, Some(server)).await),
            ["prompt", server, name, ..] => {
                let words = skip_words(input, 4);
                return match self.prompt(mcp, tape, server, name, words).await {
                    Ok(text) => McpReply::Run(text),
                    Err(text) => McpReply::Text(text),
                };
            }
            _ => return McpReply::Text(MCP_USAGE.into()),
        };
        McpReply::Text(match mcp.revoke(key).await {
            Ok(removed) if removed.is_empty() => match key {
                Some(key) => format!("没有找到 {key} 的授权记录。"),
                None => "没有已保存的授权记录。".into(),
            },
            Ok(removed) => format!("已撤销授权：\n- {}", removed.join("\n- ")),
            Err(error) => format!("撤销失败：{error}"),
        })
    }

    /// Renders the prompt `name` of `server` with the inline arguments in `words`, asking
    /// the owner for each required argument they leave out. The error is the reply.
    async fn prompt(
        &self,
        mcp: &Mcp,
        tape: &str,
        server: &str,
        name: &str,
        words: &str,
    ) -> Result<String, String> {
        let words = prompt_args::parse(words)?;
        let prompts = mcp
            .prompts(Some(server))
            .await
            .map_err(|error| format!("无法运行 prompt：{error}"))?;
        let Some(prompt) = prompts.into_iter().find(|prompt| prompt.name == name) else {
            return Err(missing_prompt(mcp, server, name));
        };
        let mut arguments = prompt_args::check(words, &prompt)?;
        for arg in &prompt.arguments {
            if !arg.required || arguments.contains_key(&arg.name) {
                continue;
            }
            let Some(ask) = &self.ask else {
                return Err(format!(
                    "缺少必填参数 {}，请写在命令里：/mcp prompt {server} {name} {}=…",
                    arg.name, arg.name
                ));
            };
            let mut question = format!("运行 {server} / {name} 需要参数 {}", arg.name);
            if let Some(description) = arg.description.as_deref().map(one_line)
                && !description.is_empty()
            {
                question.push_str(&format!("：{}", clip(&description, 500)));
            }
            match ask.ask(tape, &question).await {
                Ok(Some(value)) => arguments.insert(arg.name.clone(), value),
                Ok(None) => return Err("已取消运行 prompt。".into()),
                Err(error) => return Err(format!("无法询问参数 {}：{error}", arg.name)),
            };
        }
        mcp.render_prompt(server, name, arguments)
            .await
            .map_err(|error| format!("无法运行 prompt：{error}"))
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

const MCP_UNCONFIGURED: &str = "MCP 未配置。在 ~/.cortana/config.toml 里添加 [mcp] 段。";
const MCP_USAGE: &str = "用法：
/mcp：查看 MCP 服务器状态和已保存的授权
/mcp login <服务器>：登录使用 OAuth 的 HTTP 服务器，例如 /mcp login linear
/mcp revoke <名字>：撤销一条始终允许或已放行网站，例如 /mcp revoke github__create_issue 或 /mcp revoke edge/x.com
/mcp revoke --all：撤销全部已保存的授权
/mcp prompts [服务器]：列出 MCP 服务器提供的 prompt
/mcp prompt <服务器> <名字> [参数=值 …]：运行一个 prompt，例如 /mcp prompt notes standup team=core";

/// What an `/mcp` command answers.
enum McpReply {
    /// A reply to send as is.
    Text(String),
    /// A rendered prompt to run as the owner's input.
    Run(String),
}

/// The `/mcp prompts` reply for `server`, or for every server.
async fn list_prompts(mcp: &Mcp, server: Option<&str>) -> String {
    let prompts = match mcp.prompts(server).await {
        Ok(prompts) => prompts,
        Err(error) => return format!("无法列出 prompts：{error}"),
    };
    if prompts.is_empty() {
        return "没有可用的 MCP prompt。".into();
    }
    let mut text = String::from("MCP prompts：");
    for prompt in &prompts {
        text.push_str(&prompt_line(prompt));
    }
    text.push_str(
        "\n\n运行：/mcp prompt <服务器> <名字> [参数=值 …]。* 表示必填，没写的必填参数会逐个询问。",
    );
    text
}

/// One prompt in the `/mcp prompts` list, with its arguments on a second line.
fn prompt_line(prompt: &PromptInfo) -> String {
    let mut line = format!("\n- {} / {}", prompt.server, prompt.name);
    if let Some(title) = prompt.title.as_deref().map(one_line)
        && !title.is_empty()
        && title != prompt.name
    {
        line.push_str(&format!("（{}）", clip(&title, 100)));
    }
    if let Some(description) = prompt.description.as_deref().map(one_line)
        && !description.is_empty()
    {
        line.push_str(&format!("：{}", clip(&description, 200)));
    }
    if !prompt.arguments.is_empty() {
        line.push_str(&format!("\n  参数：{}", prompt_args::signature(prompt)));
    }
    line
}

/// Why `server` has no prompt `name`, with the server's failure when it could not connect.
fn missing_prompt(mcp: &Mcp, server: &str, name: &str) -> String {
    let mut text = format!("{server} 没有名为 {name} 的 prompt。");
    let failure = mcp
        .status()
        .servers
        .into_iter()
        .find(|status| status.name == server)
        .and_then(|status| status.last_error);
    match failure {
        Some(error) => text.push_str(&format!("服务器不可用：{error}")),
        None => text.push_str(&format!("发送 /mcp prompts {server} 查看它提供的 prompt。")),
    }
    text
}

/// `text` after its first `count` whitespace-separated words.
fn skip_words(text: &str, count: usize) -> &str {
    let mut rest = text;
    for _ in 0..count {
        rest = rest.trim_start();
        rest = &rest[rest.find(char::is_whitespace).unwrap_or(rest.len())..];
    }
    rest
}

#[derive(PartialEq, Eq)]
enum ChatCommand {
    Dream,
    Mcp,
    Skill,
    Start,
}

fn command(text: &str) -> Option<ChatCommand> {
    if text.trim() == "/dream" {
        return Some(ChatCommand::Dream);
    }
    match text.split_whitespace().next()? {
        "/start" => Some(ChatCommand::Start),
        "/mcp" => Some(ChatCommand::Mcp),
        "/skill" => Some(ChatCommand::Skill),
        _ => None,
    }
}

/// OAuth logins started with `/mcp login`, at most one per conversation.
#[derive(Default)]
struct Logins(Mutex<HashMap<String, Arc<Login>>>);

/// A login waiting for the owner to paste the address, or for the browser to reach the
/// loopback listener when it runs on the same machine.
struct Login {
    authorization: Authorization,
    listener: Mutex<Option<AbortHandle>>,
}

impl Login {
    /// Stops listening for the browser, which frees the loopback port.
    fn stop(&self) {
        if let Some(listener) = self.listener.lock().unwrap().take() {
            listener.abort();
        }
    }
}

impl Logins {
    /// Starts a login to `server` in this conversation, replacing an earlier one, and
    /// returns the link for the owner.
    async fn start(self: &Arc<Self>, mcp: &Mcp, tape: &str, server: &str) -> String {
        let authorization = match mcp.authorize(server).await {
            Ok(authorization) => authorization,
            Err(error) => return format!("无法开始登录：{error}"),
        };
        let mut text = format!(
            "在浏览器中打开下面的链接登录 {}，10 分钟内有效：\n{}\n\n授权后浏览器会跳到一个新地址，页面打不开也没关系，把地址栏里的完整地址回复给我。",
            authorization.server(),
            authorization.url()
        );
        let listens = authorization.listens();
        if listens {
            text.push_str("浏览器和 Cortana 在同一台机器上时，授权后会自动完成。");
        }
        let login = Arc::new(Login {
            authorization,
            listener: Mutex::default(),
        });
        if listens {
            let logins = Arc::downgrade(self);
            let tape = tape.to_owned();
            let serving = Arc::downgrade(&login);
            let task = tokio::spawn(async move {
                let Some(login) = serving.upgrade() else {
                    return;
                };
                let deadline = login.authorization.expires_at();
                let served = time::timeout_at(deadline, async {
                    loop {
                        match login.authorization.callback().await {
                            Err(error) if error.can_retry() => continue,
                            result => return result,
                        }
                    }
                })
                .await;
                // An expired link stays so that a late paste still gets an answer.
                if let (Ok(_), Some(logins)) = (served, logins.upgrade()) {
                    logins.remove(&tape, &login);
                }
            });
            *login.listener.lock().unwrap() = Some(task.abort_handle());
        }
        if let Some(earlier) = self.0.lock().unwrap().insert(tape.to_owned(), login) {
            earlier.stop();
        }
        text
    }

    /// Whether `text` is the address of this conversation's login.
    fn is_callback(&self, tape: &str, text: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(tape)
            .is_some_and(|login| login.authorization.is_callback(text))
    }

    /// Completes this conversation's login when `text` is its address, and returns the reply.
    async fn finish(&self, tape: &str, text: &str) -> Option<String> {
        let login = self
            .0
            .lock()
            .unwrap()
            .get(tape)
            .filter(|login| login.authorization.is_callback(text))
            .cloned()?;
        let server = login.authorization.server();
        let reply = match login.authorization.complete(text).await {
            Ok(()) => format!("已登录 {server}。"),
            Err(error) if error.can_retry() => {
                return Some(format!(
                    "还没有登录 {server}：{error}。请回复授权后浏览器地址栏里的完整地址。"
                ));
            }
            Err(error) => {
                format!("登录 {server} 失败：{error}。发送 /mcp login {server} 重新开始。")
            }
        };
        self.remove(tape, &login);
        Some(reply)
    }

    /// Forgets `login` unless a newer login replaced it.
    fn remove(&self, tape: &str, login: &Arc<Login>) {
        let mut logins = self.0.lock().unwrap();
        if logins
            .get(tape)
            .is_some_and(|current| Arc::ptr_eq(current, login))
        {
            logins.remove(tape);
        }
        login.stop();
    }
}

struct Conversations {
    active: Mutex<HashMap<String, Arc<dyn Conversation>>>,
    logins: Arc<Logins>,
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

pub(super) const INTERJECTION_FRAME: &str = "[Sent while you were working. Answer with reply now if it should reach the owner before your final reply. Start independent new work as a background task. Carry on unless this changes or stops your work.]\n";

#[async_trait]
impl Hook for Conversations {
    async fn on_step_start(&self, run: &RunContext) -> Result<(), BoxError> {
        let Some(conversation) = self.get(run.tape.name()) else {
            return Ok(());
        };
        let tape = run.tape.name();
        while let Some(text) = conversation
            .next_if(&|text| command(text).is_none() && !self.logins.is_callback(tape, text))
        {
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
    context_tokens: usize,
}

#[async_trait]
impl Sleeper for MemorySleeper {
    async fn sleep(&self) -> Result<String, BoxError> {
        consolidate(
            &self.memory,
            self.model.clone(),
            self.store.clone(),
            self.context_tokens,
        )
        .await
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
    context_tokens: usize,
) -> Result<String, BoxError> {
    let report = memory
        .dream_with_hooks(
            model.clone(),
            store,
            vec![
                Compactor::new(model, context_tokens).hook(),
                LoopGuard::fail().hook(),
            ],
        )
        .await?;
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
