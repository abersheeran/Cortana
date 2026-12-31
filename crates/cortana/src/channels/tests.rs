use std::{
    fs,
    future::pending,
    io,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicI64, AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

use crate::{
    policy::{ApprovalMode, ShellPolicy},
    shell_prompts::ShellAuthorizer,
};
use cortana_core::{
    AssistantMessage, Delta, InMemoryTapeStore, LlmRequest, LlmResponse, Model, ToolCall,
};
use cortana_live::{LiveConfig, TaskRetryPolicy};
use cortana_memory::Memory;
use cortana_shell::{Shell, ShellConfig};
use cortana_skills::{Skills, SkillsConfig};
use serde_json::{Value, json};
use tokio::time;

use super::{
    lease::Lease,
    processes::{legacy_pid, telegram_config},
    *,
};
use crate::{
    app::AppSettings,
    claude_prompts::Destination,
    config::Config,
    desktop::Desktop,
    terminal::Terminal,
    test_support::{BotApi, BotReply, TOKEN, Temp, USER, no_processes},
};

#[test]
fn lease_records_its_holder_blocks_independent_handles_and_releases_on_drop() {
    let temp = Temp::new();
    let Lease::Acquired { file, holder } =
        Lease::acquire(&temp.0, TELEGRAM, Host::Desktop).unwrap()
    else {
        panic!("could not take lease");
    };
    let path = temp.0.join("telegram.lock");
    let json: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(json["pid"], std::process::id());
    assert_eq!(json["host"], "desktop");
    assert_eq!(json["started_at"], holder.started_at.unwrap());
    assert_eq!(json["version"], env!("CARGO_PKG_VERSION"));
    let Lease::Busy(Some(other)) = Lease::acquire(&temp.0, TELEGRAM, Host::Cli).unwrap() else {
        panic!("second host should only read the holder");
    };
    assert_eq!(other, holder);
    drop(file);
    assert!(
        matches!(Lease::acquire(&temp.0, TELEGRAM, Host::Cli).unwrap(), Lease::Acquired { holder, .. } if holder.host == Host::Cli)
    );
}

#[test]
fn process_listing_recognizes_only_the_telegram_subcommand_and_skips_self() {
    for (argv, expected) in [
        ("cortana telegram", true),
        (
            "./target/debug/cortana --config /tmp/example.toml telegram",
            true,
        ),
        (
            "/Applications/Example App.app/resources/cortana --config /tmp/config path.toml telegram",
            true,
        ),
        ("/path/cortana telegram --help", false),
        ("/path/cortana --config --help telegram", false),
        ("/path/cortana --config telegram", false),
        ("other /path/cortana telegram", false),
        ("/bin/sh /path/cortana telegram", false),
        ("/path/cortana-other telegram", false),
        ("cortana --configuration config.toml telegram", false),
        ("cortana desktop", false),
    ] {
        assert_eq!(telegram_config(argv).is_some(), expected, "{argv}");
    }
    let processes =
        "not a pid\n 20001 cortana telegram\n 20003 cortana telegram\n 20002 cortana telegram\n";
    assert_eq!(
        legacy_pid(processes, 20001, Path::new("/tmp/config.toml"), None),
        Some(20002)
    );
}

#[cfg(unix)]
#[test]
fn process_listing_skips_telegram_commands_that_use_another_config_file() {
    let temp = Temp::new();
    let ours = temp.0.join("config.toml");
    let default = temp.0.join("home/.cortana/config.toml");
    fs::create_dir_all(default.parent().unwrap()).unwrap();
    fs::write(&ours, "").unwrap();
    fs::write(&default, "").unwrap();
    let link = temp.0.join("link.toml");
    std::os::unix::fs::symlink(&ours, &link).unwrap();
    let (ours, default, link) = (
        ours.display().to_string(),
        default.display().to_string(),
        link.display().to_string(),
    );
    for (argv, config, expected) in [
        (
            format!("/old/cortana --config {ours} telegram"),
            &ours,
            true,
        ),
        (
            format!("/old/cortana --config {link} telegram"),
            &ours,
            true,
        ),
        (
            "/old/cortana --config ./config.toml telegram".into(),
            &ours,
            true,
        ),
        ("/old/cortana telegram".into(), &default, true),
        ("/old/cortana telegram".into(), &ours, false),
        (
            format!("/old/cortana --config {default} telegram"),
            &ours,
            false,
        ),
        (
            "/old/cortana --config /missing/config.toml telegram".into(),
            &ours,
            false,
        ),
    ] {
        let processes = format!(" 20002 {argv}\n");
        assert_eq!(
            legacy_pid(
                &processes,
                20001,
                Path::new(config),
                Some(Path::new(&default))
            ),
            expected.then_some(20002),
            "{argv} with {config}"
        );
    }
    assert_eq!(
        legacy_pid(
            " 20002 /old/cortana telegram\n",
            20001,
            Path::new(&ours),
            None
        ),
        Some(20002)
    );
}

#[tokio::test]
async fn approval_and_delivery_routes_match_and_close_together() {
    let (desktop, mut frames) = Desktop::channel();
    let owners = Arc::new(Owners::new(Some(desktop), Some(Terminal::default())));
    let outbox = RouterOutbox(owners.clone());
    let origin = format!("telegram:{USER}");
    let (channel, api) = fake_telegram().await;
    owners.set_telegram(Some(channel));
    for (tape, accepted) in [
        (DESKTOP_TAPE, true),
        (CLI_TAPE, true),
        (&origin, true),
        ("telegram:invalid", false),
        ("other", false),
    ] {
        assert_eq!(owners.reach(tape).is_some(), accepted);
        assert_eq!(outbox.accepts(tape), accepted);
    }
    assert!(matches!(
        owners.reach(DESKTOP_TAPE),
        Some(Destination::Html(HtmlSurface::Desktop(_)))
    ));
    assert!(matches!(
        owners.reach(CLI_TAPE),
        Some(Destination::Terminal(_))
    ));
    outbox
        .send(&origin, &origin, "Telegram only")
        .await
        .unwrap();
    assert_eq!(
        api.matching("sendMessage", |call| call.body["chat_id"] == USER),
        1
    );
    assert!(frames.try_recv().is_err());

    outbox
        .send(DESKTOP_TAPE, DESKTOP_TAPE, "Desktop only")
        .await
        .unwrap();
    let frame = frames.recv().await.unwrap().unwrap();
    assert_eq!(frame["text"], "Desktop only");
    assert_eq!(api.matching("sendMessage", |_| true), 1);
    owners.set_telegram(None);
    assert!(owners.reach(&origin).is_none());
    assert!(!outbox.accepts(&origin));
    assert!(outbox.send(&origin, &origin, "Unavailable").await.is_err());
    assert!(frames.try_recv().is_err());
    assert_eq!(api.matching("sendMessage", |_| true), 1);
}

struct NoModel;

#[async_trait]
impl Model for NoModel {
    async fn complete(
        &self,
        _: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        panic!("a CLI preflight must finish before any task can run");
    }
}

fn cli_app(dir: &Path) -> Arc<App> {
    let model = Arc::new(NoModel);
    let store = Arc::new(InMemoryTapeStore::default());
    let skills = Skills::open(
        SkillsConfig {
            dir: dir.join("skills"),
            records: dir.join("skills.json"),
            git: "git".into(),
        },
        model.clone(),
    )
    .unwrap();
    Arc::new(
        App::new(
            model.clone(),
            model.clone(),
            store,
            Memory::open(dir.join("memory")).unwrap(),
            AppSettings {
                data_dir: dir.to_owned(),
                context_tokens: 64_000,
                compact_model: model,
                compact_timeout: Duration::from_secs(60),
                max_steps: None,
                persona: String::new(),
                live: LiveConfig {
                    tasks_path: dir.join("tasks.json"),
                    offset: Default::default(),
                    idle: Duration::ZERO,
                    retry: TaskRetryPolicy::default(),
                },
                claude_code: None,
                shell_approval: None,
                configured_default: None,
                claude_code_approval: None,
                codex: None,
                codex_approval: None,
                dsh: None,
                dsh_approval: None,
                layerfs: None,
                file_delivery: None,
                files: None,
                shell: None,
                mcp: None,
                skills,
                home: Some(dir.to_owned()),
                ask: None,
            },
        )
        .unwrap(),
    )
}

fn legacy_process_fixture() -> io::Result<String> {
    let pid = std::process::id() + 1;
    Ok(format!(
        " {pid} /tmp/old/cortana --config example old.toml telegram\n"
    ))
}

#[tokio::test]
async fn cli_preflight_errors_have_the_holder_and_keep_tokens_out_of_the_message() {
    let temp = Temp::new();
    let path = temp.0.join("config.toml");
    fs::write(&path, format!("[model]\nname = 'fixture'\n[telegram]\ntoken = '{TOKEN}'\napi_base = 'http://127.0.0.1:9'\n")).unwrap();
    let app = cli_app(&temp.0);
    let build = |processes| {
        Channels::new(
            app.clone(),
            Arc::new(Owners::default()),
            Host::Cli,
            temp.0.clone(),
            path.clone(),
            Config::load(&path, true).unwrap().telegram,
        )
        .with_processes(processes)
    };
    for (holder, expected) in [
        (Host::Desktop, "「通道」页停用 Telegram"),
        (Host::Cli, "另一个 cortana telegram 进程"),
    ] {
        let Lease::Acquired { file, .. } = Lease::acquire(&temp.0, TELEGRAM, holder).unwrap()
        else {
            panic!("could not take lease");
        };
        let error = build(no_processes)
            .run_cli(pending())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected) && error.contains(&format!("PID {}", std::process::id())));
        assert!(!error.contains(TOKEN));
        drop(file);
    }
    let error = build(legacy_process_fixture)
        .run_cli(pending())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("退出旧进程后再运行")
            && error.contains(&format!("PID {}", std::process::id() + 1))
    );
    assert!(!error.contains(TOKEN));
    assert!(matches!(
        Lease::acquire(&temp.0, TELEGRAM, Host::Desktop).unwrap(),
        Lease::Acquired { .. }
    ));
}

