use std::{fs, path::Path, sync::Arc, time::Duration};

use async_trait::async_trait;
use cortana_core::{
    BoxError, Delta, Hook, InMemoryTapeStore, LlmRequest, LlmResponse, Model, RunContext, Tape,
    ToolCall, ToolContext, ToolDecision,
};
use cortana_files::{
    ApprovalRequest as FileApprovalRequest, Approver as _, Authorization as FileAuthorization,
    FileAction,
};
use cortana_live::LiveConfig;
use cortana_mcp::{
    Approval as McpApproval, ApprovalRequest as McpApprovalRequest, Owner as _, ResourceTarget,
    SiteActionReview, Target as McpTarget,
};
use cortana_shell::{
    ApprovalRequest as ShellApprovalRequest, Approver as _, Authorization as ShellAuthorization,
};
use cortana_skills::{Skills, SkillsConfig};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    app::{AppSettings, Ask as _},
    approvals::DenialKey,
    claude_prompts::Owners,
    code_agents::CodeAgentPolicy,
    config::{ClaudeCodeApproval, Config},
    desktop,
    file_prompts::FileAuthorizer,
    policy::{ApprovalMode, ShellPolicy, ShellRules, authorization},
    prompt_surface::PromptContext,
    shell_prompts::ShellAuthorizer,
    test_support::{Temp, local_policy},
    tool_policy::ToolPolicy,
};

struct NoopModel;

#[async_trait]
impl Model for NoopModel {
    async fn complete(
        &self,
        _: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        Ok(LlmResponse::default())
    }
}

fn test_settings(dir: &Path) -> AppSettings {
    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let model: Arc<dyn Model> = Arc::new(NoopModel);
    let skills = Skills::open(
        SkillsConfig {
            dir: data_dir.join("skills"),
            records: data_dir.join("skills.json"),
            git: "git".into(),
        },
        model.clone(),
    )
    .unwrap();
    AppSettings {
        data_dir: data_dir.clone(),
        context_tokens: 16_000,
        compact_model: model,
        compact_timeout: Duration::from_secs(5),
        max_steps: None,
        persona: String::new(),
        live: LiveConfig {
            tasks_path: data_dir.join("tasks.json"),
            offset: cortana_live::UtcOffset::default(),
            idle: Duration::ZERO,
            retry: cortana_live::TaskRetryPolicy::default(),
        },
        configured_default: None,
        claude_code: None,
        shell_approval: None,
        claude_code_approval: None,
        codex: None,
        codex_approval: None,
        dsh: None,
        dsh_approval: None,
        layerfs: None,
        files: None,
        file_delivery: None,
        shell: None,
        mcp: None,
        skills,
        home: Some(dir.to_owned()),
        ask: None,
    }
}

fn run_ctx(tape: &str, task_origin: Option<&str>) -> RunContext {
    let state = task_origin.map_or_else(Map::new, |origin| {
        Map::from_iter([
            (cortana_live::ORIGIN.into(), json!(origin)),
            (cortana_live::TASK_ID.into(), json!(101)),
        ])
    });
    RunContext {
        run_id: "bypass-test-run".into(),
        tape: Tape::new(tape, Arc::new(InMemoryTapeStore::default())),
        state: Arc::new(state),
        step: 1,
    }
}

fn tool_ctx(run: RunContext, name: &str, arguments: Value) -> ToolContext {
    ToolContext {
        run,
        call: ToolCall {
            id: "call-1".into(),
            name: name.into(),
            arguments,
        },
    }
}

