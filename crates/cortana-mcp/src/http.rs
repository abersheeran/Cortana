//! One Streamable HTTP MCP server, reached with a client Cortana builds itself.

use std::{collections::BTreeMap, collections::HashMap, sync::Mutex, time::Duration};

use reqwest::{
    Client, Url,
    header::{AUTHORIZATION, HeaderName, HeaderValue},
};
use rmcp::{
    Peer,
    service::{ClientCacheConfig, ClientServiceExt, RoleClient, RunningService},
    transport::{
        StreamableHttpClientTransport, auth::AuthClient,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};

use crate::{
    auth,
    config::{HttpAuth, ServerConfig, Transport},
    connect::{self, ConnectError, Watcher},
    credentials::Credentials,
    stdio::lifecycle,
};

/// How long establishing a TCP or TLS connection may take. Reads have no limit of their own,
/// since an SSE stream can stay quiet for long; `call_timeout` bounds each request.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Headers rmcp sets itself. A configured one would conflict with the session.
const RESERVED: [&str; 3] = ["accept", "mcp-session-id", "last-event-id"];

/// An MCP session over Streamable HTTP.
pub(crate) struct HttpConnection {
    peer: Peer<RoleClient>,
    service: Mutex<Option<RunningService<RoleClient, Watcher>>>,
}

impl HttpConnection {
    /// Completes the MCP handshake with the server at its configured URL, with `watcher`
    /// handling what the server sends.
    ///
    /// An OAuth server with no stored login fails at once as denied, without a request.
    pub(crate) async fn start(
        server: &ServerConfig,
        credentials: &Credentials,
        watcher: Watcher,
    ) -> Result<Self, ConnectError> {
        let Transport::Http { url, headers, auth } = &server.transport else {
            return Err(ConnectError::new("not an HTTP transport"));
        };
        let endpoint = endpoint(url).map_err(ConnectError::new)?;
        let client = client(&endpoint)
            .map_err(|error| ConnectError::new(format!("cannot build the HTTP client: {error}")))?;
        let config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
            .custom_headers(header_map(headers).map_err(ConnectError::new)?);
        let service = match auth {
            HttpAuth::None => {
                let transport = StreamableHttpClientTransport::with_client(client, config);
                watcher.serve_with_lifecycle(transport, lifecycle()).await
            }
            HttpAuth::OAuth { client_id, .. } => {
                let manager =
                    auth::connect(server.name.as_ref(), url, client_id.as_deref(), credentials)
                        .await?;
                let transport = StreamableHttpClientTransport::with_client(
                    AuthClient::new(client, manager),
                    config,
                );
                watcher.serve_with_lifecycle(transport, lifecycle()).await
            }
        };
        let service = service.map_err(|error| ConnectError {
            message: format!("MCP handshake failed: {error}"),
            stderr: String::new(),
            denied: connect::is_denied(&error),
        })?;
        // Otherwise rmcp answers a failed list or read with a stale cached response.
        service
            .set_response_cache_config(ClientCacheConfig::disabled())
            .await;
        Ok(Self {
            peer: service.peer().clone(),
            service: Mutex::new(Some(service)),
        })
    }

    /// The client side of the session.
    pub(crate) fn peer(&self) -> &Peer<RoleClient> {
        &self.peer
    }

    /// Closes the session, which ends it on the server with a DELETE, waiting up to `grace`.
    pub(crate) async fn terminate(&self, grace: Duration) {
        let service = self.service.lock().unwrap().take();
        if let Some(mut service) = service {
            let _ = service.close_with_timeout(grace).await;
        }
    }
}

/// The endpoint URL, which must be `http` or `https`.
pub(crate) fn endpoint(url: &str) -> Result<Url, String> {
    let parsed = Url::parse(url).map_err(|error| format!("url: not a valid URL ({error})"))?;
    match parsed.scheme() {
        "http" | "https" => Ok(parsed),
        scheme => Err(format!("url: must be http or https, not {scheme}")),
    }
}

/// The client for one server: proxies from the standard environment variables, except that a
/// loopback endpoint connects directly; no redirects, since they could carry the headers to
/// another host; and no automatic retries, since a request may have run.
pub(crate) fn client(endpoint: &Url) -> reqwest::Result<Client> {
    let mut builder = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never());
    if is_loopback(endpoint) {
        builder = builder.no_proxy();
    }
    builder.build()
}

/// Whether `url` names `localhost` or a loopback address.
pub(crate) fn is_loopback(url: &Url) -> bool {
    if let Some(domain) = url.domain() {
        return domain.eq_ignore_ascii_case("localhost");
    }
    url.socket_addrs(|| None)
        .is_ok_and(|addresses| addresses.iter().any(|address| address.ip().is_loopback()))
}

/// The configured headers as sent, values marked sensitive so they never appear in debug
/// output. Errors name the header but never quote its value.
pub(crate) fn header_map(
    headers: &BTreeMap<String, String>,
) -> Result<HashMap<HeaderName, HeaderValue>, String> {
    headers
        .iter()
        .map(|(name, value)| {
            let header = HeaderName::try_from(name.as_str())
                .map_err(|_| format!("headers: {name:?} is not a valid header name"))?;
            if RESERVED.contains(&header.as_str()) {
                return Err(format!(
                    "headers.{name}: is set by the MCP transport and cannot be configured"
                ));
            }
            let mut value = HeaderValue::try_from(value.as_str())
                .map_err(|_| format!("headers.{name}: is not a valid header value"))?;
            value.set_sensitive(true);
            Ok((header, value))
        })
        .collect()
}

/// Whether the headers set `Authorization`, which would conflict with OAuth's own.
pub(crate) fn sets_authorization(headers: &BTreeMap<String, String>) -> bool {
    headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case(AUTHORIZATION.as_str()))
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
