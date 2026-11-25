//! Streamable HTTP servers and OAuth logins against a fake on a loopback listener. The fake
//! is both the MCP endpoint and its authorization server: metadata discovery, client
//! registration, and the token endpoint. Nothing leaves the machine.
#![cfg(unix)]

use std::{
    collections::HashMap,
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use cortana_core::{BoxError, InMemoryTapeStore, RunContext, Tape, ToolCall, ToolContext};
use cortana_mcp::{
    Approval, ApprovalRequest, Authorization, HttpAuth, Mcp, McpConfig, Owner, ServerConfig,
    Transport,
};
use reqwest::{StatusCode, Url};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// The session the fake MCP endpoint assigns.
const SESSION: &str = "session-1";
/// The client the fake authorization server registers.
const REGISTERED: &str = "registered-client";

/// One request the fake received.
#[derive(Clone, Debug)]
struct Request {
    method: String,
    target: String,
    /// Names in lowercase.
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn form(&self) -> HashMap<String, String> {
        query(&format!(
            "http://form/?{}",
            String::from_utf8_lossy(&self.body)
        ))
    }

    /// The JSON-RPC method of a POST to the MCP endpoint.
    fn rpc(&self) -> String {
        self.json()["method"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }
}

/// The query parameters of `url`.
fn query(url: &str) -> HashMap<String, String> {
    Url::parse(url)
        .expect("a URL")
        .query_pairs()
        .into_owned()
        .collect()
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: body.to_string().into_bytes(),
        }
    }

    fn with(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }
}

/// What the fake does.
#[derive(Clone, Copy, Default)]
struct Setup {
    /// Publish OAuth metadata and challenge requests without an issued token.
    oauth: bool,
    /// Publish a registration endpoint.
    registration: bool,
    /// A static bearer token the MCP endpoint takes, as configured in the headers.
    token: Option<&'static str>,
}

/// A code the owner approved in the "browser".
struct Grant {
    client_id: String,
    redirect_uri: String,
    challenge: String,
}

#[derive(Default)]
struct State {
    requests: Vec<Request>,
    /// The newest access and refresh token the authorization server issued.
    access: Option<String>,
    refresh: Option<String>,
    grants: HashMap<String, Grant>,
    codes: u32,
    issued: u32,
}

struct Fake {
    /// `http://127.0.0.1:<port>`, which is also the issuer.
    base: String,
    setup: Setup,
    state: Mutex<State>,
}

