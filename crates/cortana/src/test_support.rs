use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::{JoinHandle, JoinSet},
    time,
};

pub(crate) const TOKEN: &str = "123456:TEST-placeholder";
pub(crate) const USER: i64 = 100000001;

pub(crate) struct Temp(pub PathBuf);

impl Temp {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "cortana-app-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn no_processes() -> std::io::Result<String> {
    Ok(String::new())
}

#[derive(Clone)]
pub(crate) struct Call {
    pub method: String,
    pub token: String,
    pub body: Value,
}

pub(crate) struct BotReply {
    pub status: &'static str,
    pub body: Value,
}

impl BotReply {
    pub(crate) fn ok(result: Value) -> Self {
        Self {
            status: "200 OK",
            body: json!({"ok": true, "result": result}),
        }
    }

    pub(crate) fn normal(call: &Call) -> Self {
        Self::ok(match call.method.as_str() {
            "getMe" => json!({"id":100000002, "username":"ExampleBot"}),
            "getUpdates" => json!([]),
            "sendMessage" => json!({"message_id":42}),
            _ => json!(true),
        })
    }
}

pub(crate) struct BotApi {
    pub base: String,
    calls: Arc<Mutex<Vec<Call>>>,
    task: JoinHandle<()>,
}

impl BotApi {
    pub(crate) async fn start(
        respond: impl Fn(&Call) -> Option<BotReply> + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let respond = Arc::new(respond);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                let (mut stream, _) = tokio::select! {
                    accepted = listener.accept() => accepted.unwrap(),
                    Some(joined) = connections.join_next() => {
                        joined.unwrap();
                        continue;
                    }
                };
                let (respond, log) = (respond.clone(), log.clone());
                connections.spawn(async move {
                    let mut input = BufReader::new(&mut stream);
                    let mut line = String::new();
                    if input.read_line(&mut line).await.unwrap() == 0 {
                        return;
                    }
                    let path = line.split_whitespace().nth(1).unwrap();
                    let file = path.starts_with("/file/");
                    let path = path.strip_prefix("/file").unwrap_or(path);
                    let (token, path) = path.strip_prefix("/bot").unwrap().split_once('/').unwrap();
                    let method = if file { "download" } else { path };
                    let file_path = file.then(|| path.to_owned());
                    let (token, method) = (token.to_owned(), method.to_owned());
                    let mut length = 0;
                    let mut boundary = None;
                    loop {
                        line.clear();
                        input.read_line(&mut line).await.unwrap();
                        if line.trim().is_empty() {
                            break;
                        }
                        let (name, value) = line.split_once(':').unwrap();
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                        if name.eq_ignore_ascii_case("content-type") {
                            boundary = value.trim().strip_prefix("multipart/form-data; boundary=").map(str::to_owned);
                        }
                    }
                    let mut body = vec![0; length];
                    input.read_exact(&mut body).await.unwrap();
                    let body = if let Some(path) = file_path {
                        json!({"path":path})
                    } else if let Some(boundary) = boundary {
                        test_multipart(&body, &boundary)
                    } else {
                        serde_json::from_slice(&body).unwrap()
                    };
                    let call = Call { token, method, body };
                    let reply = respond(&call);
                    let polling = call.method == "getUpdates";
                    log.lock().unwrap().push(call);
                    if let Some(reply) = reply {
                        if polling {
                            time::sleep(Duration::from_millis(25)).await;
                        }
                        let body = if file && reply.status == "200 OK" {
                            STANDARD.decode(reply.body.as_str().unwrap()).unwrap()
                        } else {
                            reply.body.to_string().into_bytes()
                        };
                        let bytes = format!(
                            "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            reply.status, body.len()
                        );
                        if stream.write_all(bytes.as_bytes()).await.is_ok() {
                            let _ = stream.write_all(&body).await;
                        }
                    }
                });
            }
        });
        Self { base, calls, task }
    }

    pub(crate) fn matching(&self, method: &str, predicate: impl Fn(&Call) -> bool) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.method == method && predicate(call))
            .count()
    }

    pub(crate) fn records(&self, method: &str) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.method == method)
            .cloned()
            .collect()
    }

    pub(crate) async fn wait(&self, method: &str, predicate: impl Fn(&Call) -> bool) {
        time::timeout(Duration::from_secs(5), async {
            while self.matching(method, &predicate) == 0 {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
}

fn test_multipart(body: &[u8], boundary: &str) -> Value {
    let separator = format!("\r\n--{boundary}");
    let mut remaining = body
        .strip_prefix(format!("--{boundary}").as_bytes())
        .unwrap();
    let mut fields = Map::new();
    while let Some(part) = remaining.strip_prefix(b"\r\n") {
        let end = part
            .windows(separator.len())
            .position(|window| window == separator.as_bytes())
            .unwrap();
        let field = &part[..end];
        let header_end = field
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap();
        let header = std::str::from_utf8(&field[..header_end]).unwrap();
        let name = header
            .split_once("name=\"")
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        let value = &field[header_end + 4..];
        let value = if header.contains("filename=") {
            json!(STANDARD.encode(value))
        } else if name == "reply_parameters" {
            serde_json::from_slice(value).unwrap()
        } else {
            json!(std::str::from_utf8(value).unwrap())
        };
        fields.insert(name.into(), value);
        remaining = &part[end + separator.len()..];
    }
    assert_eq!(remaining, b"--\r\n");
    Value::Object(fields)
}

impl Drop for BotApi {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) fn local_policy(home: &std::path::Path) -> crate::policy::LocalPolicy {
    let data = home.join(".cortana");
    crate::policy::LocalPolicy {
        paths: crate::policy::LocalPaths::new(
            Some(home.into()),
            &data.join("config.toml"),
            &data,
            #[cfg(windows)]
            &|key| std::env::var(key).ok(),
        )
        .unwrap(),
        file_mode: crate::policy::ApprovalMode::Auto,
        file_rules: Default::default(),
        files_enabled: true,
        bypass: false,
    }
}

#[path = "../../cortana-channel-lark/tests/fixtures/installer.rs"]
pub(crate) mod fixture;

pub(crate) struct LarkFixture {
    root: PathBuf,
}

impl LarkFixture {
    pub(crate) fn new(temp: &Temp) -> Self {
        let root = temp.0.join("fake-lark");
        fs::create_dir(&root).unwrap();
        fixture::install(&root);
        Self { root }
    }

    pub(crate) fn command(&self) -> PathBuf {
        fixture::command(&self.root)
    }

    pub(crate) fn response(&self, command: &str, response: Value) {
        fs::write(
            self.root.join(format!("{command}.json")),
            response.to_string(),
        )
        .unwrap();
    }

    pub(crate) fn messages(&self, chat_id: &str, messages: Vec<Value>) {
        self.response(
            &format!("messages-{chat_id}"),
            json!({"ok":true,"data":{"messages":messages}}),
        );
    }

    pub(crate) fn calls(&self, name: &str) -> usize {
        fs::read_to_string(self.root.join("calls"))
            .unwrap_or_default()
            .lines()
            .filter(|&call| call == name)
            .count()
    }

    pub(crate) fn args(&self, name: &str) -> Vec<String> {
        fs::read_to_string(self.root.join(format!("{name}.args")))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

pub(crate) fn lark_message(id: &str, sender: &str, content: &str) -> Value {
    json!({
        "message_id": id, "sender":{"id":sender,"name":sender,"sender_type":"user"},
        "create_time":"2026-12-10 17:10", "msg_type":"text", "content":content,
    })
}

struct NoopTestModel;

#[async_trait::async_trait]
impl cortana_core::Model for NoopTestModel {
    async fn complete(
        &self,
        _: &cortana_core::LlmRequest,
        _: &mut (dyn FnMut(cortana_core::Delta) + Send),
    ) -> Result<cortana_core::LlmResponse, cortana_core::BoxError> {
        Ok(cortana_core::LlmResponse::default())
    }
}

pub(crate) fn bound_owners(
    dir: &std::path::Path,
    bypass: bool,
) -> (Arc<crate::claude_prompts::Owners>, Arc<crate::app::App>) {
    let data = dir.join("owners-app");
    fs::create_dir_all(&data).unwrap();
    let model: Arc<dyn cortana_core::Model> = Arc::new(NoopTestModel);
    let skills = cortana_skills::Skills::open(
        cortana_skills::SkillsConfig {
            dir: data.join("skills"),
            records: data.join("skills.json"),
            git: "git".into(),
        },
        model.clone(),
    )
    .unwrap();
    let app = Arc::new(
        crate::app::App::new(
            model.clone(),
            model.clone(),
            Arc::new(cortana_core::InMemoryTapeStore::default()),
            cortana_memory::Memory::open(data.join("memory")).unwrap(),
            crate::app::AppSettings {
                data_dir: data.clone(),
                context_tokens: 16_000,
                compact_model: model,
                compact_timeout: Duration::from_secs(5),
                max_steps: None,
                persona: String::new(),
                live: cortana_live::LiveConfig {
                    tasks_path: data.join("tasks.json"),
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
            },
        )
        .unwrap(),
    );
    let owners = Arc::new(crate::claude_prompts::Owners::default().with_bypass(bypass));
    owners.bind_app(&app);
    (owners, app)
}
