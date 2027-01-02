//! Atomic checks against the connection's open tabs and navigations in flight.
use super::*;

#[derive(Default)]
pub(super) struct Flights {
    next: u64,
    active: HashMap<u64, (TabOwner, Option<String>, bool)>,
}

impl Flights {
    pub(super) fn is_empty(&self) -> bool {
        self.active.is_empty()
    }
}

struct Reservation(Arc<StdMutex<Usage>>, u64);
impl Drop for Reservation {
    fn drop(&mut self) {
        self.0.lock().unwrap().flights.active.remove(&self.1);
    }
}

impl Usage {
    fn check(&self, id: &str, caller: &TabOwner, strict: bool) -> Result<(), BoxError> {
        let slot = self
            .tabs
            .multi
            .as_ref()
            .and_then(|tabs| tabs.slot(Some(id)));
        if strict
            && !slot.is_some_and(|tab| tab.owner.as_ref().is_some_and(|o| o.tape == caller.tape))
        {
            return Err("TabBusy: hidden tab not created by this task.".into());
        }
        let pending = self
            .flights
            .active
            .values()
            .any(|(owner, _, creating)| *creating && owner.child && owner.tape != caller.tape);
        if !slot.is_some_and(|tab| tab.owned_by(caller))
            && (caller.child || slot.is_some_and(|tab| tab.owner.is_some()) || pending)
        {
            return Err("TabBusy: tab is unavailable to this run.".into());
        }
        Ok(())
    }
    fn busy(
        &self,
        site: &str,
        caller: &TabOwner,
        except: Option<&str>,
        server_supports_context: bool,
    ) -> bool {
        let uses_context = |o: &TabOwner| server_supports_context && o.child && o.isolated_browser;
        let conflicts = |owner: Option<&TabOwner>| {
            (caller.child || owner.is_some_and(|o| o.child))
                && !owner.is_some_and(|o| o.tape == caller.tape)
                && !owner.is_some_and(uses_context)
        };
        self.flights
            .active
            .values()
            .any(|(owner, dest, _)| conflicts(Some(owner)) && dest.as_deref() == Some(site))
            || self.tabs.multi.as_ref().is_some_and(|tabs| {
                tabs.tabs_by_id.values().any(|tab| {
                    Some(tab.tab_id.as_str()) != except
                        && conflicts(tab.owner.as_ref())
                        && sites::from_url(&tab.url).as_deref() == Some(site)
                })
            })
    }
}

impl Guard {
    fn reserve(
        &self,
        caller: &TabOwner,
        site: Option<String>,
        creating: bool,
        server_supports_context: bool,
    ) -> Result<Reservation, BoxError> {
        let mut u = self.usage.lock().unwrap();
        if site
            .as_deref()
            .is_some_and(|s| u.busy(s, caller, None, server_supports_context))
        {
            return Err("SiteBusy: another run uses this site in the shared profile.".into());
        }
        u.flights.next += 1;
        let id = u.flights.next;
        u.flights
            .active
            .insert(id, (caller.clone(), site, creating));
        Ok(Reservation(self.usage.clone(), id))
    }

    fn scrub(&self, caller: &TabOwner, result: &mut CallToolResult, strict: bool) {
        let state = self.tabs();
        let owns = |id: &str| {
            state
                .multi
                .as_ref()
                .and_then(|t| t.slot(Some(id)))
                .is_some_and(|t| {
                    if strict {
                        t.owner
                            .as_ref()
                            .is_some_and(|owner| owner.tape == caller.tape)
                    } else {
                        t.owned_by(caller)
                    }
                })
        };
        // The HTML title and URL are untrusted. Keep only complete rows keyed by a known ID.
        for block in &mut result.content {
            let ContentBlock::Text(text) = block else {
                continue;
            };
            let mut lines = text.text.lines().peekable();
            let mut output = Vec::new();
            while let Some(line) = lines.next() {
                output.push(line);
                if line.trim() != "### Open tabs" {
                    continue;
                }
                let start = output.len();
                while let Some(row) = lines.next_if(|s| !s.starts_with("### ")) {
                    if let Some((id, _)) = row.strip_prefix("- ").and_then(|s| s.split_once(": "))
                        && owns(id)
                    {
                        output.push(row);
                    }
                }
                if start == output.len() {
                    output.push("No open tabs.");
                }
                if lines.peek().is_some() {
                    output.push("");
                }
            }
            text.text = output.join("\n");
        }
        result.structured_content = None;
    }
}

impl Server {
    pub(crate) fn shared_background(&self) -> bool {
        self.config.sites
            && matches!(&self.config.transport, Transport::Stdio { args, .. }
            if args.iter().take_while(|a| a.as_str() != "--").any(|a| a == "--shared-background"))
    }

    pub(crate) fn require_hidden_tabs(&self) -> Result<(), BoxError> {
        if self.supports_tab_id()
            && self.entry().is_some_and(|entry| {
                entry.tools.iter().any(|t| {
                    t["name"] == tabs::BROWSER_TABS
                        && t["inputSchema"]["properties"]["hiddenOnly"]["const"] == true
                })
            })
        {
            return Ok(());
        }
        Err("SharedBackgroundUnavailable: hidden tab capability required.".into())
    }

