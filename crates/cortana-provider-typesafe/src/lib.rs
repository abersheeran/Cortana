//! Choice classification with the TypeSafe System One API.
#![warn(missing_docs)]

mod http;

use std::{collections::BTreeMap, time::Duration};

use async_trait::async_trait;
use cortana_core::{
    AssistantMessage, BoxError, Delta, LlmRequest, LlmResponse, Message, Model, ModelError, Usage,
};
use reqwest::{Client, Response, Url, header};
use serde::Deserialize;
use serde_json::{Value, json};

/// Connection and choice settings for a TypeSafe System One endpoint.
pub struct TypeSafeConfig {
    /// API root or full System One endpoint URL.
    ///
    /// The client uses the standard proxy environment variables. Loopback
    /// endpoints (`localhost`, `127.0.0.0/8`, and `::1`) connect directly.
    pub base_url: String,
    /// Optional bearer credential.
    pub api_key: Option<String>,
    /// Model name sent to the endpoint.
    pub model: String,
    /// Choice descriptions keyed by option name.
    pub criteria: BTreeMap<String, String>,
    /// Additional attempts allowed after a transient error.
    pub max_retries: usize,
    /// Backoff before the first retry.
    pub retry_base_delay: Duration,
    /// Maximum backoff, including any Retry-After hint.
    pub retry_max_delay: Duration,
    /// Connection establishment timeout.
    pub connect_timeout: Duration,
    /// Timeout between successive reads from the endpoint.
    pub read_timeout: Duration,
}

impl Default for TypeSafeConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.typesafe.ai/v1".into(),
            api_key: None,
            model: "jev-latest".into(),
            criteria: BTreeMap::from([
                (
                    "continue".into(),
                    "The new message continues or follows up on the current topic.".into(),
                ),
                (
                    "new".into(),
                    "The new message starts a new, unrelated topic.".into(),
                ),
            ]),
            max_retries: 5,
            retry_base_delay: Duration::from_secs(1),
            retry_max_delay: Duration::from_secs(60),
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(60),
        }
    }
}

/// Reusable HTTP client implementing Cortana's [`Model`] trait for choice questions.
pub struct TypeSafeModel {
    endpoint: Url,
    authorization: Option<header::HeaderValue>,
    model: String,
    criteria: BTreeMap<String, String>,
    max_retries: usize,
    retry_base_delay: Duration,
    retry_max_delay: Duration,
    client: Client,
}

impl TypeSafeModel {
    /// Validate an explicit configuration and build a model client.
    pub fn new(config: TypeSafeConfig) -> Result<Self, BoxError> {
        if config.model.trim().is_empty() {
            return Err("TypeSafe model must be set".into());
        }
        if config.criteria.is_empty() || config.criteria.len() > 255 {
            return Err("TypeSafe criteria must contain 1 to 255 choices".into());
        }
        if config
            .criteria
            .iter()
            .any(|(name, description)| name.trim().is_empty() || description.trim().is_empty())
        {
            return Err("TypeSafe criteria must have nonempty names and descriptions".into());
        }

        let mut endpoint = Url::parse(&config.base_url).map_err(|_| "invalid TypeSafe base URL")?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || !endpoint.has_host()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err("TypeSafe base URL must be an HTTP(S) URL without credentials, a query, or a fragment".into());
        }
        let trimmed = endpoint.path().trim_end_matches('/');
        let path = if trimmed.is_empty() {
            "/v1/systemone".to_owned()
        } else if trimmed.ends_with("/systemone") {
            trimmed.to_owned()
        } else {
            format!("{trimmed}/systemone")
        };
        endpoint.set_path(&path);