impl Fake {
    async fn start(setup: Setup) -> Arc<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let fake = Arc::new(Self {
            base,
            setup,
            state: Mutex::default(),
        });
        let serving = fake.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serving.clone().handle(stream));
            }
        });
        fake
    }

    fn url(&self) -> String {
        format!("{}/mcp", self.base)
    }

    fn requests(&self) -> Vec<Request> {
        self.state.lock().unwrap().requests.clone()
    }

    /// Requests to the MCP endpoint, which excludes OAuth discovery's probe.
    fn mcp_requests(&self) -> Vec<Request> {
        self.requests()
            .into_iter()
            .filter(|request| request.path() == "/mcp" && request.method != "GET")
            .collect()
    }

    fn to(&self, path: &str) -> Vec<Request> {
        self.requests()
            .into_iter()
            .filter(|request| request.path() == path)
            .collect()
    }

    /// Makes the authorization server reject every refresh token.
    fn revoke_refresh(&self) {
        self.state.lock().unwrap().refresh = None;
    }

    /// Plays the owner's browser: logs in at `link` and returns the address the
    /// authorization server sends the browser back to, with `iss` as the issuer.
    fn approve(&self, link: &str, iss: &str) -> Url {
        assert!(
            link.starts_with(&format!("{}/authorize?", self.base)),
            "{link}"
        );
        let params = query(link);
        assert_eq!(params["response_type"], "code");
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(params["resource"], self.url());
        let mut state = self.state.lock().unwrap();
        state.codes += 1;
        let code = format!("code-{}", state.codes);
        state.grants.insert(
            code.clone(),
            Grant {
                client_id: params["client_id"].clone(),
                redirect_uri: params["redirect_uri"].clone(),
                challenge: params["code_challenge"].clone(),
            },
        );
        let mut back = Url::parse(&params["redirect_uri"]).unwrap();
        back.query_pairs_mut()
            .append_pair("code", &code)
            .append_pair("state", &params["state"])
            .append_pair("iss", iss);
        back
    }

    async fn handle(self: Arc<Self>, mut stream: TcpStream) {
        let Some(request) = read_request(&mut stream).await else {
            return;
        };
        let response = self.answer(&request);
        self.state.lock().unwrap().requests.push(request);
        write_response(&mut stream, response).await;
    }

    fn answer(&self, request: &Request) -> Response {
        let oauth = self.setup.oauth;
        match (request.method.as_str(), request.path()) {
            (_, "/mcp") => self.mcp(request),
            ("GET", "/.well-known/oauth-protected-resource/mcp") if oauth => Response::json(
                200,
                json!({"resource": self.url(), "authorization_servers": [self.base]}),
            ),
            ("GET", "/.well-known/oauth-authorization-server") if oauth => {
                Response::json(200, self.metadata())
            }
            ("POST", "/register") if self.setup.registration => {
                let body = request.json();
                Response::json(
                    201,
                    json!({
                        "client_id": REGISTERED,
                        "client_name": body["client_name"],
                        "redirect_uris": body["redirect_uris"],
                    }),
                )
            }
            ("POST", "/token") if oauth => self.token(request),
            _ => Response::empty(404),
        }
    }

    fn metadata(&self) -> Value {
        let base = &self.base;
        let mut metadata = json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
            "authorization_response_iss_parameter_supported": true,
        });
        if self.setup.registration {
            metadata["registration_endpoint"] = json!(format!("{base}/register"));
        }
        metadata
    }

    fn mcp(&self, request: &Request) -> Response {
        if !self.authorized(request) {
            let response = Response::empty(401);
            if !self.setup.oauth {
                return response;
            }
            let metadata = format!(
                "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
                self.base
            );
            return response.with("WWW-Authenticate", metadata);
        }
        match request.method.as_str() {
            "POST" => self.rpc(request),
            "DELETE" => Response::empty(200),
            _ => Response::empty(405),
        }
    }

    fn authorized(&self, request: &Request) -> bool {
        let state = self.state.lock().unwrap();
        let taken = [self.setup.token, state.access.as_deref()];
        if !self.setup.oauth && self.setup.token.is_none() {
            return true;
        }
        let bearer = request
            .header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "));
        bearer.is_some_and(|bearer| taken.contains(&Some(bearer)))
    }

    /// JSON-RPC with the pre-2026 `initialize` lifecycle and one tool.
    fn rpc(&self, request: &Request) -> Response {
        let message = request.json();
        let Some(id) = message.get("id").cloned() else {
            return Response::empty(202);
        };
        let params = &message["params"];
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" => {
                let result = json!({
                    "protocolVersion": params["protocolVersion"],
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "http-test", "version": "0.1.0"},
                });
                let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
                return Response::json(200, reply).with("Mcp-Session-Id", SESSION);
            }
            "tools/list" => Ok(json!({"tools": [{
                "name": "echo",
                "description": "Echo the text back.",
                "inputSchema": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                },
            }]})),
            "tools/call" => match params["arguments"]["text"].as_str() {
                Some(text) => Ok(json!({"content": [{"type": "text", "text": text}]})),
                None => Err((-32602, "echo needs a string `text`".to_owned())),
            },
            // Including `server/discover`: a correlated error makes rmcp fall back to `initialize`.
            method => Err((-32601, format!("Method not found: {method}"))),
        };
        let reply = match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, text)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}})
            }
        };
        Response::json(200, reply)
    }

    /// The token endpoint: a code with its PKCE verifier, or the newest refresh token. Each
    /// grant issues new tokens and retires the old ones.
    fn token(&self, request: &Request) -> Response {
        let form = request.form();
        let field = |name: &str| form.get(name).map(String::as_str);
        let mut state = self.state.lock().unwrap();
        let valid = field("resource") == Some(&self.url())
            && match field("grant_type") {
                Some("authorization_code") => {
                    let grant = field("code").and_then(|code| state.grants.remove(code));
                    grant.is_some_and(|grant| {
                        field("client_id") == Some(&grant.client_id)
                            && field("redirect_uri") == Some(&grant.redirect_uri)
                            && field("code_verifier")
                                .is_some_and(|verifier| s256(verifier) == grant.challenge)
                    })
                }
                Some("refresh_token") => {
                    field("refresh_token").is_some()
                        && field("refresh_token") == state.refresh.as_deref()
                }
                _ => false,
            };
        if !valid {
            return Response::json(400, json!({"error": "invalid_grant"}));
        }
        state.issued += 1;
        let access = format!("access-{}", state.issued);
        let refresh = format!("refresh-{}", state.issued);
        state.access = Some(access.clone());
        state.refresh = Some(refresh.clone());
        Response::json(
            200,
            json!({
                "access_token": access,
                "token_type": "Bearer",
                "expires_in": 3600,
                "refresh_token": refresh,
            }),
        )
    }
}

