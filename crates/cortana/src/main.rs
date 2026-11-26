mod app;
mod claude_prompts;
mod config;
mod desktop;
mod expand;
mod mcp_prompts;
mod prompt_args;
mod prompt_surface;
mod shell_prompts;
mod skill_commands;
mod terminal;
mod transcripts;

use std::{
    env,
    io::{self, BufRead, IsTerminal, Write},
    path::PathBuf,
    pin::pin,
    process::ExitCode,
    sync::Arc,
};

use async_trait::async_trait;
use cortana_channel_telegram::Client as TelegramClient;
use cortana_claude_code::ClaudeCode;
use cortana_core::{BoxError, Model, RunEvent};
use cortana_live::Outbox;
use cortana_mcp::Mcp;
use cortana_memory::Memory;
use cortana_provider_openai::OpenAiModel;
use cortana_provider_typesafe::TypeSafeModel;
use cortana_shell::{ApprovalMode, Shell, ShellConfig};
use cortana_skills::{Skills, SkillsConfig};
use tokio::{signal, sync::mpsc, time};
use tracing_subscriber::EnvFilter;

use app::{App, AppSettings, consolidate};
use claude_prompts::{OwnerPrompts, telegram_chat_id};
use config::{Command, Config, JudgeConfig, ShellApproval, ShellSetup};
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
    let mut desktop_output = (command == Command::Desktop).then(desktop::Stdout::open);
    let result = run_command(command, config_path, desktop_output.as_mut()).await;
    if let (Some(output), Err(error)) = (desktop_output.as_mut(), &result)
        && !output.ready
    {
        output.fatal(&error.to_string()).await;
    }
    result
}

async fn run_command(
    command: Command,
    config_path: Option<PathBuf>,
    desktop_output: Option<&mut desktop::Stdout>,
) -> Result<(), BoxError> {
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
    if let Command::McpLogin(server) = &command {
        let settings = config
            .mcp
            .ok_or("MCP is not configured. Add [mcp] and the server's [mcp.servers.<name>] table to the config file.")?;
        let owner = OwnerPrompts::Terminal(Terminal::default());
        let mcp = Mcp::open(settings, Arc::new(owner))?;
        let result = mcp_login(&mcp, server).await;
        mcp.shutdown().await;
        return result;
    }
    let _desktop_lock = (command == Command::Desktop)
        .then(|| desktop::lock(&config.data_dir))
        .transpose()?;
    let mut desktop_input = (command == Command::Desktop)
        .then(desktop::Stdin::open)
        .transpose()?;
    let desktop_status = desktop_input
        .as_ref()
        .map(|_| desktop::status(&config_path, &config))
        .transpose()?;
    let resources = async {
        let model: Arc<dyn Model> = Arc::new(OpenAiModel::new(config.openai)?);
        let store = Arc::new(transcripts::open(&config.data_dir).await?);
        let memory = Memory::open(config.data_dir.join("memory"))?;
        Ok((model, store, memory))
    };
    let (model, store, memory) = if let Some(input) = &mut desktop_input {
        let Some(resources) = input.during_startup(resources).await? else {
            return Ok(());
        };
        resources
    } else {
        resources.await?
    };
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

    let judge = build_judge(config.judge, &model)?;
    let (owner, frames) = match command {
        Command::Chat => (OwnerPrompts::Terminal(Terminal::default()), None),
        Command::Telegram => (
            OwnerPrompts::Telegram(TelegramClient::new(
                config
                    .telegram
                    .as_ref()
                    .expect("Telegram config was loaded"),
            )?),
            None,
        ),
        Command::Desktop => {
            let (desktop, frames) = desktop::Desktop::channel();
            (OwnerPrompts::Desktop(desktop), Some(frames))
        }
        Command::Dream | Command::Help(_) | Command::McpLogin(_) => unreachable!(),
    };
    let claude_code = config
        .claude_code
        .map(|settings| ClaudeCode::open(settings, Arc::new(owner.clone())))
        .transpose()?;
    let shell = config
        .shell
        .map(|settings| build_shell_config(settings, &model))
        .transpose()?
        .map(|settings| Shell::new(settings, Arc::new(owner.clone())));
    let mcp = config
        .mcp
        .map(|settings| Mcp::open(settings, Arc::new(owner.clone())))
        .transpose()?;
    let skills = Skills::open(
        SkillsConfig {
            dir: config.data_dir.join("skills"),
            records: config.data_dir.join("skills.json"),
            git: "git".into(),
        },
        model.clone(),
    )?;
    let home = env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let result = async {
        let assemble = async {
            // `always_load` tools are registered once from the catalog during assembly.
            if let Some(mcp) = &mcp {
                mcp.preload().await;
            }
            Ok(Arc::new(App::new(
                model,
                judge,
                store.clone(),
                memory,
                AppSettings {
                    context_tokens: config.context_tokens,
                    max_steps: config.max_steps,
                    persona: config.persona,
                    live: config.live,
                    claude_code: claude_code.clone(),
                    shell,
                    mcp: mcp.clone(),
                    skills,
                    home,
                    ask: Some(Arc::new(owner.clone())),
                },
            )?))
        };
        if let Some(mut input) = desktop_input {
            let Some(app) = input.during_startup(assemble).await? else {
                return Ok(());
            };
            let OwnerPrompts::Desktop(desktop) = owner else {
                unreachable!()
            };
            let (input, stop) = input.into_parts();
            let output = desktop_output.expect("desktop has stdout");
            output.ready = true;
            let server = desktop::Server {
                desktop,
                app,
                store,
                status: desktop_status.expect("desktop has status"),
                claude_code,
                mcp: mcp.clone(),
                mcp_configured: config.mcp_configured,
            };
            Arc::new(server)
                .serve(
                    input,
                    &mut output.writer,
                    frames.expect("desktop has frames"),
                    stop,
                )
                .await
        } else {
            run_chat_or_telegram(assemble.await?, owner, shutdown).await
        }
    }
    .await;
    // Tasks have stopped, so nothing reconnects while the servers close.
    if let Some(mcp) = &mcp {
        mcp.shutdown().await;
    }
    result
}