        let authorization = if let Some(key) = config.api_key {
            let mut value = header::HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| "invalid TypeSafe API key")?;
            value.set_sensitive(true);
            Some(value)
        } else {
            None
        };
        let mut builder = Client::builder()
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never());
        if is_loopback(&endpoint) {
            builder = builder.no_proxy();
        }
        let client = builder.build().map_err(reqwest::Error::without_url)?;
        Ok(Self {
            endpoint,
            authorization,
            model: config.model,
            criteria: config.criteria,
            max_retries: config.max_retries,
            retry_base_delay: config.retry_base_delay,
            retry_max_delay: config.retry_max_delay,
            client,
        })
    }

    fn body(&self, request: &LlmRequest) -> Result<Value, ModelError> {
        if !request.tools.is_empty() {
            return Err(ModelError::new(
                "TypeSafe System One does not support tool calls",
                false,
            ));
        }
        let state = match request.messages.as_slice() {
            [Message::User(text)] => text.clone(),
            messages => messages
                .iter()
                .map(|message| match message {
                    Message::System(text) => format!("System: {text}"),
                    Message::User(text) => format!("User: {text}"),
                    Message::Assistant(message) => format!("Assistant: {}", message.content),
                    Message::Tool(result) => format!("Tool {}: {}", result.name, result.content),
                })
                .collect::<Vec<_>>()
                .join("\n"),
        };
        if state.trim().is_empty() {
            return Err(ModelError::new("TypeSafe state must be nonempty", false));
        }
        let mut decision = json!({"type": "choice", "criteria": self.criteria});
        if !request.system.trim().is_empty() {
            decision["instructions"] = json!(request.system);
        }
        Ok(json!({
            "model": self.model,
            "state": state,
            "questions": {"decision": decision},
        }))
    }

    async fn finish(
        &self,
        response: Response,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, ModelError> {
        // Reqwest labels body collection failures as decode errors. Read the wire
        // body first so only transport failures get retried, never JSON decoding.
        let bytes = response
            .bytes()
            .await
            .map_err(|error| http::transport_error("TypeSafe response interrupted", error, true))?;
        let response: SystemOneResponse = serde_json::from_slice(&bytes).map_err(|_| {
            ModelError::new(
                "TypeSafe response contained invalid classification JSON",
                false,
            )
        })?;
        let Decision::Choice {
            choice,
            confidence,
            probabilities,
        } = response.answers.decision
        else {
            return Err(ModelError::new(
                "TypeSafe response answers.decision.type must be \"choice\"",
                false,
            ));
        };
        if !self.criteria.contains_key(&choice) {
            return Err(ModelError::new(
                "TypeSafe response answers.decision.choice is outside the configured criteria",
                false,
            ));
        }
        if !choice.is_empty() {
            on_delta(Delta::Text(choice.clone()));
        }
        Ok(LlmResponse {
            message: AssistantMessage {
                content: choice,
                provider_data: Some(json!({
                    "model": response.model,
                    "confidence": confidence,
                    "probabilities": probabilities,
                })),
                ..Default::default()
            },
            usage: response.usage,
        })
    }
}

#[async_trait]
impl Model for TypeSafeModel {
    async fn complete(
        &self,
        request: &LlmRequest,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let body = self.body(request)?;
        for attempt in 0..=self.max_retries {
            let mut request = self
                .client
                .post(self.endpoint.clone())
                .json(&body)
                .header(header::ACCEPT, "application/json");
            if let Some(auth) = &self.authorization {
                request = request.header(header::AUTHORIZATION, auth.clone());
            }
            let (status, retry_after) = match request.send().await {
                Ok(response) => {
                    let retry_after = http::retry_after(&response);
                    let status = response.status().as_u16();
                    if response.status().is_success() {
                        match self.finish(response, on_delta).await {
                            Ok(completion) => return Ok(completion),
                            Err(error) if error.is_retryable() && attempt < self.max_retries => {
                                (error.status(), retry_after)
                            }
                            Err(error) => return Err(error.into()),
                        }
                    } else if http::retryable_status(status) && attempt < self.max_retries {
                        (Some(status), retry_after)
                    } else {
                        let secret = http::secret(self.authorization.as_ref());
                        return Err(http::status_error("TypeSafe", response, secret)
                            .await
                            .into());
                    }
                }
                Err(error) => {
                    let error = http::request_error("TypeSafe request failed", error);
                    if !error.is_retryable() || attempt == self.max_retries {
                        return Err(error.into());
                    }
                    (error.status(), None)
                }
            };
            http::wait_to_retry(
                attempt,
                self.max_retries,
                self.retry_base_delay,
                self.retry_max_delay,
                status,
                retry_after,
            )
            .await;
        }
        unreachable!("the final attempt returns a response or error")
    }
}