/// One HTTP/1.1 request with a `Content-Length` body, or `None` if the client hung up.
async fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut data = Vec::new();
    let mut chunk = [0; 4096];
    let head_end = loop {
        if let Some(end) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&chunk[..read]);
    };
    let head = std::str::from_utf8(&data[..head_end]).ok()?.to_owned();
    let mut lines = head.split("\r\n");
    let mut start = lines.next()?.split_whitespace();
    let (method, target) = (start.next()?.to_owned(), start.next()?.to_owned());
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = data[head_end..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(Request {
        method,
        target,
        headers,
        body,
    })
}

/// Writes `response` and closes the connection, so each request gets its own.
async fn write_response(stream: &mut TcpStream, response: Response) {
    let reason = match response.status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Method Not Allowed",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        response.body.len()
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&response.body).await;
    let _ = stream.shutdown().await;
}

/// The PKCE S256 challenge of `verifier`: unpadded base64url of its SHA-256.
fn s256(verifier: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let digest = sha256(verifier.as_bytes());
    let mut out = String::new();
    for chunk in digest.chunks(3) {
        let bits = chunk.iter().enumerate().fold(0_u32, |bits, (i, byte)| {
            bits | u32::from(*byte) << (16 - 8 * i)
        });
        for i in 0..=chunk.len() {
            out.push(char::from(ALPHABET[(bits >> (18 - 6 * i) & 63) as usize]));
        }
    }
    out
}

