//! Opt-in, production-wiring acceptance driver for scripts/verify-subagent-real.mjs.
//! The model is deterministic. Every action is a normal model tool call on the app.
use super::*;
use cortana_mcp::{ApprovalDefault, McpConfig, ServerConfig, Transport};
use std::path::Path;
use tokio::sync::Barrier;

struct Probe {
    url: Option<String>,
    windows: [u32; 2],
    work: PathBuf,
    sync: Barrier,
    parent: Mutex<String>,
}
fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: String::new(),
        name: name.into(),
        arguments,
    }
}
fn browser(name: &str, arguments: Value) -> ToolCall {
    call(
        "mcp_call",
        json!({"name":format!("edge__browser_{name}"),"arguments":arguments}),
    )
}
fn tab_id(text: &str) -> &str {
    text.lines()
        .find_map(|s| s.strip_prefix("- Tab ID: "))
        .expect("stable id")
}

impl Probe {
    fn parent_step(&self, r: &[&ToolResult]) -> Option<ToolCall> {
        let edge = self.url.is_some();
        if let Some(base) = &self.url
            && r.is_empty()
        {
            return Some(browser(
                "tabs",
                json!({"action":"new","url":format!("{base}/owner-secret?secret=OWNER_ONLY_999")}),
            ));
        }
        for result in r {
            assert!(!result.is_error, "{}", result.content);
        }
        let i = r.len() - usize::from(edge);
        if i == 0 {
            if edge {
                *self.parent.lock().unwrap() = tab_id(&r[0].content).to_owned();
            }
            return Some(call(
                "subagent",
                json!({"tasks": (["A","B"].map(|lane|json!({"label":lane,"prompt":lane,"allowed_paths":[self.work]})))}),
            ));
        }
        let joined: Value = serde_json::from_str(&r[usize::from(edge)].content).unwrap();
        for child in joined["results"].as_array().unwrap() {
            assert_eq!(child["status"], "completed", "{child}");
        }
        if edge {
            if i == 1 {
                return Some(browser("tabs", json!({"action":"list"})));
            }
            // Capture evidence before the parent or the browser can shut down.
            let root = self.work.parent().unwrap();
            let audit = fs::read_to_string(root.join("contexts.jsonl")).unwrap();
            fs::write(root.join("at-join.jsonl"), audit).unwrap();
            let report = &r[2].content;
            assert!(
                report.contains("OWNER_ONLY_999")
                    && report.lines().filter(|s| s.starts_with("- t")).count() == 1,
                "{report}"
            );
        } else {
            // The same targets are immediately available to the parent after join.
            match i {
                1 | 2 => {
                    return Some(call(
                        "macos_ui",
                        json!({"action":"inspect_window","window_id":self.windows[i-1]}),
                    ));
                }
                3 | 4 => {
                    return Some(call(
                        "file_write",
                        json!({"path":self.work.join(if i==3{"A"}else{"B"}),"content":"released"}),
                    ));
                }
                _ => {}
            }
        }
        None
    }
    async fn edge_step(&self, lane: &str, base: &str, r: &[&ToolResult]) -> Option<ToolCall> {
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
                "tabs",
                json!({"action":"new","url":format!("{base}/pad?lane={lane}")}),
            ));
        }
        let tab = tab_id(&r[0].content);
        for result in r {
            for row in result
                .content
                .lines()
                .filter(|line| line.starts_with("- t") && line.contains(": ["))
            {
                assert!(row.starts_with(&format!("- {tab}: ")), "foreign row: {row}");
            }
        }
        let invoke = |name, args| Some(browser(name, args));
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
                invoke(
                    "snapshot",
                    json!({"tabId":self.parent.lock().unwrap().clone()}),
                )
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
    async fn native_step(&self, lane: &str, r: &[&ToolResult]) -> Option<ToolCall> {
        let i = usize::from(lane == "B");
        let wid = self.windows[i];
        let other = if i == 0 { "B" } else { "A" };
        for result in r {
            match result.call_id.as_str() {
                "3" => assert!(
                    result.is_error && result.content.contains("ProcessBusy:"),
                    "{}",
                    result.content
                ),
                "4" => assert!(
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
            0 => ui(json!({"action":"inspect_window","window_id":wid})),
            1 => Some(call(
                "file_write",
                json!({"path":self.work.join(lane),"content":lane}),
            )),
            2 => {
                self.sync.wait().await;
                ui(json!({"action":"inspect_window","window_id":self.windows[1-i]}))
            }
            3 => Some(call(
                "file_write",
                json!({"path":self.work.join(other),"content":"must fail"}),
            )),
            4..=7 => {
                let index = if r.len() == 4 { 0 } else { r.len() - 1 };
                let view: Value = serde_json::from_str(&r[index].content).unwrap();
                let mut args = json!({"window_id":wid,"snapshot_id":view["snapshot_id"]});
                if r.len() == 4 {
                    self.sync.wait().await;
                    args["action"] = json!("drag");
                    args["x"] = json!(60);
                    args["y"] = json!(90);
                    args["end_x"] = json!(300);
                    args["end_y"] = json!(140);
                    args["steps"] = json!(48);
                } else {
                    let name = ["BtnOne", "BtnTwo", "MarkerInput"][r.len() - 5];
                    let elem = view["elements"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|v| {
                            v["identifier"] == name || v["title"] == name || v["label"] == name
                        })
                        .expect("synthetic element");
                    args["ref"] = elem["ref"].clone();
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
            8 => {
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
            assert!(matches!(lane, "A" | "B"));
            if let Some(base) = self.url.as_deref() {
                self.edge_step(lane, base, &results).await
            } else {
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

fn edge(dir: &Path, owners: Arc<Owners>) -> Mcp {
    let cli = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/browser-mcp/dist/cli.js")
        .canonicalize()
        .unwrap();
    let mut server = ServerConfig::new(
        "edge".parse().unwrap(),
        Transport::Stdio {
            command: std::env::var("PROBE_NODE").unwrap().into(),
            args: vec![
                "--import".into(),
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../scripts/browser-context-audit.mjs")
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                cli.to_string_lossy().into_owned(),
                "--headless".into(),
                "--isolated-profile".into(),
                "--executable-path".into(),
                "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge".into(),
            ],
            env: Default::default(),
            cwd: Some(dir.into()),
        },
    );
    server.sites = true;
    server.policy.approval = ApprovalDefault::Allow;
    server.call_timeout = Duration::from_secs(15);
    Mcp::open(
        McpConfig {
            servers: vec![server],
            catalog_path: dir.join("catalog"),
            approvals_path: dir.join("approvals"),
            credentials_path: dir.join("credentials"),
            resources_dir: dir.join("resources"),
            images_dir: dir.join("images"),
            ..Default::default()
        },
        owners,
    )
    .unwrap()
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
        [0, 0]
    } else {
        ["A", "B"].map(|id| {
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
        sync: Barrier::new(2),
        parent: Mutex::default(),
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
        settings.mcp = Some(edge(&tmp.0, owners.clone()));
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
        for (i, lane) in ["A", "B"].iter().enumerate() {
            let pid = std::env::var(format!("PROBE_PID_{lane}"))
                .unwrap()
                .parse()
                .unwrap();
            let app_name = crate::window::fixture(pid, windows[i]).unwrap();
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
            .respond("cli", "Verify the two synthetic targets", None, None)
            .await
    });
    let result = tokio::time::timeout(Duration::from_secs(35), &mut turn).await;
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
