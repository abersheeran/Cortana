//! OAuth for HTTP servers: the login that stores tokens, and the authorization manager that
//! sends and refreshes them on each connection.

use std::{error::Error, fmt, sync::Arc, time::Duration};

use reqwest::{Client, Url};
use rmcp::transport::auth::{AuthError, AuthorizationManager, OAuthClientConfig};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{self, Instant},
};

use crate::{
    config::{HttpAuth, Transport},
    connect::ConnectError,
    credentials::{Credentials, Entry},
    http,
    server::Server,
};

/// How long a login link stays valid.
const LOGIN_TTL: Duration = Duration::from_secs(10 * 60);
/// The client name Cortana registers dynamically.
const CLIENT_NAME: &str = "Cortana";
/// Path of the callback Cortana listens on when no `redirect_uri` is configured.
const CALLBACK_PATH: &str = "/callback";
/// How long the browser has to send its request to the callback listener.
const CALLBACK_READ: Duration = Duration::from_secs(10);
/// Largest request head the callback listener reads.
const CALLBACK_HEAD: usize = 16 * 1024;

/// The authorization manager for one connection to an OAuth server, holding the stored login.
///
/// Fails as denied, without a request, when there is no login to use: no stored tokens, a
/// login with another `client_id`, or an authorization server whose issuer changed.
pub(crate) async fn connect(
    server: &str,
    url: &str,
    client_id: Option<&str>,
    credentials: &Credentials,
) -> Result<AuthorizationManager, ConnectError> {
    let stored = credentials
        .find(server, url)
        .map_err(|error| ConnectError::new(format!("cannot read the MCP credentials: {error}")))?;
    let Some((issuer, entry)) = stored.filter(|(_, entry)| entry.tokens.is_some()) else {
        return Err(ConnectError::denied("no OAuth login is stored"));
    };
    if client_id.is_some_and(|client_id| client_id != entry.client_id) {
        return Err(ConnectError::denied(
            "the stored OAuth login used another client_id",
        ));
    }
    let endpoint = http::endpoint(url).map_err(ConnectError::new)?;
    let client = http::client(&endpoint)
        .map_err(|error| ConnectError::new(format!("cannot build the HTTP client: {error}")))?;
    let mut manager = manager(&endpoint, &client)
        .await
        .map_err(|error| ConnectError::new(format!("cannot prepare OAuth: {error}")))?;
    let discovered = discover(&mut manager).await.map_err(ConnectError::new)?;
    if discovered != issuer {
        return Err(ConnectError::denied(
            "the authorization server changed since the OAuth login",
        ));
    }
    let mut config = OAuthClientConfig::new(entry.client_id.clone(), url);
    if let Some(secret) = &entry.client_secret {
        config = config.with_client_secret(secret.clone());
    }
    manager
        .configure_client(config)
        .map_err(|error| ConnectError::new(format!("cannot configure OAuth: {error}")))?;
    let client = Entry {
        tokens: None,
        ..entry
    };
    manager.set_credential_store(credentials.store(issuer, server.to_owned(), client));
    Ok(manager)
}

