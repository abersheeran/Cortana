//! Private MCP continuation for an in-flight hidden page. Hold the original
//! connection, tab ownership and site reservation until the final receipt.
//! A decision always travels on a list call, never a replay of the action.
use super::*;
use cortana_core::RunContext;
use reqwest::Url;
use serde::Deserialize;
use serde_json::json;

pub(crate) struct Review {
    pub owner: Arc<dyn crate::Owner>,
    pub run: RunContext,
    pub cancelled: tokio::sync::oneshot::Receiver<()>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Challenge {
    token: String,
    tab: String,
    page: String,
    method: String,
    #[serde(rename = "resourceType")]
    resource_type: Option<String>,
    destinations: Vec<String>,
}

fn origin(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    matches!(url.scheme(), "https" | "http").then(|| url.origin().ascii_serialization())
}

impl Challenge {
    fn selected(&self) -> bool {
        matches!(
            self.method.as_str(),
            "SELECTED_READ" | "SELECTED_CONTROL" | "SELECTED_LIVE"
        )
    }

    fn live_action(&self) -> bool {
        matches!(self.method.as_str(), "LIVE_CLICK" | "LIVE_TYPE")
    }

    fn existing(&self) -> bool {
        self.selected() || matches!(self.method.as_str(), "EXISTING_READ" | "EXISTING_CONTROL")
    }

    fn script(&self) -> bool {
        self.method == "READ" && self.resource_type.as_deref() == Some("Script")
    }

    fn valid(&self, page: Option<&str>, tab: Option<&str>) -> bool {
        if page != Some(self.page.as_str())
            || origin(&self.page).as_deref() != Some(&self.page)
            || (self.method != "READ" && self.resource_type.is_some())
            || tab.is_some_and(|id| self.tab != id)
            || self.tab.is_empty()
            || self.token.len() != 36
            || !self
                .token
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-')
            || self.destinations.is_empty()
            || self.destinations.len() > 8
            || (!self.live_action()
                && self.destinations.iter().map(String::len).sum::<usize>() > 1100)
        {
            return false;
        }
        match self.method.as_str() {
            _ if self.existing() => {
                self.destinations.len() == 1 && self.destinations[0] == self.page
            }
            _ if self.live_action() => {
                let field = |value: &str, limit| {
                    !value.trim().is_empty()
                        && value.chars().count() <= limit
                        && !value.chars().any(char::is_control)
                        && !value.contains("://")
                };
                tab.is_some()
                    && matches!(self.destinations.as_slice(), [site, label, context]
                        if site == &self.page && field(label, 120) && field(context, 200))
            }
            "READ" => {
                matches!(
                    self.resource_type.as_deref(),
                    None | Some("Script" | "Stylesheet" | "Image" | "Font" | "api")
                ) && self
                    .destinations
                    .iter()
                    .all(|dest| dest != &self.page && origin(dest).as_ref() == Some(dest))
            }
            "POST" | "PUT" | "PATCH" | "DELETE" if self.destinations.len() == 1 => {
                let dest = &self.destinations[0];
                origin(dest)
                    .and_then(|host| dest.strip_prefix(&host))
                    .is_some_and(|path| {
                        path.starts_with('/')
                            && path
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"/._~-".contains(&b))
                    })
            }
            _ => false,
        }
    }
}

// Only the caller's original target and ref can request a live action.
// In particular, a page or tool argument cannot supply the approval method.
fn live_request(name: &str, args: &Map<String, Value>) -> Option<&'static str> {
    tabs::target_tab_id(name, args)?;
    let digits = args.get("ref")?.as_str()?.strip_prefix('e')?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    match name {
        "browser_click" if args.len() == 2 => Some("LIVE_CLICK"),
        "browser_type" if args.len() == 3 && args.get("text")?.is_string() => Some("LIVE_TYPE"),
        _ => None,
    }
}

// An extension handoff is valid only as the first challenge of a new
// Chrome task handle. It never belongs to a prior page or an arbitrary URL.
pub(crate) fn existing_request(name: &str, args: &Map<String, Value>) -> bool {
    name == tabs::BROWSER_TABS
        && args.keys().all(|key| {
            matches!(
                key.as_str(),
                "action" | "existing" | "profile" | "url" | "background"
            )
        })
        && args.get("background").is_none_or(|flag| flag == true)
        && args.get("action").and_then(Value::as_str) == Some("new")
        && args.get("profile").and_then(Value::as_str) == Some("chrome")
        && args.get("existing").and_then(Value::as_bool) == Some(true)
        && args.get("url").and_then(Value::as_str).is_some_and(|url| {
            origin(url)
                .is_some_and(|site| url == site || url.strip_suffix('/') == Some(site.as_str()))
        })
}