#[derive(Default)]
struct ShellApprovalModel {
    steps: AtomicUsize,
}

#[async_trait]
impl Model for ShellApprovalModel {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        if request.system.starts_with("Give this topic a title") {
            return Ok(LlmResponse {
                message: AssistantMessage {
                    content: "脚本检查".into(),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        let step = self.steps.fetch_add(1, SeqCst);
        let message = if step == 0 {
            AssistantMessage {
                tool_calls: vec![ToolCall {
                    id: "shell-1".into(),
                    name: "shell".into(),
                    arguments: json!({"command": "echo hi"}),
                }],
                ..Default::default()
            }
        } else {
            AssistantMessage {
                content: "审批已关闭，未执行命令。".into(),
                ..Default::default()
            }
        };
        Ok(LlmResponse {
            message,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn shutdown_closes_pending_telegram_approval_before_draining_turns() {
    let temp = Temp::new();
    let updates = Arc::new(Mutex::new(Vec::<Value>::new()));
    let feed = updates.clone();
    let next_sent = AtomicI64::new(100);
    let api = BotApi::start(move |call| {
        Some(match call.method.as_str() {
            "getUpdates" => {
                let offset = call.body["offset"].as_i64().unwrap_or(0);
                let ready: Vec<_> = feed
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|update| update["update_id"].as_i64().unwrap() >= offset)
                    .cloned()
                    .collect();
                BotReply::ok(json!(ready))
            }
            "sendMessage" => BotReply::ok(json!({"message_id": next_sent.fetch_add(1, SeqCst)})),
            _ => BotReply::normal(call),
        })
    })
    .await;

    let model = Arc::new(ShellApprovalModel::default());
    let owners = Arc::new(Owners::default());
    let shell = Shell::new(
        ShellConfig {
            env: Default::default(),
            home: temp.0.clone(),
            timeout: time::Duration::from_secs(60),
        },
        Arc::new(ShellAuthorizer {
            owners: owners.clone(),
            policy: ShellPolicy {
                local: crate::test_support::local_policy(&temp.0),
                mode: ApprovalMode::Ask,
                rules: Default::default(),
                judge: None,
                rg_configured: false,
            },
        }),
    );
    let skills = Skills::open(
        SkillsConfig {
            dir: temp.0.join("skills"),
            records: temp.0.join("skills.json"),
            git: "git".into(),
        },
        model.clone(),
    )
    .unwrap();
    let app = Arc::new(
        App::new(
            model.clone(),
            model.clone(),
            Arc::new(InMemoryTapeStore::default()),
            Memory::open(temp.0.join("memory")).unwrap(),
            AppSettings {
                data_dir: temp.0.clone(),
                context_tokens: 64_000,
                compact_model: model.clone(),
                compact_timeout: Duration::from_secs(60),
                max_steps: Some(8),
                persona: "Offline".into(),
                live: LiveConfig {
                    tasks_path: temp.0.join("tasks.json"),
                    offset: Default::default(),
                    idle: Duration::ZERO,
                    retry: TaskRetryPolicy::default(),
                },
                claude_code: None,
                shell_approval: None,
                configured_default: None,
                claude_code_approval: None,
                codex: None,
                codex_approval: None,
                dsh: None,
                dsh_approval: None,
                layerfs: None,
                file_delivery: None,
                files: None,
                shell: Some(shell),
                mcp: None,
                skills,
                home: Some(temp.0.clone()),
                ask: None,
            },
        )
        .unwrap(),
    );
    owners.bind_app(&app);

    let config_path = temp.0.join("config.toml");
    fs::write(
        &config_path,
        format!(
            "[model]\nname = 'fixture'\n[telegram]\ntoken = '{TOKEN}'\napi_base = '{}'\nallowed_users = [{USER}]\n",
            api.base
        ),
    )
    .unwrap();
    let channels = Channels::new(
        app.clone(),
        owners,
        Host::Desktop,
        temp.0.clone(),
        config_path.clone(),
        Config::load(&config_path, true).unwrap().telegram,
    )
    .with_processes(no_processes);
    channels.start().await;

    updates.lock().unwrap().push(json!({
        "update_id": 1,
        "message": {
            "message_id": 1,
            "chat": {"id": USER, "type": "private"},
            "from": {"id": USER},
            "text": "run shell"
        }
    }));
    api.wait("sendMessage", |call| {
        call.body["text"]
            .as_str()
            .is_some_and(|text| text.contains("Shell 命令请求"))
    })
    .await;
    let origin = format!("telegram:{USER}");
    assert_eq!(
        app.hub.activity(&app, &origin)["turns"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let started = Instant::now();
    time::timeout(Duration::from_secs(3), channels.shutdown())
        .await
        .expect("shutdown should close pending approvals before draining in-flight turns");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(
        api.matching("editMessageReplyMarkup", |call| call.body["chat_id"]
            == USER)
            >= 1
    );
    assert!(
        app.hub.activity(&app, &origin)["turns"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(model.steps.load(SeqCst), 2);
}

#[tokio::test]
async fn lark_lease_is_independent_and_desktop_takes_over_after_standalone_releases_it() {
    let temp = Temp::new();
    let fake = crate::test_support::LarkFixture::new(&temp);
    let path = temp.0.join("config.toml");
    fs::write(
        &path,
        format!(
            "[model]\nname = 'fixture'\n[lark]\ncommand = {}\nauto_reply = false\n",
            json!(fake.command())
        ),
    )
    .unwrap();
    let app = cli_app(&temp.0);
    app.lark.configure(Config::load(&path, false).unwrap().lark);
    let build = |host| {
        Channels::new(
            app.clone(),
            Arc::new(Owners::default()),
            host,
            temp.0.clone(),
            path.clone(),
            None,
        )
        .with_processes(crate::test_support::no_processes)
    };
    let Lease::Acquired { file: lark, .. } = Lease::acquire(&temp.0, "lark", Host::Cli).unwrap()
    else {
        panic!("failed to acquire Lark lease");
    };
    let Lease::Acquired { file: telegram, .. } =
        Lease::acquire(&temp.0, TELEGRAM, Host::Cli).unwrap()
    else {
        panic!("Lark lease must not block Telegram");
    };
    let blocked = build(Host::Cli).run_lark_cli(pending()).await.unwrap_err();
    assert!(
        blocked
            .to_string()
            .contains(&format!("PID {}", std::process::id()))
    );
    assert_eq!(fake.calls("whoami"), 0);

    let desktop = build(Host::Desktop);
    desktop.start().await;
    let hosted = &desktop;
    let wait_for = |state: &'static str| async move {
        time::timeout(Duration::from_secs(5), async {
            loop {
                let state_view = hosted.summary();
                if let Some(channel) = state_view
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|item| item["name"] == "lark" && item["state"] == state)
                {
                    break channel.clone();
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    };
    wait_for("external").await;
    assert_eq!(fake.calls("whoami"), 0);
    drop(lark);
    wait_for("running").await;
    assert_eq!(fake.calls("whoami"), 1);
    desktop.shutdown().await;
    assert!(matches!(
        Lease::acquire(&temp.0, "lark", Host::Cli).unwrap(),
        Lease::Acquired { .. }
    ));
    drop(telegram);
}