/// Starts a login to `server`: discovers its authorization server, registers a client when
/// none is configured, and prepares the link with a fresh PKCE challenge.
pub(crate) async fn authorize(
    server: Arc<Server>,
    credentials: &Credentials,
) -> Result<Authorization, String> {
    let name = server.config.name.to_string();
    let Transport::Http { url, auth, .. } = &server.config.transport else {
        return Err(format!(
            "MCP server '{name}' is a stdio server, which needs no login"
        ));
    };
    let HttpAuth::OAuth {
        client_id,
        redirect_uri,
    } = auth
    else {
        return Err(format!(
            "MCP server '{name}' does not use OAuth. Set auth = \"oauth\" in its configuration to log in."
        ));
    };
    let endpoint = http::endpoint(url)?;
    let client = http::client(&endpoint)
        .map_err(|error| format!("cannot build the HTTP client: {error}"))?;
    let (redirect, listener) = callback_address(redirect_uri.as_deref()).await?;
    let mut manager = manager(&endpoint, &client)
        .await
        .map_err(|error| format!("cannot prepare OAuth: {error}"))?;
    let issuer = discover(&mut manager).await?;
    let scopes = manager.select_initial_scopes(&[]).await;
    let scopes = scopes.iter().map(String::as_str).collect::<Vec<_>>();
    let (client_id, client_secret) = match client_id {
        Some(client_id) => {
            manager
                .configure_client(OAuthClientConfig::new(client_id.clone(), redirect.as_str()))
                .map_err(|error| format!("cannot configure OAuth: {error}"))?;
            (client_id.clone(), None)
        }
        None => {
            let registered = manager
                .register_client(CLIENT_NAME, redirect.as_str(), &scopes)
                .await
                .map_err(|error| match error {
                    AuthError::RegistrationFailed(reason) if reason.contains("not supported") => {
                        "the authorization server does not support dynamic client registration. \
                         Register a client with it and set client_id in the server's configuration."
                            .to_owned()
                    }
                    error => {
                        format!("cannot register Cortana with the authorization server: {error}")
                    }
                })?;
            (registered.client_id, registered.client_secret)
        }
    };
    let entry = Entry {
        url: url.clone(),
        client_id,
        client_secret,
        tokens: None,
    };
    manager.set_credential_store(credentials.store(issuer, name, entry));
    let link = manager
        .get_authorization_url(&scopes)
        .await
        .map_err(|error| format!("cannot create the login link: {error}"))?;
    let state = Url::parse(&link)
        .ok()
        .and_then(|link| param(&link, "state"))
        .ok_or("the login link has no state")?;
    Ok(Authorization {
        server,
        manager,
        link,
        state,
        redirect,
        listener,
        expires_at: Instant::now() + LOGIN_TTL,
    })
}

/// The OAuth manager for `endpoint`. Metadata on a private address is allowed, since the
/// owner chose the server. A loopback server is reached through `client`, which skips the
/// proxy variables as every request to it does.
async fn manager(endpoint: &Url, client: &Client) -> Result<AuthorizationManager, AuthError> {
    let mut manager =
        AuthorizationManager::new_allowing_private_addresses(endpoint.as_str()).await?;
    if http::is_loopback(endpoint) {
        manager.with_client(client.clone())?;
    }
    Ok(manager)
}

/// Discovers the authorization server and keeps its metadata. Returns its issuer, which keys
/// the stored login.
async fn discover(manager: &mut AuthorizationManager) -> Result<String, String> {
    let resolution = manager
        .resolve_metadata()
        .await
        .map_err(|error| format!("OAuth discovery failed: {error}"))?;
    if !resolution.source.is_discovered() {
        return Err("the server publishes no OAuth metadata, so it does not support OAuth".into());
    }
    let issuer = resolution
        .metadata
        .issuer
        .clone()
        .ok_or("the authorization server's metadata names no issuer")?;
    manager.set_metadata(resolution.metadata);
    Ok(issuer)
}

/// Where the authorization server sends the browser, and the listener that receives it.
///
/// Without `redirect_uri`, listens on a random loopback port. A configured loopback
/// `http` address with a port is listened on when it is free; any other address is only
/// completed by pasting.
async fn callback_address(
    redirect_uri: Option<&str>,
) -> Result<(Url, Option<TcpListener>), String> {
    let Some(redirect_uri) = redirect_uri else {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|error| format!("cannot listen for the login callback: {error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("cannot listen for the login callback: {error}"))?
            .port();
        let redirect = Url::parse(&format!("http://127.0.0.1:{port}{CALLBACK_PATH}"))
            .map_err(|error| error.to_string())?;
        return Ok((redirect, Some(listener)));
    };
    let redirect = Url::parse(redirect_uri)
        .map_err(|error| format!("redirect_uri: not a valid URL ({error})"))?;
    let listener = match (redirect.scheme(), redirect.port()) {
        ("http", Some(port)) if http::is_loopback(&redirect) => {
            let host = match redirect.host_str() {
                Some(host) if host.eq_ignore_ascii_case("localhost") => "127.0.0.1",
                Some(host) => host.trim_start_matches('[').trim_end_matches(']'),
                None => "127.0.0.1",
            };
            match TcpListener::bind((host, port)).await {
                Ok(listener) => Some(listener),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        port,
                        "cannot listen on the configured redirect_uri; the login needs a pasted address"
                    );
                    None
                }
            }
        }
        _ => None,
    };
    Ok((redirect, listener))
}

