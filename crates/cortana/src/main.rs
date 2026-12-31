//! Cortana's application assembly and command-line entry point.
#![warn(missing_docs)]

mod app;
mod approvals;
mod attachments;
mod channels;
mod claude_prompts;
mod code_agents;
mod config;
mod config_write;
mod desktop;
mod expand;
mod file_prompts;
mod hub;
mod isolated_browser;
mod lark;
mod layerfs;
mod learn;
mod loop_guard;
mod mcp_prompts;
mod owner_scope;
mod pending_work;
mod policy;
mod prompt_args;
mod prompt_surface;
mod reply_context;
mod send_file;
mod shell_prompts;
mod skill_commands;
mod subagents;
mod task_progress;
mod terminal;
mod tool_policy;
mod transcripts;
mod window;

use std::{
    env,
    io::{self, BufRead},
    path::PathBuf,
    pin::pin,
    process::ExitCode,
    sync::Arc,
};

use cortana_claude_code::ClaudeCode;
use cortana_codex::Codex;
use cortana_core::{BoxError, Model};
use cortana_files::Files;
use cortana_mcp::Mcp;
use cortana_memory::Memory;
use cortana_provider_openai::{OpenAiConfig, OpenAiModel};
use cortana_provider_typesafe::TypeSafeModel;
use cortana_shell::{Shell, ShellConfig};
use cortana_skills::{Skills, SkillsConfig};
use cortana_topic::RouteHint;
use tokio::{
    signal,
    sync::{mpsc, oneshot},
    time,
};
use tracing_subscriber::EnvFilter;

use app::{App, AppSettings, consolidate};
use channels::{Channels, Host, RouterOutbox};
use claude_prompts::Owners;
use config::{
    ClaudeCodeApproval, Command, Config, JudgeConfig, ShellApproval, ShellSetup,
    reused_non_reasoning_openai,
};
use hub::{StopTarget, Submission, Surface};
use policy::{AutoJudge, ClaudeCodePolicy, LocalPolicy, ShellPolicy};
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

/// The config file used without `--config`.
fn default_config_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let home = policy::LocalPaths::windows_home(&|key| env::var(key).ok());
    #[cfg(unix)]
    let home = env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    home.map(|home| home.join(".cortana/config.toml"))
}