// Dropping an invocation while its card is open must release that particular
// hidden target, even if there are other calls on the same stdio server.
struct Pending(Option<(Arc<dyn Connection>, Value)>);

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some((conn, answer)) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                let list = Map::from_iter([("action".into(), Value::from("list"))]);
                let _ = time::timeout(
                    tabs::CLEANUP_TIMEOUT,
                    conn.network_call(tabs::BROWSER_TABS, list, answer),
                )
                .await;
            });
        }
    }
}

// The opaque key groups tabs opened by one run. It is never a tab
// capability. Do not send the tape, the owner's prompt or a URL as a label.
fn start_metadata(
    name: &str,
    args: &Map<String, Value>,
    run_id: &str,
    label: impl FnOnce() -> Option<String>,
) -> Value {
    // Older backends reject additional challenge fields. Negotiate typed
    // network prompts on each call so an installed MCP can update first.
    let mut meta = json!({"start": true, "typedReads": true});
    if existing_request(name, args) {
        meta["standingTab"] = Value::Bool(true);
    }
    if meta.get("standingTab").is_some() || live_request(name, args).is_some() {
        meta["liveActions"] = Value::Bool(true);
    }
    if name == tabs::BROWSER_TABS
        && args.get("action").and_then(Value::as_str) == Some("new")
        && args.get("profile").and_then(Value::as_str) == Some("chrome")
    {
        meta["groupKey"] = Value::String(crate::names::hash64(run_id));
        if !args.contains_key("groupTitle")
            && let Some(title) = label()
        {
            meta["groupLabel"] = Value::String(title);
        }
    }
    meta
}