/// An OAuth login in progress for one HTTP server, from [`Mcp::authorize`](crate::Mcp::authorize).
///
/// The owner opens [`Authorization::url`] in a browser. The login then completes when the
/// browser reaches [`Authorization::callback`]'s listener, or when the owner pastes the
/// address the browser ended at into [`Authorization::complete`]. Both validate `state` and
/// any `iss`, exchange the code with the PKCE verifier, which never leaves memory, and store
/// the tokens. The link is valid for 10 minutes.
pub struct Authorization {
    server: Arc<Server>,
    manager: AuthorizationManager,
    link: String,
    state: String,
    redirect: Url,
    listener: Option<TcpListener>,
    expires_at: Instant,
}

impl fmt::Debug for Authorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Authorization")
            .field("server", &self.server.config.name)
            .field("listening", &self.listener.is_some())
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl Authorization {
    /// The server being logged in to.
    pub fn server(&self) -> &str {
        self.server.config.name.as_ref()
    }

    /// The link the owner opens to log in.
    pub fn url(&self) -> &str {
        &self.link
    }

    /// When the link stops working.
    pub fn expires_at(&self) -> Instant {
        self.expires_at
    }

    /// Whether [`Authorization::callback`] listens for the browser. Otherwise only pasting
    /// the address completes the login.
    pub fn listens(&self) -> bool {
        self.listener.is_some()
    }

    /// Whether `text` holds an address with a `state` parameter, so it is meant for
    /// [`Authorization::complete`] rather than for the model.
    pub fn is_callback(&self, text: &str) -> bool {
        find_address(text, self.redirect.scheme()).is_some_and(|url| param(&url, "state").is_some())
    }

    /// Waits for the browser to reach the callback listener, completes the login with the
    /// address it requested, and shows the result on the page. Other paths get a 404.
    ///
    /// Never resolves without a listener. After an error that
    /// [`LoginError::can_retry`], calling again keeps listening.
    pub async fn callback(&self) -> Result<(), LoginError> {
        let Some(listener) = &self.listener else {
            return std::future::pending().await;
        };
        loop {
            let mut stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(error) => {
                    tracing::debug!(%error, "cannot accept a login callback");
                    time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let Some(target) = request_target(&mut stream).await else {
                respond(&mut stream, "400 Bad Request", "Bad request.").await;
                continue;
            };
            let address = self
                .redirect
                .join(&target)
                .ok()
                .filter(|address| address.path() == self.redirect.path());
            let Some(address) = address else {
                respond(&mut stream, "404 Not Found", "Not found.").await;
                continue;
            };
            let result = self.complete(address.as_str()).await;
            match &result {
                Ok(()) => {
                    let page = format!(
                        "Cortana is logged in to {}. You can close this page.",
                        self.server()
                    );
                    respond(&mut stream, "200 OK", &page).await;
                }
                Err(error) => {
                    let page = format!("Cortana could not log in: {error}.");
                    respond(&mut stream, "400 Bad Request", &page).await;
                }
            }
            return result;
        }
    }

    /// Completes the login with the address the browser ended at, as pasted by the owner.
    /// Text around the address is ignored. On success the server connects again on next use.
    pub async fn complete(&self, redirect_url: &str) -> Result<(), LoginError> {
        if Instant::now() >= self.expires_at {
            return Err(LoginError::stop(
                "the login link expired; start a new login",
            ));
        }
        let Some(address) = find_address(redirect_url, self.redirect.scheme()) else {
            return Err(LoginError::retry(
                "this is not the address from the browser; paste the whole address from its address bar",
            ));
        };
        let Some(state) = param(&address, "state") else {
            return Err(LoginError::retry(
                "the address has no state parameter; paste the whole address from the browser's address bar",
            ));
        };
        if state != self.state {
            return Err(LoginError::retry(
                "the address belongs to another login; use the newest login link",
            ));
        }
        if let Some(error) = param(&address, "error") {
            let mut message = format!(
                "the authorization server refused the login: {}",
                one_line(&error)
            );
            if let Some(description) = param(&address, "error_description") {
                message.push_str(&format!(" ({})", one_line(&description)));
            }
            return Err(LoginError::stop(message));
        }
        let Some(code) = param(&address, "code") else {
            return Err(LoginError::retry(
                "the address has no authorization code; paste the whole address from the browser's address bar",
            ));
        };
        let issuer = param(&address, "iss");
        match self
            .manager
            .exchange_code_for_token_with_issuer(&code, &state, issuer.as_deref())
            .await
        {
            Ok(_) => {
                tracing::info!(server = %self.server(), "logged in to MCP server");
                self.server.reset().await;
                Ok(())
            }
            Err(
                AuthError::AuthorizationServerMismatch { .. }
                | AuthError::AuthorizationServerMissingIssuer { .. },
            ) => Err(LoginError::retry(
                "the address did not come from the server's authorization server",
            )),
            Err(AuthError::InternalError(reason)) if reason.contains("state not found") => Err(
                LoginError::stop("this login has already finished; start a new login"),
            ),
            Err(error) => Err(LoginError::stop(format!(
                "the token exchange failed: {error}"
            ))),
        }
    }
}

/// Why a login step failed. The message never quotes the address, the code, or a token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginError {
    message: String,
    retry: bool,
}