async fn run_command(
    command: Command,
    config_path: Option<PathBuf>,
    desktop_output: Option<&mut desktop::Stdout>,
) -> Result<(), BoxError> {
    let config_path = match config_path {
        Some(path) => path,
        None => default_config_path().ok_or(
            "HOME must be set to locate the default config file. Use --config PATH to specify a file.",
        )?,
    };
    if command == Command::DesktopConfig {
        return config_write::settings::run(&config_path);
    }
    let filter = match env::var("RUST_LOG") {
        Ok(value) => EnvFilter::try_new(value).map_err(|_| "RUST_LOG is not a valid log filter")?,
        Err(env::VarError::NotPresent) => EnvFilter::new("info"),
        Err(env::VarError::NotUnicode(_)) => return Err("RUST_LOG must contain UTF-8 text".into()),
    };
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(filter)
        .init();
    let config = Config::load(&config_path, matches!(command, Command::Telegram))?;
    if command == Command::Lark && !config.lark.as_ref().is_some_and(|setup| setup.enabled) {
        return Err(
            "飞书通道尚未配置或已停用。请在桌面应用启用飞书，或检查配置中的 [lark]。".into(),
        );
    }
    if let Command::McpLogin(server) = &command {
        let settings = config
            .mcp
            .ok_or("MCP is not configured. Add [mcp] and the server's [mcp.servers.<name>] table to the config file.")?;
        let owner = Owners::new(None, Some(Terminal::default()));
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
    let action_fast = fast_judge_config(&config);
    let judge_claude = claude_code_judge_enabled(&config);
    let judge_browser = browser_judge_enabled(&config);
    let resources = async {
        let judge = (command != Command::Dream)
            .then(|| OpenAiModel::new(reused_non_reasoning_openai(&config.openai)))
            .transpose()?
            .map(Arc::new);
        let model: Arc<dyn Model> = Arc::new(OpenAiModel::new(config.openai.clone())?);
        let compact_model: Arc<dyn Model> = Arc::new(
            OpenAiModel::new(config.compact.openai)
                .map_err(|error| format!("Invalid topic.compact configuration ({error})"))?,
        );
        let store = Arc::new(transcripts::open(&config.data_dir).await?);
        let memory = Memory::open(config.data_dir.join("memory"))?;
        Ok((model, compact_model, store, memory, judge))
    };
    let (model, compact_model, store, memory, judge) = if let Some(input) = &mut desktop_input {
        let Some(resources) = input.during_startup(resources).await? else {
            return Ok(());
        };
        resources
    } else {
        resources.await?
    };
    #[cfg(unix)]
    let mut terminate = desktop_input
        .is_none()
        .then(|| signal::unix::signal(signal::unix::SignalKind::terminate()))
        .transpose()?;
    let shutdown = async {
        tokio::select! {
            result = signal::ctrl_c() => {
                if let Err(error) = result {
                    tracing::error!(%error, "Failed to listen for Ctrl-C");
                }
            }
            _ = async {
                #[cfg(windows)]
                std::future::pending::<()>().await;
                #[cfg(unix)]
                if let Some(signal) = &mut terminate {
                    signal.recv().await;
                } else {
                    std::future::pending().await
                }
            } => (),
        }
    };
    let Some(judge) = judge else {
        let result = tokio::select! {
            result = consolidate(&memory, model, store.clone(), config.context_tokens, compact_model, config.compact.timeout, &config.data_dir) => result.map(|report| println!("{report}")),
            _ = shutdown => Ok(()),
        };
        let lark = lark::LarkService::new(&config.data_dir, config.live.offset.as_seconds());
        let (transcripts, archive) = tokio::join!(store.checkpoint(), lark.checkpoint());
        if let Err(error) = transcripts {
            tracing::warn!(%error, "Could not checkpoint transcript database on shutdown");
        }
        if let Err(error) = archive {
            tracing::warn!(%error, "Could not checkpoint Lark archive on shutdown");
        }
        return result;
    };

    let (desktop, frames) = if command == Command::Desktop {
        let (desktop, frames) = desktop::Desktop::channel();
        (Some(desktop), Some(frames))
    } else {
        (None, None)
    };
    let terminal = (command == Command::Chat).then(Terminal::default);
    let owners =
        Arc::new(Owners::new(desktop.clone(), terminal.clone()).with_bypass(config.bypass));
    // Desktop can enable Lark after startup. Action policies use the same model pair.
    let action_judge = AutoJudge::TwoStage {
        fast: Arc::new(OpenAiModel::new(action_fast)?),
        review: model.clone(),
    };
    owners.set_lark_judge(action_judge.clone());
    if judge_browser {
        owners.set_browser_judge(action_judge.clone());
    }
    let outbox = Arc::new(RouterOutbox(owners.clone()));
    let configured_shell_mode = config.shell.as_ref().map(|shell| shell.approval.mode());
    let configured_claude_code = config.claude_code.is_some();
    if configured_claude_code || config.codex.is_some() || config.dsh.is_some() {
        let mut local = config.local_policy.clone();
        if let Some(home) = config
            .shell
            .as_ref()
            .and_then(|shell| config::shell_env(&shell.env, "HOME"))
        {
            local.paths.set_shell_home(std::path::Path::new(home));
        }
        let policy = |approval, use_judge: bool| ClaudeCodePolicy {
            local: local.clone(),
            shell_rules: config
                .shell
                .as_ref()
                .map(|shell| shell.rules.clone())
                .unwrap_or_default(),
            shell_mode: configured_shell_mode.unwrap_or(crate::policy::ApprovalMode::Auto),
            approval,
            judge: use_judge.then(|| action_judge.clone()),
        };
        if configured_claude_code {
            owners.set_claude_code_policy(policy(config.claude_code_approval, judge_claude));
        }
        if config.dsh.is_some() {
            owners.set_dsh_policy(policy(
                config.dsh_approval,
                config.dsh_approval == ClaudeCodeApproval::Auto,
            ));
        }
        if config.codex.is_some() {
            owners.set_codex_policy(policy(
                config.codex_approval,
                config.codex_approval == ClaudeCodeApproval::Auto,
            ));
        }
    }
    let dsh = config
        .dsh
        .map(|settings| cortana_codex::SessionAgent::deepseek_harness(settings, owners.clone()))
        .transpose()?;
    let codex = config
        .codex
        .map(|settings| Codex::new(settings, owners.clone()))
        .transpose()?;
    let claude_code = config
        .claude_code
        .map(|settings| ClaudeCode::open(settings, owners.clone()))
        .transpose()?;
    let local_policy = config.local_policy;
    let home = local_policy.paths.home.clone();
    let files = config.files.map(|settings| {
        Files::new(
            settings,
            Arc::new(file_prompts::FileAuthorizer {
                owners: owners.clone(),
                policy: local_policy.clone(),
            }),
        )
    });
    let shell = if let Some(settings) = config.shell {
        let version = settings.powershell;
        let (execution, policy) =
            build_shell_config(settings, local_policy.clone(), &config.openai, &model)?;
        Some(Shell::with_powershell(
            execution,
            Arc::new(shell_prompts::ShellAuthorizer {
                owners: owners.clone(),
                policy,
            }),
            version,
        ))
    } else {
        None
    };
    if let Some(settings) = &config.mcp {
        let names = settings
            .servers
            .iter()
            .filter(|s| match &s.transport {
                cortana_mcp::Transport::Stdio { command, args, .. } => {
                    command
                        .to_string_lossy()
                        .to_ascii_lowercase()
                        .contains("peekaboo")
                        || args
                            .iter()
                            .any(|arg| arg.to_ascii_lowercase().contains("peekaboo"))
                }
                cortana_mcp::Transport::Http { url, .. } => {
                    url.to_ascii_lowercase().contains("peekaboo")
                }
            })
            .map(|s| s.name.as_ref().to_owned())
            .collect();
        let _ = owners.peekaboo.set(names);
    }
    let mcp = config
        .mcp
        .map(|mut settings| {
            isolated_browser::attach(&mut settings);
            Mcp::open(settings, owners.clone())
        })
        .transpose()?;
    let skills = Skills::open(
        SkillsConfig {
            dir: config.data_dir.join("skills"),
            records: config.data_dir.join("skills.json"),
            git: "git".into(),
        },
        model.clone(),
    )?;
    let mut desktop_served = false;
    let result = async {
        let assemble = async {
            // `always_load` tools are registered once from the catalog during assembly.
            if let Some(mcp) = &mcp {
                mcp.preload().await;
            }
            let layerfs = Some(layerfs::LayerfsManager::new(
                config.layerfs.clone(),
                &config.data_dir,
                local_policy.clone(),
                owners.clone(),
            ));
            let app = Arc::new(App::new(
                model,
                judge,
                store.clone(),
                memory,
                AppSettings {
                    data_dir: config.data_dir.clone(),
                    context_tokens: config.context_tokens,
                    compact_model,
                    compact_timeout: config.compact.timeout,
                    max_steps: config.max_steps,
                    persona: config.persona,
                    live: config.live,
                    configured_default: config.configured_default,
                    claude_code,
                    codex_approval: codex.as_ref().map(|_| config.codex_approval),
                    codex,
                    dsh_approval: dsh.as_ref().map(|_| config.dsh_approval),
                    dsh,
                    layerfs,
                    shell_approval: configured_shell_mode,
                    claude_code_approval: configured_claude_code
                        .then_some(config.claude_code_approval),
                    files,
                    file_delivery: Some((owners.clone(), local_policy)),
                    shell,
                    mcp: mcp.clone(),
                    skills,
                    home,
                    ask: Some(owners.clone()),
                },
            )?);
            app.lark.configure(config.lark.clone());
            Ok(app)
        };
        if let Some(mut input) = desktop_input {
            let Some(app) = input.during_startup(assemble).await? else {
                return Ok(());
            };
            owners.bind_app(&app);
            let channels = Channels::new(
                app.clone(),
                owners,
                Host::Desktop,
                config.data_dir.clone(),
                config_path.clone(),
                config.telegram,
            );
            let (input, stop) = input.into_parts();
            let output = desktop_output.expect("desktop has stdout");
            output.ready = true;
            desktop_served = true;
            let server = desktop::Server {
                desktop: desktop.expect("desktop has a conversation"),
                app,
                store,
                status: desktop_status.expect("desktop has status"),
                mcp: mcp.clone(),
                mcp_configured: config.mcp_configured,
                outbox,
                channels,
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
            let app = assemble.await?;
            owners.bind_app(&app);
            app.owner_scope.warm(&app.topics).await;
            let (stop, stopped) = oneshot::channel();
            let scheduler = tokio::spawn(app.live.clone().run_until(
                app.agent.clone(),
                outbox,
                async {
                    let _ = stopped.await;
                },
            ));
            let result = if let Some(terminal) = terminal {
                let result = tokio::select! {
                    result = chat(&app, terminal) => result,
                    () = shutdown => Ok(()),
                };
                app.hub.cancel_conversation(&app, CLI_TAPE).await;
                result
            } else {
                let channels = Channels::new(
                    app.clone(),
                    owners,
                    Host::Cli,
                    config.data_dir.clone(),
                    config_path,
                    config.telegram,
                );
                if command == Command::Lark {
                    channels.run_lark_cli(shutdown).await
                } else {
                    channels.run_cli(shutdown).await
                }
            };
            let _ = stop.send(());
            scheduler.await?;
            app.hub.stop_titles().await;
            let (transcripts, archive) = tokio::join!(store.checkpoint(), app.lark.checkpoint());
            if let Err(error) = transcripts {
                tracing::warn!(%error, "Could not checkpoint transcript database on shutdown");
            }
            if let Err(error) = archive {
                tracing::warn!(%error, "Could not checkpoint Lark archive on shutdown");
            }
            result
        }
    }
    .await;
    // The desktop server closes MCP within its shutdown budget.
    if !desktop_served && let Some(mcp) = &mcp {
        mcp.shutdown().await;
    }
    result
}

fn build_configured_judge(config: JudgeConfig) -> Result<Arc<dyn Model>, BoxError> {
    Ok(match config {
        JudgeConfig::OpenAi(config) => Arc::new(OpenAiModel::new(config)?),
        JudgeConfig::TypeSafe(config) => Arc::new(TypeSafeModel::new(config)?),
    })
}

fn browser_judge_enabled(config: &Config) -> bool {
    config
        .mcp
        .as_ref()
        .is_some_and(|mcp| mcp.servers.iter().any(|server| server.sites))
}

fn claude_code_judge_enabled(config: &Config) -> bool {
    config.claude_code.is_some() && config.claude_code_approval == ClaudeCodeApproval::Auto
}

fn fast_judge_config(config: &Config) -> OpenAiConfig {
    let shell = config
        .shell
        .as_ref()
        .and_then(|shell| match &shell.approval {
            ShellApproval::Auto(judge) => judge.as_ref(),
            _ => None,
        });
    let fast = match shell {
        Some(JudgeConfig::OpenAi(judge)) => judge,
        _ => &config.openai,
    };
    reused_non_reasoning_openai(fast)
}

fn build_shell_config(
    settings: ShellSetup,
    mut local: LocalPolicy,
    main_config: &OpenAiConfig,
    main_model: &Arc<dyn Model>,
) -> Result<(ShellConfig, ShellPolicy), BoxError> {
    let mode = settings.approval.mode();
    let judge = match settings.approval {
        ShellApproval::Ask | ShellApproval::Allow => None,
        ShellApproval::Auto(judge) => {
            let judge = match judge {
                Some(JudgeConfig::TypeSafe(judge)) => {
                    AutoJudge::Single(Arc::new(TypeSafeModel::new(judge)?))
                }
                configured => {
                    let fast = match configured {
                        Some(JudgeConfig::OpenAi(ref judge)) => judge,
                        _ => main_config,
                    };
                    AutoJudge::TwoStage {
                        fast: Arc::new(OpenAiModel::new(reused_non_reasoning_openai(fast))?),
                        review: main_model.clone(),
                    }
                }
            };
            Some(judge)
        }
    };
    if let Some(home) = config::shell_env(&settings.env, "HOME") {
        local.paths.set_shell_home(std::path::Path::new(home));
    }
    let policy = ShellPolicy {
        local,
        mode,
        judge,
        rules: settings.rules,
        rg_configured: config::shell_env(&settings.env, "RIPGREP_CONFIG_PATH").is_some(),
    };
    let execution = ShellConfig {
        env: settings.env,
        home: settings.home,
        timeout: time::Duration::from_secs(60),
    };
    Ok((execution, policy))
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

async fn chat(app: &Arc<App>, terminal: Terminal) -> Result<(), BoxError> {
    let mut chat = terminal.read_stdin()?;
    app.hub.attach(CLI_TAPE, Surface::Terminal);
    let session = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    terminal::print_prompt();
    while let Some(line) = chat.recv().await {
        let line = line?;
        let trimmed = line.trim();
        match trimmed {
            "" => continue,
            "/stop" => {
                let stopped = app.hub.stop(app, CLI_TAPE, StopTarget::All).await;
                terminal::print_message(if stopped.is_empty() {
                    "当前没有在进行的回复。"
                } else {
                    "已停止当前回复。"
                })?;
            }
            _ => {
                let seq = app.hub.conversation(CLI_TAPE).owner_message();
                let message = Submission::new(
                    format!("cli-{session}-{}-{seq}", std::process::id()),
                    line,
                    RouteHint::Auto,
                );
                if let Err(error) = app.hub.submit(app, CLI_TAPE, message).await {
                    eprintln!("Error: {error}");
                    terminal::print_prompt();
                }
                continue;
            }
        }
        terminal::print_prompt();
    }
    app.hub.wait_idle(CLI_TAPE).await;
    Ok(())
}

#[cfg(test)]
mod bypass_tests;
#[cfg(test)]
mod cross_channel_tests;
#[cfg(test)]
mod test_support;