fn mcp_args_hash(args: &Value) -> String {
    let digest: [u8; 32] = Sha256::digest(authorization::canonical_json(args).as_bytes()).into();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn files_bypass_covers_channels_and_tasks_and_keeps_denials_disabled_and_guard() {
    let dir = Temp::new();
    let target = dir.0.join(".env");
    fs::write(&target, "KEY=1\n").unwrap();

    let mut policy = local_policy(&dir.0);
    policy.file_mode = ApprovalMode::Ask;
    policy.bypass = true;

    let (owners, _app) = crate::test_support::bound_owners(&dir.0, true);
    let authorizer = FileAuthorizer {
        owners: owners.clone(),
        policy: policy.clone(),
    };
    let req = FileApprovalRequest {
        path: target.to_str().unwrap(),
        display_path: &target,
        resolved_path: &target,
        action: FileAction::Write { content: "KEY=2\n" },
        path_resolved: true,
    };

    // Foreground (desktop, cli, telegram) and background task all auto-approve with basis "bypass"
    // even with no connected owner channel.
    for (tape, origin) in [
        ("desktop", None),
        ("cli", None),
        ("telegram:100000001", None),
        ("cortana:task:101", Some("desktop")),
        ("cortana:task:102", Some("telegram:100000001")),
    ] {
        let run = run_ctx(tape, origin);
        match authorizer.authorize(&run, &req).await {
            FileAuthorization::Allow { basis, snapshot } => {
                assert_eq!(basis, "bypass", "{tape}");
                assert!(snapshot.is_none());
            }
            _ => panic!("expected bypass allow for {tape}"),
        }
    }

    // Active owner denial still blocks under bypass.
    let run = run_ctx("desktop", None);
    owners
        .record_denial(
            &run,
            authorization::file_key(&req),
            Some("主人已拒绝修改 .env"),
        )
        .await;
    match authorizer.authorize(&run, &req).await {
        FileAuthorization::Deny(Some(reason)) => {
            assert!(reason.contains("主人已拒绝修改 .env"), "{reason}");
        }
        _ => panic!("expected active denial"),
    }

    // `memory_learn` honors bypass for normal files when files_enabled = true,
    // while keeping explicit `files_enabled = false` and hidden-path boundaries.
    let normal = dir.0.join("notes.md");
    fs::write(&normal, "hello").unwrap();
    assert!(policy.learn_read(&normal, &normal).is_ok());
    let hidden = dir.0.join("bad\u{200b}.md");
    assert!(policy.learn_read(&hidden, &hidden).is_err());
    let mut disabled = policy.clone();
    disabled.files_enabled = false;
    assert!(disabled.learn_read(&normal, &normal).is_err());

    // Dedicated storage guard (`FileToolGuard`) still blocks direct file_read/file_write to memory/tasks/transcripts.
    let mut settings = test_settings(&dir.0);
    fs::create_dir_all(settings.data_dir.join("memory")).unwrap();
    let files_cfg = cortana_files::FilesConfig {
        home: Some(dir.0.clone()),
        images_dir: settings.data_dir.join("file-images"),
        ..cortana_files::FilesConfig::default()
    };
    let files_ext = cortana_files::Files::new(
        files_cfg,
        Arc::new(FileAuthorizer {
            owners: owners.clone(),
            policy: policy.clone(),
        }),
    );
    settings.files = Some(files_ext);
    settings.file_delivery = Some((owners.clone(), policy));
    let tp = ToolPolicy::new(&settings, CodeAgentPolicy::default()).unwrap();
    let mut call = ToolCall {
        id: "c1".into(),
        name: "file_read".into(),
        arguments: json!({"path": settings.data_dir.join("memory/MEMORY.md").to_string_lossy()}),
    };
    let decision = tp.before_tool_call(&run, &mut call).await.unwrap();
    assert!(
        matches!(decision, ToolDecision::Deny(_)),
        "FileToolGuard must stay enforced under bypass"
    );
}

#[tokio::test]
async fn shell_bypass_covers_foreground_and_background_and_honors_active_denial() {
    let dir = Temp::new();
    let mut local = local_policy(&dir.0);
    local.bypass = true;
    let shell_policy = ShellPolicy {
        local,
        mode: ApprovalMode::Ask,
        rules: ShellRules::default(),
        judge: None,
        rg_configured: false,
    };
    let (owners, _app) = crate::test_support::bound_owners(&dir.0, true);
    let authorizer = ShellAuthorizer {
        owners: owners.clone(),
        policy: shell_policy,
    };
    let req = ShellApprovalRequest {
        command: "git push origin main",
        cwd: &dir.0,
        timeout: Duration::from_secs(30),
    };

    for (tape, origin) in [
        ("desktop", None),
        ("cli", None),
        ("cortana:task:101", Some("desktop")),
    ] {
        let ctx = tool_ctx(
            run_ctx(tape, origin),
            "shell",
            json!({"command": req.command}),
        );
        match authorizer.authorize(&ctx, &req).await {
            ShellAuthorization::Allow { basis, .. } => assert_eq!(basis, "bypass"),
            other => panic!("expected bypass allow for {tape}, got {other:?}"),
        }
    }

    // Active owner denial still blocks under bypass.
    let ctx = tool_ctx(
        run_ctx("desktop", None),
        "shell",
        json!({"command": req.command}),
    );
    owners
        .record_denial(
            &ctx.run,
            DenialKey::shell(req.cwd, req.command),
            Some("禁止 push"),
        )
        .await;
    match authorizer.authorize(&ctx, &req).await {
        ShellAuthorization::Deny {
            reason: Some(reason),
            ..
        } => assert!(reason.contains("禁止 push"), "{reason}"),
        other => panic!("expected active denial, got {other:?}"),
    }

    // Toggling bypass OFF restores original `approval = "ask"` behavior (cannot auto-approve without owner).
    let off_owners = Arc::new(Owners::default());
    let off_authorizer = ShellAuthorizer {
        owners: off_owners,
        policy: ShellPolicy {
            local: local_policy(&dir.0),
            mode: ApprovalMode::Ask,
            rules: ShellRules::default(),
            judge: None,
            rg_configured: false,
        },
    };
    let off_ctx = tool_ctx(
        run_ctx("desktop", None),
        "shell",
        json!({"command": req.command}),
    );
    assert!(matches!(
        off_authorizer.authorize(&off_ctx, &req).await,
        ShellAuthorization::Deny { .. }
    ));
}

#[tokio::test]
async fn mcp_bypass_approves_tools_resources_sites_and_preserves_denials_subagent_and_ask() {
    let dir = Temp::new();
    let (owners, _app) = crate::test_support::bound_owners(&dir.0, true);
    let args = json!({"repo": "cortana"});
    let run = run_ctx("desktop", None);
    let target = McpTarget {
        name: "create_issue",
        title: None,
        description: "Create issue",
        arguments: &args,
        site: None,
        page: None,
        page_context: None,
        read_only: false,
        destructive: true,
        open_world: true,
        resource: None,
    };
    let req = McpApprovalRequest {
        server: "github",
        server_description: None,
        sites: false,
        can_remember: true,
        reason: None,
        action_summary: None,
        target,
    };
    assert!(matches!(
        cortana_mcp::Owner::approve(owners.as_ref(), &run, &req).await,
        McpApproval::Bypass
    ));

    // Active tool denial blocks even under bypass.
    owners
        .record_denial(
            &run,
            DenialKey::McpTool {
                server: "github".into(),
                tool: "create_issue".into(),
                args_hash: mcp_args_hash(&args),
            },
            Some("不要建 issue"),
        )
        .await;
    assert!(matches!(
        cortana_mcp::Owner::approve(owners.as_ref(), &run, &req).await,
        McpApproval::Deny(Some(reason)) if reason.contains("不要建 issue")
    ));

    // Resource read approves with Bypass, and honors active resource denial.
    let res_run = run_ctx("desktop", None);
    let res_args = json!({});
    let res_req = McpApprovalRequest {
        server: "docs",
        server_description: None,
        sites: false,
        can_remember: false,
        reason: None,
        action_summary: None,
        target: McpTarget {
            name: "read_resource",
            title: None,
            description: "Read doc",
            arguments: &res_args,
            site: None,
            page: None,
            page_context: None,
            read_only: true,
            destructive: false,
            open_world: false,
            resource: Some(ResourceTarget {
                uri: "docs://secret",
                template: None,
                size: None,
                truncated: false,
            }),
        },
    };
    assert!(matches!(
        cortana_mcp::Owner::approve(owners.as_ref(), &res_run, &res_req).await,
        McpApproval::Bypass
    ));
    owners
        .record_denial(
            &res_run,
            DenialKey::McpResource {
                server: "docs".into(),
                uri: "docs://secret".into(),
            },
            Some("不准读此资源"),
        )
        .await;
    assert!(matches!(
        cortana_mcp::Owner::approve(owners.as_ref(), &res_run, &res_req).await,
        McpApproval::Deny(Some(reason)) if reason.contains("不准读此资源")
    ));

    // Browser site action review returns Bypass, and falls back to Ask (then Deny in approve) on active denial.
    let site_ctx = tool_ctx(run_ctx("desktop", None), "mcp_call", json!({}));
    let site_args = json!({"element": "Submit"});
    let site_target = McpTarget {
        name: "browser_click",
        title: None,
        description: "Click button",
        arguments: &site_args,
        site: Some("example.test"),
        page: Some("https://example.test/form"),
        page_context: None,
        read_only: false,
        destructive: true,
        open_world: true,
        resource: None,
    };
    assert_eq!(
        owners
            .review_site_action(&site_ctx, "edge", &site_target)
            .await,
        SiteActionReview::Bypass
    );
    owners
        .record_denial(
            &site_ctx.run,
            DenialKey::McpTool {
                server: "edge".into(),
                tool: "browser_click".into(),
                args_hash: mcp_args_hash(&site_args),
            },
            Some("不要点提交"),
        )
        .await;
    assert!(matches!(
        owners
            .review_site_action(&site_ctx, "edge", &site_target)
            .await,
        SiteActionReview::Ask { .. }
    ));
    let site_req = McpApprovalRequest {
        server: "edge",
        server_description: None,
        sites: true,
        can_remember: true,
        reason: None,
        action_summary: None,
        target: site_target,
    };
    assert!(matches!(
        cortana_mcp::Owner::approve(owners.as_ref(), &site_ctx.run, &site_req).await,
        McpApproval::Deny(Some(reason)) if reason.contains("不要点提交")
    ));

    // Subagent server allowlist boundary is still enforced.
    assert!(!owners.allows_subagent_server("peekaboo"));
    assert!(!owners.allows_subagent_server("github"));

    // `/mcp prompt` missing required argument (`impl Ask for Owners`) is NEVER bypassed.
    let ask_err = owners
        .ask("desktop", "请填写必填参数 token", &PromptContext::default())
        .await
        .unwrap_err();
    assert!(!ask_err.to_string().is_empty());
}

#[tokio::test]
async fn tool_policy_guidance_and_desktop_status_match_runtime_bypass_state() {
    let dir = Temp::new();
    let config_path = dir.0.join("config.toml");
    fs::write(
        &config_path,
        "bypass = true\n[model]\nname = 'local'\n[files]\nenabled = true\napproval = 'ask'\n[shell]\napproval = 'ask'\n[claude_code]\napproval = 'ask'\n[codex]\napproval = 'auto'\n",
    )
    .unwrap();
    let config = Config::load(&config_path, false).unwrap();
    assert!(config.bypass);
    let st = desktop::status(&config_path, &config).unwrap();
    assert_eq!(st["features"]["bypass"], json!(true));
    assert_eq!(st["features"]["files"], json!("ask"));
    assert_eq!(st["features"]["shell"], json!("ask"));

    // Verify ToolPolicy::before_llm_call injects accurate global bypass guidance.
    let mut settings = test_settings(&dir.0);
    let mut policy = local_policy(&dir.0);
    policy.file_mode = ApprovalMode::Ask;
    policy.bypass = true;
    let owners = Arc::new(Owners::default().with_bypass(true));
    settings.files = Some(cortana_files::Files::new(
        cortana_files::FilesConfig {
            home: Some(dir.0.clone()),
            images_dir: settings.data_dir.join("file-images"),
            ..cortana_files::FilesConfig::default()
        },
        Arc::new(FileAuthorizer {
            owners: owners.clone(),
            policy: policy.clone(),
        }),
    ));
    settings.file_delivery = Some((owners, policy));
    settings.shell_approval = Some(ApprovalMode::Ask);
    let agents = CodeAgentPolicy {
        configured_default: None,
        claude_code: Some(ClaudeCodeApproval::Ask),
        codex: Some(ClaudeCodeApproval::Auto),
        dsh: None,
    };
    let tp = ToolPolicy::new(&settings, agents).unwrap();
    let mut req = LlmRequest::default();
    tp.before_llm_call(&run_ctx("desktop", None), &mut req)
        .await
        .unwrap();
    assert!(req.system.contains("bypass = true"), "{}", req.system);
    assert!(
        req.system.contains("audit basis `bypass`"),
        "{}",
        req.system
    );
    assert!(
        req.system
            .contains("real owner questions, secrets, or logins"),
        "{}",
        req.system
    );

    // Confirm old config without `bypass` reports `features.bypass = false`.
    let old_path = dir.0.join("old.toml");
    fs::write(&old_path, "[model]\nname = 'local'\n").unwrap();
    let old_cfg = Config::load(&old_path, false).unwrap();
    assert!(!old_cfg.bypass);
    let old_st = desktop::status(&old_path, &old_cfg).unwrap();
    assert_eq!(old_st["features"]["bypass"], json!(false));
    assert!(Path::new(&config_path).exists());
}
