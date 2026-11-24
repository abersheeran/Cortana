mod app;
mod config;

use std::{
    env,
    io::{self, BufRead, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
};

use async_trait::async_trait;
use cortana_channel_telegram::Client as TelegramClient;
use cortana_core::{BoxError, JsonlTapeStore, Model, RunEvent};
use cortana_live::Outbox;
use cortana_memory::Memory;
use cortana_provider_openai::OpenAiModel;
use cortana_provider_typesafe::TypeSafeModel;
use tokio::{signal, sync::mpsc};
use tracing_subscriber::EnvFilter;

use app::{App, consolidate};
use config::{Command, Config, JudgeConfig};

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
    let app = Arc::new(App::new(
        model,
        judge,
        config.context_tokens,
        store,
        memory,
        config.persona,
        config.live,
    )?);
    let outbox: Arc<dyn Outbox> = match &command {
        Command::Chat => Arc::new(ChatOutbox),
        Command::Telegram => Arc::new(TelegramOutbox(TelegramClient::new(
            config
                .telegram
                .as_ref()
                .expect("Telegram config was loaded"),
        )?)),
        Command::Dream | Command::Help(_) => unreachable!(),
    };
    let scheduler = tokio::spawn(app.live.clone().run(app.agent.clone(), outbox));
    let shutdown = async {
        shutdown.await;
        scheduler.abort();
    };
    let result = match command {
        Command::Chat => tokio::select! {
            result = chat(&app) => result,
            _ = shutdown => Ok(()),
        },
        Command::Telegram => {
            cortana_channel_telegram::run(
                config.telegram.expect("Telegram config was loaded"),
                app,
                shutdown,
            )
            .await
        }
        Command::Dream | Command::Help(_) => unreachable!(),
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

impl TelegramOutbox {
    fn chat_id(tape: &str) -> Option<i64> {
        tape.strip_prefix("telegram:")?.parse().ok()
    }
}

#[async_trait]
impl Outbox for TelegramOutbox {
    fn accepts(&self, tape: &str) -> bool {
        Self::chat_id(tape).is_some()
    }

    async fn send(&self, tape: &str, text: &str) -> Result<(), BoxError> {
        self.0
            .send(
                Self::chat_id(tape).ok_or("Invalid Telegram conversation")?,
                text,
            )
            .await
    }
}

async fn chat(app: &App) -> Result<(), BoxError> {
    let (send, mut lines) = mpsc::channel(1);
    // A blocked terminal read must not hold up runtime shutdown on Ctrl-C.
    std::thread::Builder::new()
        .name("cortana-stdin".into())
        .spawn(move || {
            for line in io::stdin().lock().lines() {
                if send.blocking_send(line).is_err() {
                    break;
                }
            }
        })?;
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
