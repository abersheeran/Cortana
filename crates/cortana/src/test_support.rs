use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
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
                    let (token, method) = path.strip_prefix("/bot").unwrap().split_once('/').unwrap();
                    let (token, method) = (token.to_owned(), method.to_owned());
                    let mut length = 0;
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
                    }
                    let mut body = vec![0; length];
                    input.read_exact(&mut body).await.unwrap();
                    let call = Call { token, method, body: serde_json::from_slice(&body).unwrap() };
                    let reply = respond(&call);
                    let polling = call.method == "getUpdates";
                    log.lock().unwrap().push(call);
                    if let Some(reply) = reply {
                        if polling {
                            time::sleep(Duration::from_millis(25)).await;
                        }
                        let body = reply.body.to_string();
                        let bytes = format!(
                            "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            reply.status, body.len()
                        );
                        let _ = stream.write_all(bytes.as_bytes()).await;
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

impl Drop for BotApi {
    fn drop(&mut self) {
        self.task.abort();
    }
}