/// SHA-256 (FIPS 180-4), so the fake checks PKCE without another dependency.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut hash: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    for block in message.chunks(64) {
        let mut w = [0_u32; 64];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes(word.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut v = hash;
        for i in 0..64 {
            let [a, b, c, d, e, f, g, h] = v;
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(majority);
            v = [t1.wrapping_add(t2), a, b, c, d.wrapping_add(t1), e, f, g];
        }
        for (word, add) in hash.iter_mut().zip(v) {
            *word = word.wrapping_add(add);
        }
    }
    let mut out = [0; 32];
    for (bytes, word) in out.chunks_mut(4).zip(hash) {
        bytes.copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// A directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(test: &str) -> Self {
        let path = env::temp_dir().join(format!("cortana-mcp-http-{}-{test}", process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("the temp dir is created");
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn credentials(&self) -> PathBuf {
        self.path("data/mcp-credentials.json")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Allows every call.
struct Allow;

#[async_trait]
impl Owner for Allow {
    async fn approve(&self, _run: &RunContext, _request: &ApprovalRequest<'_>) -> Approval {
        Approval::Allow
    }

    async fn notify(&self, _run: &RunContext, _text: &str) -> Result<(), BoxError> {
        Ok(())
    }
}

fn server(name: &str, url: &str, headers: &[(&str, &str)], auth: HttpAuth) -> ServerConfig {
    let transport = Transport::Http {
        url: url.to_owned(),
        headers: headers
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
        auth,
    };
    let mut config = ServerConfig::new(name.parse().expect("a valid server name"), transport);
    config.startup_timeout = Duration::from_secs(5);
    config.call_timeout = Duration::from_secs(5);
    config
}

fn oauth(client_id: Option<&str>) -> HttpAuth {
    HttpAuth::OAuth {
        client_id: client_id.map(str::to_owned),
        redirect_uri: None,
    }
}

fn open(dir: &TempDir, servers: Vec<ServerConfig>) -> Mcp {
    let config = McpConfig {
        servers,
        catalog_path: dir.path("catalog.json"),
        approvals_path: dir.path("approvals.json"),
        resources_dir: dir.path("resources"),
        credentials_path: dir.credentials(),
        ..McpConfig::default()
    };
    Mcp::open(config, Arc::new(Allow)).expect("the gateway opens")
}

/// Runs the meta-tool called `name`, with its error as text.
async fn run(mcp: &Mcp, name: &str, args: Value) -> Result<String, String> {
    let tool = mcp
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == name)
        .expect("the meta-tool exists");
    let ctx = ToolContext {
        run: RunContext {
            run_id: "run".to_owned(),
            tape: Tape::new("http", Arc::new(InMemoryTapeStore::default())),
            state: Arc::default(),
            step: 1,
        },
        call: ToolCall {
            id: "call".to_owned(),
            name: name.to_owned(),
            arguments: Value::Null,
        },
    };
    tool.call(&ctx, args)
        .await
        .map_err(|error| error.to_string())
}

async fn echo(mcp: &Mcp, server: &str, text: &str) -> Result<String, String> {
    let args = json!({"name": format!("{server}__echo"), "arguments": {"text": text}});
    run(mcp, "mcp_call", args).await
}

/// Logs in to `server` by pasting the address the browser ended at.
async fn log_in(mcp: &Mcp, fake: &Fake, server: &str) -> Authorization {
    let login = mcp.authorize(server).await.expect("the login starts");
    let back = fake.approve(login.url(), &fake.base);
    login
        .complete(back.as_str())
        .await
        .expect("the login completes");
    login
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn stored(dir: &TempDir) -> Value {
    serde_json::from_slice(&fs::read(dir.credentials()).unwrap()).unwrap()
}

/// Marks the stored access token of `server` as issued long ago, so it has expired.
fn expire(dir: &TempDir, fake: &Fake, server: &str) {
    let mut document = stored(dir);
    document["issuers"][&fake.base][server]["tokens"]["token_received_at"] = json!(1);
    fs::write(dir.credentials(), document.to_string()).unwrap();
}

fn bearer(request: &Request) -> Option<&str> {
    request.header("authorization")
}

#[test]
fn the_pkce_digest_matches_rfc_7636() {
    assert_eq!(
        s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
}

#[tokio::test]
async fn headers_reach_the_server_which_is_listed_called_and_closed() {
    let fake = Fake::start(Setup {
        token: Some("static-token"),
        ..Setup::default()
    })
    .await;
    let dir = TempDir::new("headers");
    let headers = [
        ("Authorization", "Bearer static-token"),
        ("X-Trace", "trace-1"),
    ];
    let mcp = open(
        &dir,
        vec![server("home", &fake.url(), &headers, HttpAuth::None)],
    );
    assert!(fake.requests().is_empty(), "opening connects to nothing");
    assert_eq!(mcp.status().servers[0].transport, "http");
    assert_eq!(mcp.status().servers[0].logged_in, None);

    assert_eq!(
        echo(&mcp, "home", "hello over http").await.as_deref(),
        Ok("hello over http")
    );
    let status = &mcp.status().servers[0];
    assert_eq!(status.state, "ready");
    assert_eq!(status.tools, 1);
    assert_eq!(status.protocol.as_deref(), Some("2025-11-25"));

    let posts: Vec<_> = fake
        .mcp_requests()
        .into_iter()
        .filter(|request| request.method == "POST")
        .collect();
    let methods: Vec<_> = posts.iter().map(Request::rpc).collect();
    assert_eq!(
        methods,
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/call"
        ]
    );
    for request in fake.requests() {
        assert_eq!(bearer(&request), Some("Bearer static-token"), "{request:?}");
        assert_eq!(request.header("x-trace"), Some("trace-1"), "{request:?}");
    }
    let initialized = posts
        .iter()
        .position(|request| request.rpc() == "initialize")
        .unwrap();
    for request in &posts[initialized + 1..] {
        assert_eq!(
            request.header("mcp-session-id"),
            Some(SESSION),
            "{request:?}"
        );
    }

    mcp.shutdown().await;
    let deletes: Vec<_> = fake
        .mcp_requests()
        .into_iter()
        .filter(|request| request.method == "DELETE")
        .collect();
    let [delete] = &deletes[..] else {
        panic!("one DELETE, got {deletes:?}");
    };
    assert_eq!(delete.header("mcp-session-id"), Some(SESSION));
    assert_eq!(bearer(delete), Some("Bearer static-token"));
    assert_eq!(mcp.status().servers[0].state, "idle");
}

#[tokio::test]
async fn a_refused_token_asks_the_owner_and_backs_off() {
    let fake = Fake::start(Setup {
        token: Some("right-token"),
        ..Setup::default()
    })
    .await;
    let dir = TempDir::new("refused");
    let headers = [("Authorization", "Bearer wrong-token")];
    let mcp = open(
        &dir,
        vec![server("home", &fake.url(), &headers, HttpAuth::None)],
    );

    let error = echo(&mcp, "home", "hi").await.unwrap_err();
    assert!(
        error.starts_with("MCP server 'home' refused Cortana's credentials ("),
        "{error}"
    );
    assert!(
        error.ends_with(
            "Ask the owner to update the token in the server's headers, or to set auth = \
             \"oauth\" and log in with `cortana mcp-login home`. Do not retry until they have."
        ),
        "{error}"
    );
    assert!(!error.contains("wrong-token"), "{error}");
    let status = mcp.status();
    assert_eq!(status.servers[0].state, "failed");
    assert!(status.servers[0].denied);
    assert!(
        status.render().contains("检查 headers 里的凭据"),
        "{}",
        status.render()
    );

    let seen = fake.requests().len();
    let again = echo(&mcp, "home", "hi").await.unwrap_err();
    assert!(
        again.starts_with("MCP server 'home' refused Cortana's credentials ("),
        "{again}"
    );
    assert_eq!(
        fake.requests().len(),
        seen,
        "the backoff holds the next attempt"
    );
    mcp.shutdown().await;
}

#[tokio::test]
async fn an_oauth_login_registers_cortana_and_stores_private_tokens() {
    let fake = Fake::start(Setup {
        oauth: true,
        registration: true,
        ..Setup::default()
    })
    .await;
    let dir = TempDir::new("login");
    let mcp = open(&dir, vec![server("linear", &fake.url(), &[], oauth(None))]);

    // Without a login nothing is sent, and the model learns how the owner logs in.
    let error = echo(&mcp, "linear", "hi").await.unwrap_err();
    assert_eq!(
        error,
        "MCP server 'linear' needs the owner to log in (no OAuth login is stored). Ask the owner \
         to run `cortana mcp-login linear` on the machine running Cortana, or to send \
         `/mcp login linear` in Telegram. Do not retry until they have."
    );
    assert!(fake.requests().is_empty(), "{:?}", fake.requests());
    assert_eq!(mcp.status().servers[0].logged_in, Some(false));

    let login = mcp.authorize("linear").await.unwrap();
    assert_eq!(login.server(), "linear");
    assert!(login.listens());
    let registrations = fake.to("/register");
    let [registration] = &registrations[..] else {
        panic!("one registration, got {registrations:?}");
    };
    let registration = registration.json();
    assert_eq!(registration["client_name"], "Cortana");
    assert_eq!(registration["token_endpoint_auth_method"], "none");
    let redirect = registration["redirect_uris"][0]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"),
        "{redirect}"
    );
    let link = query(login.url());
    assert_eq!(link["client_id"], REGISTERED);
    assert_eq!(link["redirect_uri"], redirect);

    // An address from another login, or one the server's authorization server did not
    // send, leaves the login open.
    let mut other = Url::parse(&redirect).unwrap();
    other
        .query_pairs_mut()
        .append_pair("code", "code-x")
        .append_pair("state", "another-login");
    let error = login.complete(other.as_str()).await.unwrap_err();
    assert!(error.can_retry());
    assert_eq!(
        error.to_string(),
        "the address belongs to another login; use the newest login link"
    );
    let forged = fake.approve(login.url(), "http://127.0.0.1:1");
    assert!(login.is_callback(&format!("here: {forged}")));
    assert!(!login.is_callback("not an address"));
    let error = login.complete(forged.as_str()).await.unwrap_err();
    assert!(error.can_retry());
    assert_eq!(
        error.to_string(),
        "the address did not come from the server's authorization server"
    );
    assert!(fake.to("/token").is_empty(), "nothing was exchanged");

    // The browser reaches the listener; other paths get a 404 and it keeps listening.
    let back = fake.approve(login.url(), &fake.base);
    let browser = async {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut favicon = back.clone();
        favicon.set_path("/favicon.ico");
        favicon.set_query(None);
        let missing = client.get(favicon).send().await.unwrap().status();
        let response = client.get(back.as_str()).send().await.unwrap();
        (missing, response.status(), response.text().await.unwrap())
    };
    let (result, (missing, status, page)) = tokio::join!(login.callback(), browser);
    result.unwrap();
    assert_eq!(missing, StatusCode::NOT_FOUND);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Cortana is logged in to linear."), "{page}");

    // The code was exchanged with the verifier behind the link's challenge, which never
    // left memory.
    let exchanges = fake.to("/token");
    let [exchange] = &exchanges[..] else {
        panic!("one exchange, got {exchanges:?}");
    };
    let verifier = exchange.form()["code_verifier"].clone();
    assert_eq!(s256(&verifier), link["code_challenge"]);
    assert!(!login.url().contains(&verifier));
    let file = fs::read_to_string(dir.credentials()).unwrap();
    assert!(!file.contains(&verifier));

    assert_eq!(mode(&dir.credentials()), 0o600);
    assert_eq!(mode(dir.credentials().parent().unwrap()), 0o700);
    let document = stored(&dir);
    let entry = &document["issuers"][&fake.base]["linear"];
    assert_eq!(entry["url"], fake.url());
    assert_eq!(entry["client_id"], REGISTERED);
    assert_eq!(
        entry["tokens"]["token_response"]["access_token"],
        "access-1"
    );
    assert_eq!(mcp.status().servers[0].logged_in, Some(true));

    // A used address cannot log in again.
    let replay = login.complete(back.as_str()).await.unwrap_err();
    assert!(!replay.can_retry());
    assert_eq!(
        replay.to_string(),
        "this login has already finished; start a new login"
    );

    // The login reset the failed server, so it connects at once with the new token.
    assert_eq!(echo(&mcp, "linear", "hi").await.as_deref(), Ok("hi"));
    mcp.shutdown().await;
    let sent = fake.mcp_requests();
    assert!(sent.iter().any(|request| request.method == "DELETE"));
    for request in &sent {
        assert_eq!(bearer(request), Some("Bearer access-1"), "{request:?}");
    }
}

#[tokio::test]
async fn without_registration_a_login_needs_a_configured_client_id() {
    let fake = Fake::start(Setup {
        oauth: true,
        ..Setup::default()
    })
    .await;
    let dir = TempDir::new("client-id");
    let mcp = open(
        &dir,
        vec![
            server("linear", &fake.url(), &[], oauth(None)),
            server("notion", &fake.url(), &[], oauth(Some("owner-client"))),
            server("home", &fake.url(), &[], HttpAuth::None),
        ],
    );

    let error = mcp.authorize("linear").await.unwrap_err().to_string();
    assert_eq!(
        error,
        "the authorization server does not support dynamic client registration. Register a \
         client with it and set client_id in the server's configuration."
    );
    let error = mcp.authorize("home").await.unwrap_err().to_string();
    assert_eq!(
        error,
        "MCP server 'home' does not use OAuth. Set auth = \"oauth\" in its configuration to log in."
    );

    let login = mcp.authorize("notion").await.unwrap();
    assert_eq!(query(login.url())["client_id"], "owner-client");
    let back = fake.approve(login.url(), &fake.base);
    // Text around the pasted address is ignored.
    login
        .complete(&format!("the browser ended at {back} just now"))
        .await
        .unwrap();
    assert!(fake.to("/register").is_empty());
    assert_eq!(echo(&mcp, "notion", "hi").await.as_deref(), Ok("hi"));
    mcp.shutdown().await;
}

#[tokio::test]
async fn an_expired_token_is_refreshed_and_a_rejected_refresh_asks_for_a_login() {
    let fake = Fake::start(Setup {
        oauth: true,
        registration: true,
        ..Setup::default()
    })
    .await;
    let dir = TempDir::new("refresh");
    let mcp = open(&dir, vec![server("linear", &fake.url(), &[], oauth(None))]);
    log_in(&mcp, &fake, "linear").await;

    expire(&dir, &fake, "linear");
    assert_eq!(echo(&mcp, "linear", "hi").await.as_deref(), Ok("hi"));
    let refreshes: Vec<_> = fake
        .to("/token")
        .into_iter()
        .filter(|request| request.form()["grant_type"] == "refresh_token")
        .collect();
    let [refresh] = &refreshes[..] else {
        panic!("one refresh, got {refreshes:?}");
    };
    assert_eq!(refresh.form()["refresh_token"], "refresh-1");
    assert_eq!(refresh.form()["client_id"], REGISTERED);
    let document = stored(&dir);
    let tokens = &document["issuers"][&fake.base]["linear"]["tokens"];
    assert_eq!(tokens["token_response"]["access_token"], "access-2");
    assert!(tokens["token_received_at"].as_u64().unwrap() > 1);
    assert_eq!(mode(&dir.credentials()), 0o600);
    let calls = fake.mcp_requests();
    assert!(
        calls
            .iter()
            .all(|request| bearer(request) == Some("Bearer access-2")),
        "{calls:?}"
    );

    // A refresh token the authorization server rejects is dropped, and the model hears that
    // the owner has to log in again.
    mcp.shutdown().await;
    fake.revoke_refresh();
    expire(&dir, &fake, "linear");
    let error = echo(&mcp, "linear", "hi").await.unwrap_err();
    assert!(
        error.starts_with("MCP server 'linear' needs the owner to log in ("),
        "{error}"
    );
    let document = stored(&dir);
    let entry = &document["issuers"][&fake.base]["linear"];
    assert!(entry.get("tokens").is_none(), "{entry}");
    assert_eq!(entry["client_id"], REGISTERED);
    let status = mcp.status();
    assert_eq!(status.servers[0].logged_in, Some(false));
    assert!(
        status
            .render()
            .contains("登录：cortana mcp-login linear 或 /mcp login linear"),
        "{}",
        status.render()
    );
    mcp.shutdown().await;
}

#[tokio::test]
async fn a_running_gateway_uses_a_login_from_another_process() {
    let fake = Fake::start(Setup {
        oauth: true,
        registration: true,
        ..Setup::default()
    })
    .await;
    let dir = TempDir::new("handover");
    let servers = vec![server("linear", &fake.url(), &[], oauth(None))];
    let bot = open(&dir, servers.clone());
    let error = echo(&bot, "linear", "hi").await.unwrap_err();
    assert!(error.contains("`cortana mcp-login linear`"), "{error}");

    // `cortana mcp-login` is its own process with its own gateway on the same files.
    let cli = open(&dir, servers);
    log_in(&cli, &fake, "linear").await;
    cli.shutdown().await;
    assert_eq!(bot.status().servers[0].logged_in, Some(true));

    // The bot connects again once the first failure's 1 s backoff has passed.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(echo(&bot, "linear", "hi").await.as_deref(), Ok("hi"));
    bot.shutdown().await;
}