fn is_loopback(url: &Url) -> bool {
    if let Some(domain) = url.domain() {
        return domain.eq_ignore_ascii_case("localhost");
    }
    // For IP literals, socket_addrs uses the parsed address without DNS.
    url.socket_addrs(|| None)
        .is_ok_and(|addresses| addresses.iter().any(|address| address.ip().is_loopback()))
}

#[derive(Deserialize)]
struct SystemOneResponse {
    model: String,
    answers: Answers,
    usage: Usage,
}

#[derive(Deserialize)]
struct Answers {
    decision: Decision,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Decision {
    Choice {
        choice: String,
        confidence: f64,
        probabilities: BTreeMap<String, f64>,
    },
    #[serde(other)]
    Other,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_only_loopback_endpoint_hosts() {
        for (host, expected) in [
            ("127.0.0.1", true),
            ("127.1.2.3", true),
            ("[::1]", true),
            ("localhost", true),
            ("LOCALHOST", true),
            ("example.com", false),
            ("10.0.0.1", false),
            ("localhost.example.com", false),
        ] {
            let url = Url::parse(&format!("http://{host}/v1")).unwrap();
            assert_eq!(is_loopback(&url), expected, "{host}");
        }
    }

    #[test]
    fn normalizes_system_one_endpoint_paths() {
        for (base, path) in [
            ("http://localhost:8000", "/v1/systemone"),
            ("http://localhost:8000///", "/v1/systemone"),
            ("https://api.typesafe.ai/v1/", "/v1/systemone"),
            ("https://api.typesafe.ai/v1/systemone///", "/v1/systemone"),
            ("http://localhost/proxy/jev", "/proxy/jev/systemone"),
        ] {
            let model = TypeSafeModel::new(TypeSafeConfig {
                base_url: base.into(),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(model.endpoint.path(), path);
        }
    }

    #[test]
    fn rejects_invalid_models_and_criteria() {
        assert!(
            TypeSafeModel::new(TypeSafeConfig {
                model: " \n".into(),
                ..Default::default()
            })
            .is_err()
        );
        for criteria in [
            BTreeMap::new(),
            BTreeMap::from([(" ".into(), "Description".into())]),
            BTreeMap::from([("option".into(), " \t".into())]),
            (0..256)
                .map(|index| (index.to_string(), "Description".into()))
                .collect(),
        ] {
            assert!(
                TypeSafeModel::new(TypeSafeConfig {
                    criteria,
                    ..Default::default()
                })
                .is_err()
            );
        }
    }

    #[test]
    fn rejects_invalid_endpoints_and_credentials() {
        for base_url in [
            "http://",
            "ftp://localhost",
            "https://owner:secret@localhost",
            "https://localhost/v1?secret",
            "https://localhost/v1#secret",
        ] {
            let error = TypeSafeModel::new(TypeSafeConfig {
                base_url: base_url.into(),
                ..Default::default()
            })
            .err()
            .unwrap()
            .to_string();
            assert!(error.contains("TypeSafe base URL"), "{error}");
            assert!(!error.contains("secret"), "{error}");
        }
        let error = TypeSafeModel::new(TypeSafeConfig {
            api_key: Some("secret\nkey".into()),
            ..Default::default()
        })
        .err()
        .unwrap();
        assert_eq!(error.to_string(), "invalid TypeSafe API key");
    }
}