impl Server {
    pub(super) async fn network_review(
        &self,
        conn: &Guard,
        name: &str,
        args: Map<String, Value>,
        mut review: Review,
        source: Option<String>,
    ) -> Result<CallToolResponse, BoxError> {
        let mut tab = tabs::target_tab_id(name, &args).map(str::to_owned);
        let page = tabs::url_argument(&args)
            .and_then(Value::as_str)
            .and_then(origin)
            .or_else(|| source.as_deref().and_then(origin));
        let handoff = existing_request(name, &args).then(|| args.clone());
        let live = live_request(name, &args).map(|method| (method, args.clone()));
        let mut live_approved = None;
        let mut awaiting_handoff = handoff.is_some();
        let mut handoff_refused = false;
        if args.contains_key("existing") && !awaiting_handoff {
            return Err("Invalid existing tab request.".into());
        }
        let meta = start_metadata(name, &args, &review.run.run_id, || {
            review.owner.browser_group_label(&review.run)
        });
        let mut response = self
            .bounded(
                conn,
                Request::Call(name),
                conn.network_call(name, args, meta),
            )
            .await?;
        let mut seen = std::collections::HashSet::new();
        loop {
            let CallToolResponse::Complete(result) = &mut response else {
                if awaiting_handoff || handoff_refused || live_approved.is_some() {
                    return Err("Existing tab grant was not verified.".into());
                }
                return Ok(response);
            };
            let Some(value) = result
                .meta
                .as_mut()
                .and_then(|m| m.remove("cortana.local/network"))
            else {
                if (handoff.is_some() || live_approved.is_some())
                    && result.is_error != Some(true)
                    && (awaiting_handoff
                        || handoff_refused
                        || live_approved == Some(false)
                        || sites::page_tab_id(&result.content) != tab.as_deref()
                        || sites::page_url(&result.content).and_then(origin) != page)
                {
                    return Err("Existing tab grant did not match the returned page.".into());
                }
                return Ok(response);
            };
            let challenge: Challenge = serde_json::from_value(value)
                .map_err(|_| "Invalid shared browser network request.")?;
            if !challenge.valid(page.as_deref(), tab.as_deref())
                || handoff_refused
                || challenge.existing() != awaiting_handoff
                || live_approved.is_some()
                || (challenge.live_action()
                    && (!seen.is_empty()
                        || live.as_ref().map(|(method, _)| *method)
                            != Some(challenge.method.as_str())))
                || !seen.insert(challenge.token.clone())
                || seen.len() > 16
            {
                return Err("Unverified shared browser network request.".into());
            }
            tab.get_or_insert_with(|| challenge.tab.clone());
            let mut pending = Pending(Some((
                conn.conn.clone(),
                json!({
                    "tab": tab, "token": challenge.token, "answer": "cancel",
                }),
            )));
            let review_script = challenge.script()
                && !self
                    .config
                    .policy
                    .ask
                    .iter()
                    .any(|pattern| crate::glob::matches(pattern, name));
            let was_handoff = challenge.existing();
            // The extension already checked its live selection. Only that first
            // reservation may reuse it. The normal tool/site policy (including
            // explicit ask rules) has already run before this dispatch.
            let decision = if challenge.live_action() {
                let (_, arguments) = live.as_ref().ok_or("Missing live action request.")?;
                review.owner.approve_live_action(
                    &review.run,
                    self.config.name.as_ref(),
                    name,
                    arguments,
                    &challenge.destinations,
                )
            } else if challenge.selected() {
                review.owner.selected_tab_authorized(
                    &review.run,
                    self.config.name.as_ref(),
                    handoff.as_ref().ok_or("Missing selected tab request.")?,
                )
            } else {
                review.owner.approve_network(
                    &review.run,
                    &challenge.page,
                    &challenge.method,
                    &challenge.destinations,
                    challenge.resource_type.as_deref(),
                    review_script,
                )
            };
            let answer = tokio::select! {
                biased;
                _ = &mut review.cancelled => "cancel",
                result = time::timeout(Duration::from_secs(90), decision) => match result {
                    Ok(true) => "allow",
                    Ok(false) => "deny",
                    Err(_) => "cancel",
                },
            };
            if was_handoff {
                awaiting_handoff = false;
                handoff_refused = answer != "allow";
            } else if challenge.live_action() {
                live_approved = Some(answer == "allow");
            }
            let next = json!({"token": challenge.token, "tab": tab, "answer": answer});
            let list = Map::from_iter([("action".into(), Value::from("list"))]);
            response = self
                .bounded(
                    conn,
                    Request::Call(tabs::BROWSER_TABS),
                    conn.network_call(tabs::BROWSER_TABS, list, next),
                )
                .await?;
            pending.0 = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_group_scope_is_private_per_run_and_only_on_creation() {
        let mut args = Map::from_iter([
            ("profile".into(), Value::from("chrome")),
            ("action".into(), Value::from("new")),
        ]);
        let start = |args: &Map<String, Value>, id: &str| {
            start_metadata(tabs::BROWSER_TABS, args, id, || Some("核对 PR".into()))
        };
        let first = start(&args, "run-one");
        assert_eq!(first["groupLabel"], "核对 PR");
        assert_eq!(first, start(&args, "run-one"));
        assert_ne!(first["groupKey"], start(&args, "run-two")["groupKey"]);
        assert!(!first.to_string().contains("run-one"));
        args.insert("groupTitle".into(), Value::from("自定义"));
        let custom = start_metadata(tabs::BROWSER_TABS, &args, "run-one", || panic!());
        assert_eq!(first["groupKey"], custom["groupKey"]);
        assert!(custom.get("groupLabel").is_none());
        let plain = json!({"start": true, "typedReads": true});
        assert_eq!(
            start_metadata("browser_snapshot", &args, "run-one", || panic!()),
            plain
        );
        args.insert("action".into(), Value::from("list"));
        assert_eq!(start(&args, "run-one"), plain);
        args.insert("action".into(), Value::from("new"));
        args.insert("profile".into(), Value::from("dedicated"));
        assert_eq!(start(&args, "run-one"), plain);
    }

    #[test]
    fn existing_consent_requires_a_fresh_origin_only_chrome_request() {
        let page = Some("https://app.example");
        let args = json!({"action": "new", "profile": "chrome", "url": page, "existing": true});
        let matches = |name, args: &Value| existing_request(name, args.as_object().unwrap());
        let metadata = |args: &Value| {
            start_metadata(
                tabs::BROWSER_TABS,
                args.as_object().unwrap(),
                "first",
                || None,
            )
        };
        assert!(matches(tabs::BROWSER_TABS, &args));
        assert_eq!(metadata(&args)["standingTab"], true);
        assert_eq!(metadata(&args)["liveActions"], true);
        assert!(!matches("browser_navigate", &args));
        for (key, value) in [
            ("action", json!("list")),
            ("profile", json!("dedicated")),
            ("existing", json!(false)),
            ("url", json!("https://app.example/path")),
            ("url", json!("https://user@app.example")),
            ("url", json!("https://app.example/?query")),
            ("url", json!("https://app.example/#hash")),
            ("url", json!("file:///tmp")),
            ("background", json!(false)),
            ("tabId", json!("t1")),
            ("standingTab", json!(true)),
            ("groupTitle", json!("other")),
            ("hiddenOnly", json!(true)),
        ] {
            let mut wrong = args.clone();
            wrong[key] = value;
            assert!(!matches(tabs::BROWSER_TABS, &wrong));
            assert!(metadata(&wrong).get("standingTab").is_none());
            assert!(metadata(&wrong).get("liveActions").is_none());
        }
    }

    #[test]
    fn live_actions_require_the_original_tool_tab_and_ref() {
        let click = json!({"tabId":"t1", "ref":"e10"});
        let mut input = click.clone();
        input["text"] = json!("draft");
        for (tool, args, method) in [
            ("browser_click", &click, "LIVE_CLICK"),
            ("browser_type", &input, "LIVE_TYPE"),
        ] {
            let args = args.as_object().unwrap();
            assert_eq!(live_request(tool, args), Some(method));
            let meta = start_metadata(tool, args, "run-1", || panic!());
            assert_eq!(meta["liveActions"], true);
            assert!(meta.get("standingTab").is_none());
            assert!(!meta.to_string().contains("draft"));
            for (key, value) in [
                ("tabId", json!("")),
                ("ref", json!("e")),
                ("ref", json!("e2!")),
                ("ref", Value::Null),
                ("liveActions", json!(true)),
                ("url", json!("https://elsewhere.example")),
                ("text", json!(123)),
            ] {
                let mut invalid = args.clone();
                invalid.insert(key.into(), value);
                assert!(live_request(tool, &invalid).is_none());
                assert!(
                    start_metadata(tool, &invalid, "run-1", || panic!())
                        .get("liveActions")
                        .is_none()
                );
            }
        }
        assert!(live_request("browser_snapshot", click.as_object().unwrap()).is_none());
        assert!(live_request("browser_type", click.as_object().unwrap()).is_none());
        assert!(live_request("browser_click", input.as_object().unwrap()).is_none());
    }

    #[test]
    fn live_action_preview_is_bounded_and_bound_to_the_verified_page() {
        let page = "https://app.example";
        for method in ["LIVE_CLICK", "LIVE_TYPE"] {
            let mut challenge = Challenge {
                token: "a".repeat(36),
                tab: "t1".into(),
                page: page.into(),
                method: method.into(),
                resource_type: None,
                destinations: vec![page.into(), "发送".into(), "测试对话".into()],
            };
            let valid = |c: &Challenge| c.valid(Some(page), Some("t1"));
            assert!(valid(&challenge) && challenge.live_action() && !challenge.existing());
            assert!(!challenge.valid(Some(page), None));
            assert!(!challenge.valid(Some(page), Some("t2")));
            assert!(!challenge.valid(Some("https://elsewhere.example"), Some("t1")));
            challenge.resource_type = Some("Script".into());
            assert!(!valid(&challenge));
            challenge.resource_type = None;
            for (index, value) in [
                (0, "https://elsewhere.example".into()),
                (1, "x".repeat(121)),
                (1, "\n".into()),
                (2, "x".repeat(201)),
                (2, "https://example.org/chat".into()),
                (2, "  ".into()),
            ] {
                let old = std::mem::replace(&mut challenge.destinations[index], value);
                assert!(!valid(&challenge));
                challenge.destinations[index] = old;
            }
            challenge.destinations.pop();
            assert!(!valid(&challenge));
        }
    }

    #[test]
    fn challenge_checks_tab_source_method_and_redaction() {
        let mut c = Challenge {
            token: "01234567-89ab-cdef-0123-456789abcdef".into(),
            page: "https://app.example".into(),
            tab: "t1".into(),
            method: "POST".into(),
            resource_type: None,
            destinations: vec!["https://api.example/v1/save".into()],
        };
        let page = Some("https://app.example");
        let tab = Some("t1");
        assert!(c.valid(page, tab));
        assert!(!c.valid(None, tab));
        assert!(!c.valid(Some("https://another.example"), tab));
        assert!(!c.valid(page, Some("t2")));
        for target in [
            "https://api.example/x?t=secret",
            "https://user@api.example/x",
            "https://api.example/#hash",
            "file:///temp",
        ] {
            c.destinations = vec![target.into()];
            assert!(!c.valid(page, tab));
        }
        c.destinations = vec!["https://cdn.example".into(), "https://api.example".into()];
        assert!(!c.valid(page, tab));
        c.method = "READ".into();
        assert!(c.valid(page, tab));
        assert!(!c.script());
        c.resource_type = Some("Script".into());
        assert!(c.valid(page, tab) && c.script());
        c.resource_type = Some("api".into());
        assert!(c.valid(page, tab) && !c.script());
        c.resource_type = Some("unknown".into());
        assert!(!c.valid(page, tab));
        for method in [
            "EXISTING_READ",
            "EXISTING_CONTROL",
            "SELECTED_READ",
            "SELECTED_CONTROL",
            "SELECTED_LIVE",
        ] {
            c.method = method.into();
            c.resource_type = None;
            c.destinations = vec![c.page.clone()];
            assert!(c.valid(page, tab) && c.existing() && !c.script());
            assert_eq!(c.selected(), method.starts_with("SELECTED_"));
            assert!(!c.valid(Some("https://elsewhere.example"), tab));
            c.resource_type = Some("Script".into());
            assert!(!c.valid(page, tab));
            c.resource_type = None;
            c.destinations.push(c.page.clone());
            assert!(!c.valid(page, tab));
            c.destinations = vec!["https://other.example".into()];
            assert!(!c.valid(page, tab));
        }
        c.method = "OPTIONS".into();
        assert!(!c.valid(page, tab));
    }
}
