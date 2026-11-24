mod app;
mod claude_prompts;
mod config;
mod terminal;

use std::{
    env,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
};

use async_trait::async_trait;
use cortana_channel_telegram::Client as TelegramClient;
use cortana_claude_code::ClaudeCode;
use cortana_core::{BoxError, JsonlTapeStore, Model, RunEvent};
use cortana_live::Outbox;
use cortana_memory::Memory;
use cortana_provider_openai::OpenAiModel;
use cortana_provider_typesafe::TypeSafeModel;
use tokio::signal;
use tracing_subscriber::EnvFilter;

use app::{App, AppSettings, consolidate};
use claude_prompts::{OwnerPrompts, telegram_chat_id};
use config::{Command, Config, JudgeConfig};
use terminal::Terminal;

const CLI_TAPE: &str = "cli";

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), BoxError> {
    let (command, config_path) = Command::parse(&env::args().skip(1).collect::<Vec<_>>())?;
    if let Command::Help(text) = command {
        println!("{text}");
        return Ok(());
    }
    let config_path = match config_path {
        Some(path) => path,
        None => {
            let home = env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .ok_or("HOME must be set to locate the default config file. Use --config PATH to specify a file.")?;
            PathBuf::from(home).join(".cortana/config.toml")
        }
    };
    let config = Config::load(&config_path, matches!(command, Command::Telegram))?;
    let filter = match env::var("RUST_LOG") {
        Ok(value) => EnvFilter::try_new(value).map_err(|_| "RUST_LOG is not a valid log filter")?,
        Err(env::VarError::NotPresent) => EnvFilter::new("info"),
        Err(env::VarError::NotUnicode(_)) => return Err("RUST_LOG must contain UTF-8 text".into()),
    };
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(filter)
        .init();
    let model: Arc<dyn Model> = Arc::new(OpenAiModel::new(config.openai)?);
    let store = Arc::new(JsonlTapeStore::new(config.data_dir.join("tapes"))?);
    let memory = Memory::open(config.data_dir.join("memory"))?;
    let shutdown = async {
        if let Err(error) = signal::ctrl_c().await {
            tracing::error!(%error, "Failed to listen for Ctrl-C");
        }
    };
    if command == Command::Dream {
        return tokio::select! {
            result = consolidate(&memory, model, store) => result.map(|report| println!("{report}")),
            _ = shutdown => Ok(()),
        };
    }

    let judge: Arc<dyn Model> = match config.judge {
        Some(JudgeConfig::OpenAi(config)) => Arc::new(OpenAiModel::new(config)?),
        Some(JudgeConfig::TypeSafe(config)) => Arc::new(TypeSafeModel::new(config)?),
        None => model.clone(),
    };
    let owner = match command {
        Command::Chat => OwnerPrompts::Terminal(Terminal::default()),
        Command::Telegram => OwnerPrompts::Telegram(TelegramClient::new(
            config
                .telegram
                .as_ref()
                .expect("Telegram config was loaded"),
        )?),
        Command::Dream | Command::Help(_) => unreachable!(),
    };
    let claude_code = config
        .claude_code
        .map(|settings| ClaudeCode::open(settings, Arc::new(owner.clone())))
        .transpose()?;
    let app = Arc::new(App::new(
        model,
        judge,
        store,
        memory,
        AppSettings {
            context_tokens: config.context_tokens,
            persona: config.persona,
            live: config.live,
            claude_code,
        },
    )?);
    let outbox: Arc<dyn Outbox> = match &owner {
        OwnerPrompts::Terminal(_) => Arc::new(ChatOutbox),
        OwnerPrompts::Telegram(client) => Arc::new(TelegramOutbox(client.clone())),
    };
    let scheduler = tokio::spawn(app.live.clone().run(app.agent.clone(), outbox));
    let shutdown = async {
        shutdown.await;
        scheduler.abort();
    };
    let result = match owner {
        OwnerPrompts::Terminal(terminal) => tokio::select! {
            result = chat(&app, terminal) => result,
            _ = shutdown => Ok(()),
        },
        OwnerPrompts::Telegram(client) => {
            cortana_channel_telegram::run(client, app, shutdown).await
        }
    };
    scheduler.abort();
    let _ = scheduler.await;
    result
}

struct ChatOutbox;

#[async_trait]
impl Outbox for ChatOutbox {
    fn accepts(&self, tape: &str) -> bool {
        tape == CLI_TAPE
    }

    async fn send(&self, _: &str, text: &str) -> Result<(), BoxError> {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "\n{text}\n")?;
        stdout.flush()?;
        Ok(())
    }
}

struct TelegramOutbox(TelegramClient);

#[async_trait]
impl Outbox for TelegramOutbox {
    fn accepts(&self, tape: &str) -> bool {
        telegram_chat_id(tape).is_some()
    }

    async fn send(&self, tape: &str, text: &str) -> Result<(), BoxError> {
        self.0
            .send(
                telegram_chat_id(tape).ok_or("Invalid Telegram conversation")?,
                text,
            )
            .await
    }
}

async fn chat(app: &App, terminal: Terminal) -> Result<(), BoxError> {
    let mut lines = terminal.read_stdin()?;
    let mut stdout = io::stdout();
    loop {
        if stdout.is_terminal() {
            write!(stdout, "> ")?;
            stdout.flush()?;
        }
        let Some(line) = lines.recv().await else {
            break;
        };
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let mut streamed = false;
        let mut write_result = Ok(());
        let result = app
            .respond(
                CLI_TAPE,
                &line,
                Some(&mut |event| {
                    if let RunEvent::Text(delta) = event
                        && write_result.is_ok()
                    {
                        streamed = true;
                        write_result = stdout
                            .write_all(delta.as_bytes())
                            .and_then(|_| stdout.flush());
                    }
                }),
            )
            .await;
        write_result?;
        if streamed {
            writeln!(stdout)?;
        }
        match result {
            Ok(text) if !streamed => writeln!(stdout, "{text}")?,
            Err(error) => eprintln!("Error: {error}"),
            _ => (),
        }
    }
    Ok(())
}
