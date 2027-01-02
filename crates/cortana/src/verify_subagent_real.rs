//! Opt-in, production-wiring acceptance driver for scripts/verify-subagent-real.mjs.
//! The model is deterministic. Every action is a normal model tool call on the app.
use super::*;
use cortana_mcp::{ApprovalDefault, IsolatedBrowser, McpConfig, ServerConfig, Transport};
use std::collections::BTreeMap;
use std::path::Path;
use tokio::sync::Barrier;

struct Probe {
    url: Option<String>,
    windows: [u32; 4],
    work: PathBuf,
    app_dir: PathBuf,
    sync: Barrier,
    tabs: Mutex<[String; 2]>,
}
fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: String::new(),
        name: name.into(),
        arguments,
    }
}
fn browser(server: &str, name: &str, arguments: Value) -> ToolCall {
    call(
        "mcp_call",
        json!({"name":format!("{server}__browser_{name}"),"arguments":arguments}),
    )
}
fn tab_id(text: &str) -> &str {
    text.lines()
        .find_map(|s| s.strip_prefix("- Tab ID: "))
        .expect("stable id")
}
fn find_ref(view: &Value, name: &str) -> Value {
    view["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["identifier"] == name || v["title"] == name || v["label"] == name)
        .expect("synthetic element")["ref"]
        .clone()
}

impl Probe {
    fn parent_step(&self, r: &[&ToolResult]) -> Option<ToolCall> {
        for result in r {
            assert!(!result.is_error, "{}", result.content);
        }
        if let Some(base) = &self.url {
            match r.len() {
                0 => {
                    // Phase 1: default isolated subagents against `--extension --background` server
                    // via production `isolated_browser::attach` companion.
                    Some(call(
                        "subagent",
                        json!({"tasks": (["A","B"].map(|lane|json!({
                            "label": lane, "prompt": lane, "allowed_paths": [self.work]
                        })))}),
                    ))
                }
                1 => {
                    let joined: Value = serde_json::from_str(&r[0].content).unwrap();
                    for child in joined["results"].as_array().unwrap() {
                        assert_eq!(child["status"], "completed", "{child}");
                    }
                    // Capture companion context-close evidence before shutdown.
                    let root = self.work.parent().unwrap();
                    let audit = fs::read_to_string(root.join("contexts.jsonl")).unwrap();
                    fs::write(root.join("at-join.jsonl"), audit).unwrap();
                    // Ephemeral companion must NEVER create or pollute parent's catalog file.
                    assert!(
                        !self.app_dir.join("catalog").exists(),
                        "isolated companion polluted parent catalog"
                    );
                    // Phase 2: open parent secret tab on `shared_edge` (local headless, never owner's Edge).
                    Some(browser(
                        "shared_edge",
                        "tabs",
                        json!({"action":"new","url":format!("{base}/owner-secret?secret=OWNER_ONLY_999")}),
                    ))
                }
                2 => {
                    // Dispatch explicit `browser_mode: "shared"` subagent targeting the same origin.
                    Some(call(
                        "subagent",
                        json!({"tasks": [{
                            "label": "S",
                            "prompt": "S",
                            "browser_mode": "shared",
                            "allowed_paths": [self.work]
                        }]}),
                    ))
                }
                3 => {
                    let joined: Value = serde_json::from_str(&r[2].content).unwrap();
                    assert_eq!(joined["results"][0]["status"], "completed", "{joined}");
                    Some(browser("shared_edge", "tabs", json!({"action":"list"})))
                }
                4 => {
                    let report = &r[3].content;
                    assert!(
                        report.contains("OWNER_ONLY_999")
                            && report.lines().filter(|s| s.starts_with("- t")).count() == 1,
                        "{report}"
                    );
                    // Companion schema (`isolatedContext`) must never pollute primary `edge`'s catalog.
                    let catalog: Value = serde_json::from_str(
                        &fs::read_to_string(self.app_dir.join("catalog")).unwrap(),
                    )
                    .unwrap();
                    if let Some(edge_entry) = catalog["servers"].get("edge") {
                        assert!(
                            !edge_entry.to_string().contains("isolatedContext"),
                            "companion schema polluted primary edge catalog: {edge_entry}"
                        );
                    }
                    None
                }
                _ => unreachable!(),
            }
        } else {
            match r.len() {
                0 => Some(call(
                    "subagent",
                    json!({"tasks": [
                        {"label": "A", "prompt": "A", "allowed_paths": [self.work], "allowed_windows": [self.windows[0]]},
                        {"label": "B", "prompt": "B", "allowed_paths": [self.work], "allowed_windows": [self.windows[1]]},
                        {"label": "C", "prompt": "C", "allowed_paths": [self.work], "allowed_windows": [self.windows[2], self.windows[3]]},
                        {"label": "D", "prompt": "D", "allowed_paths": [self.work]}
                    ]}),
                )),
                1..=3 => {
                    if r.len() == 1 {
                        let joined: Value = serde_json::from_str(&r[0].content).unwrap();
                        for child in joined["results"].as_array().unwrap() {
                            assert_eq!(child["status"], "completed", "{child}");
                        }
                    }
                    let wid = [self.windows[0], self.windows[1], self.windows[3]][r.len() - 1];
                    Some(call(
                        "macos_ui",
                        json!({"action":"inspect_window","window_id":wid}),
                    ))
                }
                4 | 5 => Some(call(
                    "file_write",
                    json!({"path":self.work.join(if r.len()==4{"A"}else{"B"}),"content":"released"}),
                )),
                _ => None,
            }
        }
    }

    async fn shared_edge_step(&self, base: &str, r: &[&ToolResult]) -> Option<ToolCall> {
        match r.len() {
            0 => Some(browser(
                "shared_edge",
                "tabs",
                json!({"action":"new","url":format!("{base}/same-site-conflict")}),
            )),
            1 => {
                assert!(
                    r[0].is_error && r[0].content.contains("SiteBusy:"),
                    "{}",
                    r[0].content
                );
                Some(browser("shared_edge", "tabs", json!({"action":"list"})))
            }
            2 => {
                assert!(!r[1].is_error, "{}", r[1].content);
                assert!(
                    !r[1].content.contains("OWNER_ONLY_999")
                        && !r[1].content.contains("owner-secret"),
                    "{}",
                    r[1].content
                );
                None
            }
            _ => unreachable!(),
        }
    }

    async fn edge_step(&self, lane: &str, base: &str, r: &[&ToolResult]) -> Option<ToolCall> {
        if lane == "S" {
            return self.shared_edge_step(base, r).await;
        }
        let idx = usize::from(lane == "B");
        let marker = if lane == "A" {
            "EDGE_ALPHA_101"
        } else {
            "EDGE_BETA_202"
        };
        let sibling = if lane == "A" { "lane=B" } else { "lane=A" };
        for result in r {
            let text = &result.content;
            assert!(
                !text.contains("OWNER_ONLY_999")
                    && !text.contains("owner-secret")
                    && !text.contains(sibling),
                "{text}"
            );
            if result.call_id == "7" {
                assert!(result.is_error && text.contains("TabBusy:"), "{text}");
            } else {
                assert!(!result.is_error, "{text}");
            }
        }
        if r.is_empty() {
            return Some(browser(
                "edge",
                "tabs",
                json!({"action":"new","url":format!("{base}/pad?lane={lane}")}),
            ));
        }
        let tab = tab_id(&r[0].content);
        if r.len() == 1 {
            self.tabs.lock().unwrap()[idx] = tab.to_owned();
        }
        for result in r {
            for row in result
                .content
                .lines()
                .filter(|line| line.starts_with("- t") && line.contains(": ["))
            {
                assert!(row.starts_with(&format!("- {tab}: ")), "foreign row: {row}");
            }
        }
        let invoke = |name, args| Some(browser("edge", name, args));
        match r.len() {
            1 => {
                self.sync.wait().await;
                invoke(
                    "drag",
                    json!({"tabId":tab,"startX":40,"startY":60,"endX":440,"endY":140,"steps":60}),
                )
            }
            2 => invoke("click", json!({"tabId":tab,"x":100,"y":225})),
            3 => {
                let row = r[2]
                    .content
                    .lines()
                    .find(|s| s.contains("textbox"))
                    .unwrap();
                let reference = row
                    .split_once("[ref=")
                    .unwrap()
                    .1
                    .split(']')
                    .next()
                    .unwrap();
                invoke(
                    "type",
                    json!({"tabId":tab,"ref":reference,"text":marker,"slowly":true}),
                )
            }
            4 => invoke(
                "evaluate",
                json!({"tabId":tab,"function":format!("() => {{localStorage.lane='{lane}'; document.cookie='lane={lane}; path=/';}}")}),
            ),
            5 => {
                self.sync.wait().await;
                invoke("tabs", json!({"action":"list"}))
            }
            6 => {
                let report = &r[5].content;
                assert!(
                    report.contains(&format!("- {tab}:"))
                        && report.lines().filter(|s| s.starts_with("- t")).count() == 1
                );
                let sibling_tab = self.tabs.lock().unwrap()[1 - idx].clone();
                invoke("snapshot", json!({"tabId": sibling_tab}))
            }
            7 => invoke(
                "evaluate",
                json!({"tabId":tab,"function":"() => ({events:window.events, input:document.querySelector('input').value, storage:localStorage.lane, cookie:document.cookie})"}),
            ),
            8 => {
                let text = r[7].content.split_once("### Result").unwrap().1;
                let data: Value =
                    serde_json::from_str(&text[text.find('{').unwrap()..=text.rfind('}').unwrap()])
                        .unwrap();
                assert_eq!(data["storage"], lane);
                assert_eq!(data["cookie"], format!("lane={lane}"));
                assert_eq!(data["input"], marker);
                fs::write(self.work.join(format!("{lane}.json")), data.to_string()).unwrap();
                self.sync.wait().await;
                None
            }
            _ => unreachable!(),
        }
    }

    async fn multi_window_same_pid_step(&self, r: &[&ToolResult]) -> Option<ToolCall> {
        for result in r {
            assert!(
                !result.is_error,
                "lane=C call_id={} err={}",
                result.call_id, result.content
            );
        }
        let ui = |args| Some(call("macos_ui", args));
        let (w1, w2) = (self.windows[2], self.windows[3]);
        match r.len() {
            0 => ui(json!({"action": "list_windows"})),
            1 => {
                let listed: Value = serde_json::from_str(&r[0].content).unwrap();
                let ids: Vec<u32> = listed["windows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|w| w["window_id"].as_u64().unwrap() as u32)
                    .collect();
                assert_eq!(ids.len(), 2, "must list only assigned windows: {listed}");
                assert!(ids.contains(&w1) && ids.contains(&w2), "{listed}");
                ui(json!({"action":"inspect_window","window_id":w1}))
            }
            2 => {
                let view: Value = serde_json::from_str(&r[1].content).unwrap();
                ui(json!({
                    "action": "type",
                    "window_id": w1,
                    "snapshot_id": view["snapshot_id"],
                    "ref": find_ref(&view, "MarkerInput"),
                    "text": "MAC_WIN1_501"
                }))
            }
            3 => ui(json!({"action":"inspect_window","window_id":w2})),
            4 => {
                let view: Value = serde_json::from_str(&r[3].content).unwrap();
                ui(json!({
                    "action": "type",
                    "window_id": w2,
                    "snapshot_id": view["snapshot_id"],
                    "ref": find_ref(&view, "MarkerInput"),
                    "text": "MAC_WIN2_502X"
                }))
            }
            5 => {
                let view: Value = serde_json::from_str(&r[4].content).unwrap();
                ui(json!({
                    "action": "press_key",
                    "window_id": w2,
                    "snapshot_id": view["snapshot_id"],
                    "ref": find_ref(&view, "MarkerInput"),
                    "key": "Backspace"
                }))
            }
            6 => None,
            _ => unreachable!(),
        }
    }

    async fn native_step(&self, lane: &str, r: &[&ToolResult]) -> Option<ToolCall> {
        if lane == "C" {
            return self.multi_window_same_pid_step(r).await;
        }
        if lane == "D" {
            return None;
        }
        let i = usize::from(lane == "B");
        let wid = self.windows[i];
        let other = if i == 0 { "B" } else { "A" };
        for result in r {
            match result.call_id.as_str() {
                "4" => assert!(
                    result.is_error && result.content.contains("WindowNotInSubagentScope"),
                    "{}",
                    result.content
                ),
                "5" => assert!(
                    result.is_error && result.content.contains("FileBusy:"),
                    "{}",
                    result.content
                ),
                _ => assert!(
                    !result.is_error,
                    "lane={lane} call_id={} err={}",
                    result.call_id, result.content
                ),
            }
        }
        let ui = |args| Some(call("macos_ui", args));
        match r.len() {
            0 => ui(json!({"action": "list_windows"})),
            1 => {
                // Scoped list_windows MUST leak zero sibling or unrelated desktop window titles.
                let listed: Value = serde_json::from_str(&r[0].content).unwrap();
                let wins = listed["windows"].as_array().unwrap();
                assert_eq!(wins.len(), 1, "foreign window leaked: {listed}");
                assert_eq!(wins[0]["window_id"], wid, "{listed}");
                ui(json!({"action":"inspect_window","window_id":wid}))
            }
            2 => Some(call(
                "file_write",
                json!({"path":self.work.join(lane),"content":lane}),
            )),
            3 => {
                self.sync.wait().await;
                ui(json!({"action":"inspect_window","window_id":self.windows[1-i]}))
            }
            4 => Some(call(
                "file_write",
                json!({"path":self.work.join(other),"content":"must fail"}),
            )),
            5..=8 => {
                let index = if r.len() == 5 { 1 } else { r.len() - 1 };
                let view: Value = serde_json::from_str(&r[index].content).unwrap();
                let mut args = json!({"window_id":wid,"snapshot_id":view["snapshot_id"]});
                if r.len() == 5 {
                    self.sync.wait().await;
                    args["action"] = json!("drag");
                    args["x"] = json!(60);
                    args["y"] = json!(90);
                    args["end_x"] = json!(300);
                    args["end_y"] = json!(140);
                    args["steps"] = json!(48);
                } else {
                    let name = ["BtnOne", "BtnTwo", "MarkerInput"][r.len() - 6];
                    args["ref"] = find_ref(&view, name);
                    if name == "MarkerInput" {
                        args["action"] = json!("type");
                        args["text"] = json!(if i == 0 {
                            "MAC_ALPHA_303"
                        } else {
                            "MAC_BETA_404"
                        });
                    } else {
                        args["action"] = json!("click");
                    }
                }
                ui(args)
            }
            9 => {
                assert_eq!(fs::read_to_string(self.work.join(lane)).unwrap(), lane);
                self.sync.wait().await;
                None
            }
            _ => unreachable!(),
        }
    }
}

#[async_trait]
impl Model for Probe {
    async fn complete(
        &self,
        req: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let results = req
            .messages
            .iter()
            .filter_map(|m| {
                if let Message::Tool(r) = m {
                    Some(r)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        let child = !req.tools.iter().any(|t| t.name == "subagent");
        let next = if child {
            let lane = req
                .messages
                .iter()
                .find_map(|m| {
                    if let Message::User(t) = m {
                        Some(t.as_str())
                    } else {
                        None
                    }
                })
                .unwrap();
            if lane == "D" {
                assert!(
                    !req.tools.iter().any(|t| t.name == "macos_ui"),
                    "unassigned subagent must not see macos_ui"
                );
            }
            if let Some(base) = self.url.as_deref() {
                assert!(matches!(lane, "A" | "B" | "S"));
                self.edge_step(lane, base, &results).await
            } else {
                assert!(matches!(lane, "A" | "B" | "C" | "D"));
                self.native_step(lane, &results).await
            }
        } else {
            self.parent_step(&results)
        };
        let mut message = AssistantMessage::default();
        if let Some(mut call) = next {
            call.id = (results.len() + 1).to_string();
            message.tool_calls.push(call);
        } else {
            message.content = "verified".into();
        }
        Ok(LlmResponse {
            message,
            ..Default::default()
        })
    }
}

async fn edge(dir: &Path, owners: Arc<Owners>) -> Mcp {
    let cli = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/browser-mcp/dist/cli.js")
        .canonicalize()
        .unwrap();
    let audit = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/browser-context-audit.mjs")
        .canonicalize()
        .unwrap();
    let node: PathBuf = std::env::var("PROBE_NODE").unwrap().into();

    // Owner-like primary `--extension --background` server with a canary extension token.
    // Production `isolated_browser::attach` derives a clean headless Edge companion from it.
    let mut extension_edge = ServerConfig::new(
        "edge".parse().unwrap(),
        Transport::Stdio {
            command: node.clone(),
            args: vec![
                "--import".into(),
                audit.to_string_lossy().into_owned(),
                cli.to_string_lossy().into_owned(),
                "--extension".into(),
                "--background".into(),
            ],
            env: BTreeMap::from([
                (
                    "PLAYWRIGHT_MCP_EXTENSION_TOKEN".into(),
                    "canary-config-token".into(),
                ),
                ("PLAYWRIGHT_MCP_EXTENSION".into(), "1".into()),
            ]),
            cwd: Some(dir.into()),
        },
    );
    extension_edge.sites = true;
    extension_edge.policy.approval = ApprovalDefault::Allow;
    extension_edge.call_timeout = Duration::from_secs(15);

    // Pin the shared gateway to the fresh profile created by this test driver.
    let port_file = dir.parent().unwrap().join("shared-edge/DevToolsActivePort");
    let endpoint = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(data) = fs::read_to_string(&port_file)
                && let Some((port, path)) = data.trim().split_once('\n')
                && let Ok(port) = port.trim().parse::<u16>()
                && path.starts_with("/devtools/browser/")
            {
                break format!("ws://127.0.0.1:{port}{path}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("headless Edge did not publish its test endpoint");
    let mut shared_edge = ServerConfig::new(
        "shared_edge".parse().unwrap(),
        Transport::Stdio {
            command: node,
            args: vec![
                cli.to_string_lossy().into_owned(),
                "--shared-background".into(),
                "--no-extension".into(),
            ],
            env: BTreeMap::from([("CORTANA_SHARED_CDP_WS".into(), endpoint)]),
            cwd: Some(dir.into()),
        },
    );
    shared_edge.sites = true;
    shared_edge.policy.approval = ApprovalDefault::Allow;
    shared_edge.call_timeout = Duration::from_secs(15);

    let mut config = McpConfig {
        servers: vec![extension_edge, shared_edge],
        catalog_path: dir.join("catalog"),
        approvals_path: dir.join("approvals"),
        credentials_path: dir.join("credentials"),
        resources_dir: dir.join("resources"),
        images_dir: dir.join("images"),
        ..Default::default()
    };
    crate::isolated_browser::attach(&mut config);
    assert!(
        matches!(
            config.servers[0].isolated_browser,
            IsolatedBrowser::Companion(_)
        ),
        "expected isolated companion for edge, got {:?}",
        config.servers[0].isolated_browser
    );
    Mcp::open(config, owners).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires scripts/verify-subagent-real.mjs and synthetic fixtures"]
async fn real_lanes() {
    let stage = PathBuf::from(std::env::var("PROBE_STAGE").unwrap())
        .canonicalize()
        .unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    assert_eq!(stage.parent(), Some(root.as_path()));
    assert!(
        stage
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".subagent-real-")
    );
    let url = std::env::var("PROBE_PORT")
        .ok()
        .map(|s| format!("http://127.0.0.1:{}", s.parse::<u16>().unwrap()));
    let work = stage.join("work");
    fs::create_dir(&work).unwrap();
    let tmp = Temp(stage.join("app"));
    fs::create_dir(&tmp.0).unwrap();
    let windows = if url.is_some() {
        [0, 0, 0, 0]
    } else {
        ["A", "B", "C1", "C2"].map(|id| {
            std::env::var(format!("PROBE_WID_{id}"))
                .unwrap()
                .parse()
                .unwrap()
        })
    };
    let model = Arc::new(Probe {
        url,
        windows,
        work,
        app_dir: tmp.0.clone(),
        sync: Barrier::new(2),
        tabs: Mutex::default(),
    });
    let owners = Arc::new(Owners::default());
    let mut settings = tmp.settings(model.clone());
    let mut policy = crate::test_support::local_policy(&stage);
    policy.paths =
        crate::policy::LocalPaths::new(Some(stage.clone()), &tmp.0.join("config.toml"), &tmp.0)
            .unwrap();
    settings.file_delivery = Some((owners.clone(), policy.clone()));
    settings.files = Some(Files::new(
        FilesConfig {
            home: Some(stage.clone()),
            images_dir: tmp.0.join("file-images"),
            ..Default::default()
        },
        Arc::new(crate::file_prompts::FileAuthorizer {
            owners: owners.clone(),
            policy,
        }),
    ));
    if model.url.is_some() {
        settings.mcp = Some(edge(&tmp.0, owners.clone()).await);
    }
    let app = Arc::new(
        App::new(
            model.clone(),
            model.clone(),
            Arc::new(InMemoryTapeStore::default()),
            Memory::open(&tmp.0).unwrap(),
            settings,
        )
        .unwrap(),
    );
    owners.bind_app(&app);
    if model.url.is_none() {
        for (pid_key, wid) in [
            ("PROBE_PID_A", windows[0]),
            ("PROBE_PID_B", windows[1]),
            ("PROBE_PID_C", windows[2]),
        ] {
            let pid = std::env::var(pid_key).unwrap().parse().unwrap();
            let app_name = crate::window::fixture(pid, wid).unwrap();
            app.approvals.grant_topic_in_scope(
                "cli",
                "cli",
                crate::approvals::TopicScope::Application(pid, app_name),
            );
        }
    }
    // Always shut down the owned stdio browser even if a fixture assertion panics.
    let runner = app.clone();
    let mut turn = tokio::spawn(async move {
        runner
            .respond("cli", "Verify the synthetic targets", None, None)
            .await
    });
    let result = tokio::time::timeout(Duration::from_secs(45), &mut turn).await;
    if result.is_err() {
        turn.abort();
        let _ = turn.await;
    }
    if let Some(mcp) = &app.mcp {
        mcp.shutdown().await;
    }
    assert_eq!(result.unwrap().unwrap().unwrap(), "verified");
    assert_eq!(
        fs::read_dir(tmp.0.join("subagent-work")).unwrap().count(),
        0
    );
    fs::write(stage.join("verified"), "ok").unwrap();
}