async fn run_chat_or_telegram(
    app: Arc<App>,
    owner: OwnerPrompts,
    shutdown: impl Future<Output = ()>,
) -> Result<(), BoxError> {
    let outbox: Arc<dyn Outbox> = match &owner {
        OwnerPrompts::Terminal(_) => Arc::new(ChatOutbox),
        OwnerPrompts::Telegram(client) => Arc::new(TelegramOutbox(client.clone())),
        OwnerPrompts::Desktop(_) => unreachable!(),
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
        OwnerPrompts::Desktop(_) => unreachable!(),
    };
    scheduler.abort();
    let _ = scheduler.await;
    result
}

fn build_judge(
    config: Option<JudgeConfig>,
    main_model: &Arc<dyn Model>,
) -> Result<Arc<dyn Model>, BoxError> {
    Ok(match config {
        Some(JudgeConfig::OpenAi(config)) => Arc::new(OpenAiModel::new(config)?),
        Some(JudgeConfig::TypeSafe(config)) => Arc::new(TypeSafeModel::new(config)?),
        None => main_model.clone(),
    })
}

fn build_shell_config(
    settings: ShellSetup,
    main_model: &Arc<dyn Model>,
) -> Result<ShellConfig, BoxError> {
    let approval = match settings.approval {
        ShellApproval::Ask => ApprovalMode::Ask,
        ShellApproval::Allow => ApprovalMode::Allow,
        ShellApproval::Auto(judge) => ApprovalMode::Auto(build_judge(judge, main_model)?),
    };
    Ok(ShellConfig {
        program: settings.program,
        args: settings.args,
        env: settings.env,
        home: settings.home,
        approval,
        allow: settings.allow,
    })
}

/// Logs in to one OAuth MCP server from the terminal. The browser can reach the loopback
/// listener, or the owner pastes the address it ended at, for example over SSH.
async fn mcp_login(mcp: &Mcp, server: &str) -> Result<(), BoxError> {
    let login = mcp.authorize(server).await?;
    println!(
        "在浏览器中打开下面的链接登录 {}，10 分钟内有效：\n{}\n",
        login.server(),
        login.url()
    );
    if login.listens() {
        println!(
            "授权后会自动完成。浏览器不在这台机器上时，把授权后地址栏里的完整地址粘贴到这里。"
        );
    } else {
        println!("授权后，把浏览器地址栏里的完整地址粘贴到这里。");
    }
    let (sender, mut lines) = mpsc::unbounded_channel();
    // A blocked terminal read must not keep the process alive after the login.
    std::thread::Builder::new()
        .name("cortana-stdin".into())
        .spawn(move || {
            for line in io::stdin().lock().lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        })?;
    let mut reading = true;
    let mut callback = pin!(login.callback());
    let mut expired = pin!(time::sleep_until(login.expires_at()));
    loop {
        let result = tokio::select! {
            result = &mut callback => {
                callback.set(login.callback());
                result
            }
            line = lines.recv(), if reading => match line {
                Some(Ok(line)) if line.trim().is_empty() => continue,
                Some(Ok(line)) => login.complete(&line).await,
                Some(Err(error)) => return Err(error.into()),
                None if login.listens() => {
                    reading = false;
                    continue;
                }
                None => return Err("Terminal input closed before the login finished".into()),
            },
            () = &mut expired => {
                return Err(format!(
                    "The login link expired. Run cortana mcp-login {} again.",
                    login.server()
                )
                .into());
            }
        };
        match result {
            Ok(()) => {
                println!("已登录 {}。", login.server());
                return Ok(());
            }
            Err(error) if error.can_retry() => eprintln!("还没有登录：{error}。请再试一次。"),
            Err(error) => return Err(format!("Login failed: {error}").into()),
        }
    }
}

struct ChatOutbox;

#[async_trait]
impl Outbox for ChatOutbox {
    fn accepts(&self, tape: &str) -> bool {
        tape == CLI_TAPE
    }

    async fn send(&self, _: &str, text: &str) -> Result<(), BoxError> {
        terminal::print_message(text)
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
    let chat = Arc::new(terminal.read_stdin()?);
    let mut stdout = io::stdout();
    loop {
        if stdout.is_terminal() {
            write!(stdout, "> ")?;
            stdout.flush()?;
        }
        let Some(line) = chat.recv().await else {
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
                Some(chat.clone()),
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