    pub(crate) fn supports_isolated_context(&self) -> bool {
        self.catalog
            .get(self.config.name.as_ref())
            .is_some_and(|entry| {
                entry.config_hash == catalog::config_hash(&self.config.transport)
                    && entry.tools.iter().any(|tool| {
                        tool["name"] == tabs::BROWSER_TABS
                            && tool["inputSchema"]["properties"]
                                .get("isolatedContext")
                                .is_some()
                    })
            })
    }

    async fn report_once(&self, conn: &Guard) -> Result<(), BoxError> {
        if !conn.tabs().last_reported() {
            let args = Map::from_iter([("action".into(), Value::from("list"))]);
            self.call_by_id(conn, tabs::BROWSER_TABS, args, None)
                .await?;
            if !conn.tabs().last_reported() {
                return Err("TabBusy: missing browser tab report.".into());
            }
        }
        Ok(())
    }

    // Called before inspect::inspect, which can itself issue a browser_snapshot.
    pub(crate) async fn check_target(&self, id: &str, caller: &TabOwner) -> Result<(), BoxError> {
        let conn = self.ensure_ready().await?;
        self.report_once(&conn).await?;
        conn.usage
            .lock()
            .unwrap()
            .check(id, caller, self.shared_background())
    }

    pub(super) async fn dispatch_tabs(
        &self,
        conn: &Guard,
        name: &str,
        mut arguments: Map<String, Value>,
        caller: &TabOwner,
        review: Option<network::Review>,
    ) -> Result<CallToolResponse, BoxError> {
        let action = Call::new(name, &arguments);
        let creating = matches!(action, Call::New);
        let navigating = creating || matches!(action, Call::Navigate);
        let server_supports_context = self.supports_isolated_context();
        let isolated = server_supports_context && caller.child && caller.isolated_browser;
        if let Some(id) = tabs::target_tab_id(name, &arguments) {
            self.report_once(conn).await?;
            conn.usage
                .lock()
                .unwrap()
                .check(id, caller, self.shared_background())?;
        }
        let strict = self.shared_background();
        if strict {
            self.require_hidden_tabs()?;
        }
        if creating && (caller.child || strict) {
            arguments.insert("background".into(), Value::Bool(true));
            arguments.remove("isolatedContext");
            if isolated {
                arguments.insert("isolatedContext".into(), Value::String(caller.tape.clone()));
            } else {
                self.report_once(conn).await?;
            }
        }
        let url = tabs::url_argument(&arguments).and_then(Value::as_str);
        let site = if !isolated && navigating {
            url.and_then(sites::from_argument)
        } else {
            None
        };
        let _flight = if navigating {
            Some(conn.reserve(caller, site, creating, server_supports_context)?)
        } else {
            None
        };
        let mut reuse = None;
        if creating && tabs::url_argument(&arguments).is_none_or(Value::is_string) {
            if strict || caller.child || tabs::has_isolated_context(&arguments) {
                if url.is_some_and(|url| conn.tabs().blocked(url, Some(caller))) {
                    return Err(DETACH_NOTE.into());
                }
            } else {
                reuse = self.reuse_by_id(conn, url, caller).await?;
            }
        }
        let fresh = creating && reuse.is_none();
        let target = tabs::target_tab_id(name, &arguments).map(str::to_owned);
        let mut response = match reuse {
            Some(response) => response,
            None => {
                self.call_id_reviewed(conn, name, arguments, Some(caller), review)
                    .await?
            }
        };
        if let CallToolResponse::Complete(result) = &mut response {
            let page = sites::page_tab_id(&result.content);
            if (caller.child || strict)
                && page.is_some_and(|id| {
                    conn.usage
                        .lock()
                        .unwrap()
                        .check(id, caller, self.shared_background())
                        .is_err()
                })
            {
                return Err("TabBusy: unexpected page in browser response.".into());
            }
            if !isolated
                && let Some(id) = page.or(target.as_deref())
                && let Some(site) = conn.page_for(Some(id)).as_deref().and_then(sites::from_url)
                && conn
                    .usage
                    .lock()
                    .unwrap()
                    .busy(&site, caller, Some(id), server_supports_context)
            {
                let (tool, args) = if fresh || strict {
                    (
                        tabs::BROWSER_TABS,
                        Map::from_iter([
                            ("action".into(), Value::from("close")),
                            ("tabId".into(), Value::from(id)),
                        ]),
                    )
                } else {
                    (
                        tabs::BROWSER_NAVIGATE,
                        Map::from_iter([
                            ("url".into(), Value::from(tabs::BLANK)),
                            ("tabId".into(), Value::from(id)),
                        ]),
                    )
                };
                let _ = self.call_by_id(conn, tool, args, Some(caller)).await;
                return Err("SiteBusy: navigation reached an occupied site.".into());
            }
            if caller.child || strict {
                conn.scrub(caller, result, strict);
            }
        }
        Ok(response)
    }
}