impl LoginError {
    fn retry(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry: true,
        }
    }

    fn stop(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry: false,
        }
    }

    /// Whether the same login can still complete, for example with the right address. When
    /// false, the owner has to start a new login.
    pub fn can_retry(&self) -> bool {
        self.retry
    }
}

impl fmt::Display for LoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for LoginError {}

/// The first URL in `text` with the redirect's `scheme` and a query. It may follow other
/// text without a space, as in `地址：https://…`, and ends at the first character that is not
/// printable ASCII, since address bars copy addresses percent-encoded.
fn find_address(text: &str, scheme: &str) -> Option<Url> {
    let prefix = format!("{scheme}:");
    let mut rest = text;
    while let Some(start) = rest.find(&prefix) {
        let candidate = &rest[start..];
        let end = candidate
            .find(|c: char| !c.is_ascii_graphic())
            .unwrap_or(candidate.len());
        if let Ok(url) = Url::parse(&candidate[..end])
            && url.query().is_some()
        {
            return Some(url);
        }
        rest = &candidate[prefix.len()..];
    }
    None
}

/// The first value of query parameter `name`.
fn param(url: &Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The target of a `GET` request, read within [`CALLBACK_READ`]. `None` for anything else.
async fn request_target(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let read = async {
        let mut chunk = [0; 1024];
        while !head.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 || head.len() + read > CALLBACK_HEAD {
                return None;
            }
            head.extend_from_slice(&chunk[..read]);
        }
        Some(())
    };
    time::timeout(CALLBACK_READ, read).await.ok()??;
    let line = head.split(|byte| *byte == b'\n').next()?;
    let mut parts = std::str::from_utf8(line).ok()?.split_whitespace();
    let (method, target) = (parts.next()?, parts.next()?);
    (method == "GET" && target.starts_with('/')).then(|| target.to_owned())
}

/// Answers with a small page and closes the connection.
async fn respond(stream: &mut TcpStream, status: &str, text: &str) {
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Cortana</title><p>{}</p>",
        escape(text)
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
#[path = "auth_tests.rs"]
mod tests;
