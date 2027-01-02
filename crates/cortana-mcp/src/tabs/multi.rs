//! Stable-ID browser reports. A page response owns its target, never the foreground tab.

use std::collections::{HashMap, HashSet};

use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Map, Value};
use tokio::time::Instant;

use super::{
    BLANK, BROWSER_TABS, Call, DETACH_TTL, DetachedTab, TabOwner, TabState, has_scheme,
    is_empty_report, owner_matches, section, url_argument,
};
use crate::{inspect::Snapshot, sites};

/// Only actions which actually address an existing tab use the supplied ID.
pub(crate) fn target_tab_id<'a>(tool: &str, args: &'a Map<String, Value>) -> Option<&'a str> {
    if !tool.starts_with("browser_") {
        return None;
    }
    if tool == BROWSER_TABS && !matches!(args.get("action")?.as_str()?, "close" | "focus") {
        return None;
    }
    args.get("tabId")?.as_str().filter(|id| !id.is_empty())
}

#[derive(Clone, Default)]
pub(crate) struct MultiTabs {
    // Hidden sessions may acquire ownership only from a successful explicit new.
    pub(crate) hidden_only: bool,
    pub(crate) tabs_by_id: HashMap<String, TabSlot>,
    pub(crate) detached_tab_ids: HashSet<String>,
    pub(super) reported: bool,
    pub(crate) empty_after_close: bool,
    // Distinguishes overlapping reports and gives a reappearing tab a fresh epoch.
    revision: u64,
    // Ignore a removed ID only in overlapping reports that predate its removal.
    // The connection clears this map when the last in-flight request finishes.
    pub(crate) removed: HashMap<String, u64>,
}

#[derive(Clone, Default)]
pub(crate) struct TabSlot {
    pub(crate) tab_id: String,
    pub(crate) url: String,
    initial_requested_url: Option<String>,
    pub(crate) owner: Option<TabOwner>,
    opener_tab_id: Option<String>,
    pub(crate) page_epoch: u64,
    pub(crate) snapshot: Snapshot,
    last_active: u64,
    /// A cancelled operation may have navigated without reporting its destination.
    pub(crate) uncertain: bool,
    crashed: bool,
}

impl TabSlot {
    fn update_url(&mut self, url: &str, epoch: u64) {
        self.uncertain = false;
        if self.url != url {
            if sites::from_url(&self.url).is_none()
                || sites::from_url(&self.url) != sites::from_url(url)
            {
                self.initial_requested_url = None;
            }
            self.url = url.into();
            self.page_epoch = epoch;
            self.snapshot = Snapshot::default();
        }
    }

    /// Whether the caller can close this tab without an owner prompt.
    pub(crate) fn owned_by(&self, owner: &TabOwner) -> bool {
        owner_matches(self.owner.as_ref(), Some(owner))
    }
}

#[derive(PartialEq, Eq)]
pub(crate) enum Reuse {
    Exact(String, String),
    Blank(String),
    SameSite(String),
}

/// Metadata captured before dispatch, including the baseline for a failed creation.
pub(crate) struct MultiCall<'a> {
    call: Call,
    tab_id: Option<String>,
    owner: Option<&'a TabOwner>,
    requested_url: Option<String>,
    revision: u64,
    before: Option<HashSet<String>>,
}

struct Row<'a> {
    id: &'a str,
    url: &'a str,
    opener: Option<&'a str>,
    crashed: bool,
}

fn parse_rows(blocks: &[ContentBlock]) -> Option<Vec<Row<'_>>> {
    let lines = section(blocks, "Open tabs")?;
    if is_empty_report(&lines) {
        return Some(Vec::new());
    }
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for line in lines.into_iter().filter(|line| !line.trim().is_empty()) {
        let (id, link) = line.strip_prefix("- ")?.split_once(": ")?;
        if id.is_empty() || id.contains(char::is_whitespace) || !seen.insert(id) {
            return None;
        }
        let crashed = link.ends_with(" [crashed]");
        let link = link.strip_suffix(" [crashed]").unwrap_or(link);
        let (link, opener) = match link.strip_suffix(']') {
            Some(text) => {
                let (link, id) = text.rsplit_once(" [opener: ")?;
                (link, Some(id))
            }
            None => (link, None),
        };
        // format.ts escapes brackets and backslashes in titles. URLs can contain ")"
        // and even "](", so split at the first unescaped closing title bracket.
        let body = link.strip_prefix('[')?.strip_suffix(')')?;
        let mut escaped = false;
        let end = body.find(|c| {
            let delimiter = c == ']' && !escaped;
            escaped = c == '\\' && !escaped;
            delimiter
        })?;
        let url = body[end..].strip_prefix("](")?;
        if !has_scheme(url) {
            return None;
        }
        rows.push(Row {
            id,
            url,
            opener,
            crashed,
        });
    }
    (!rows.is_empty()).then_some(rows)
}

fn detached(blocks: &[ContentBlock]) -> Option<(&str, &str)> {
    const WARNING: &str = "Chrome may have detached the debugger.";
    if let Some(lines) = section(blocks, "Events")
        && lines.contains(&"- Chrome may have detached the debugger.")
    {
        return lines
            .into_iter()
            .find_map(|line| line.strip_prefix("- Tab ")?.split_once(" was closed: "));
    }
    section(blocks, "Error")?.into_iter().find_map(|line| {
        line.strip_prefix("Tab ")?
            .strip_suffix(WARNING)?
            .strip_suffix(". ")?
            .split_once(" was closed/detached: ")
    })
}

impl MultiTabs {
    pub(super) fn owners(&self) -> impl Iterator<Item = &TabOwner> {
        self.tabs_by_id.values().filter_map(|t| t.owner.as_ref())
    }

    pub(crate) fn slot(&self, id: Option<&str>) -> Option<&TabSlot> {
        self.tabs_by_id.get(id?)
    }

    pub(crate) fn reuse(&self, url: Option<&str>, owner: &TabOwner) -> Option<Reuse> {
        let available = || {
            self.tabs_by_id.values().filter(|t| {
                !t.crashed
                    && !t.uncertain
                    && ((!owner.child && t.owner.is_none()) || t.owned_by(owner))
            })
        };
        if let Some(target) = url.and_then(sites::normalize_argument_url)
            && target != BLANK
            && let Some(tab) = available()
                .filter(|t| {
                    t.url != BLANK
                        && !t.url.is_empty()
                        && (sites::normalize_url(&t.url).as_ref() == Some(&target)
                            || t.initial_requested_url.as_ref() == Some(&target))
                })
                .max_by_key(|t| (t.owner.is_some(), t.last_active))
        {
            return Some(Reuse::Exact(tab.tab_id.clone(), tab.url.clone()));
        }
        if self.tabs_by_id.len() == 1
            && let Some(tab) = available().find(|t| t.url == BLANK)
        {
            return Some(Reuse::Blank(tab.tab_id.clone()));
        }
        let site = sites::from_argument(url?)?;
        available()
            .filter(|t| t.owned_by(owner) && sites::from_url(&t.url).as_ref() == Some(&site))
            .max_by_key(|t| t.last_active)
            .map(|tab| Reuse::SameSite(tab.tab_id.clone()))
    }

    pub(crate) fn begin<'a>(
        &mut self,
        tool: &str,
        args: &Map<String, Value>,
        owner: Option<&'a TabOwner>,
    ) -> MultiCall<'a> {
        let call = Call::new(tool, args);
        let tab_id = target_tab_id(tool, args);
        let requested_url = matches!(call, Call::New | Call::Navigate)
            .then(|| {
                url_argument(args)?
                    .as_str()
                    .and_then(sites::normalize_argument_url)
            })
            .flatten();
        let before = (matches!(call, Call::New) && self.reported)
            .then(|| self.tabs_by_id.keys().cloned().collect());
        if let Some(tab) = tab_id.and_then(|id| self.tabs_by_id.get_mut(id))
            && !matches!(
                tool,
                "browser_snapshot"
                    | "browser_take_screenshot"
                    | "browser_find"
                    | "browser_console_messages"
                    | "browser_network_requests"
                    | "browser_network_request"
            )
        {
            // Even a cancelled mutation may have run. Never authorize from the old page.
            self.revision += 1;
            tab.page_epoch = self.revision;
            tab.snapshot = Snapshot::default();
            tab.uncertain = true;
        }
        MultiCall {
            call,
            owner,
            requested_url,
            tab_id: tab_id.map(str::to_owned),
            revision: self.revision,
            before,
        }
    }

    fn upsert(&mut self, id: &str, url: &str) -> &mut TabSlot {
        let slot = self.tabs_by_id.entry(id.into()).or_insert_with(|| TabSlot {
            tab_id: id.into(),
            page_epoch: self.revision,
            ..Default::default()
        });
        slot.update_url(url, self.revision);
        slot
    }

    fn reconcile(&mut self, rows: &[Row<'_>], list: bool, since: u64) {
        // Only a deliberate list can retire or redirect siblings. Incidental page
        // reports also discover popups, but never replace another tab's snapshot.
        let mut live = HashSet::new();
        for row in rows {
            live.insert(row.id);
            if self.detached_tab_ids.contains(row.id) {
                continue;
            }
            if let Some(tab) = self.tabs_by_id.get_mut(row.id) {
                if !list || tab.page_epoch > since || tab.last_active > since {
                    continue;
                }
            } else if self
                .removed
                .get(row.id)
                .is_some_and(|&removed| removed > since)
            {
                continue;
            }
            let epoch = self.revision;
            let slot = self.upsert(row.id, row.url);
            slot.opener_tab_id = row.opener.map(str::to_owned);
            if slot.crashed != row.crashed {
                slot.crashed = row.crashed;
                slot.page_epoch = epoch;
                slot.snapshot = Snapshot::default();
            }
        }
        // An opener is not proof of creation in a hidden session.
        while !self.hidden_only {
            let inherited: Vec<_> = self
                .tabs_by_id
                .values()
                .filter(|tab| tab.owner.is_none())
                .filter_map(|tab| {
                    let owner = self.slot(tab.opener_tab_id.as_deref())?.owner.clone()?;
                    Some((tab.tab_id.clone(), owner))
                })
                .collect();
            if inherited.is_empty() {
                break;
            }
            for (id, owner) in inherited {
                self.tabs_by_id.get_mut(&id).unwrap().owner = Some(owner);
            }
        }
        if list {
            self.tabs_by_id.retain(|id, tab| {
                if live.contains(id.as_str()) || tab.page_epoch > since || tab.last_active > since {
                    return true;
                }
                self.removed.insert(id.clone(), self.revision);
                false
            });
        }
    }
}

impl MultiCall<'_> {
    /// A navigation failure without a page report may still have created a tab.
    pub(crate) fn needs_probe(&self, result: &CallToolResult) -> bool {
        matches!(self.call, Call::New)
            && self.before.is_some()
            && result.is_error == Some(true)
            && sites::page_tab_id(&result.content).is_none()
    }

    pub(crate) fn probe(&mut self) {
        self.call = Call::FailedNewProbe;
    }

    /// Merge a response under the connection's usage lock. The return value belongs
    /// to this call, so a concurrent report cannot steal its detach warning.
    pub(crate) fn observe(&self, state: &mut TabState, result: &CallToolResult) -> bool {
        let Some(tabs) = &mut state.multi else {
            return false;
        };
        tabs.revision += 1;
        let id = self.tab_id.as_deref();
        let blocks = &result.content;
        state
            .detached_tabs
            .retain(|lost| lost.detached_at.elapsed() < DETACH_TTL);
        if let Some((lost_id, url)) = detached(blocks)
            && (id == Some(lost_id) || matches!(self.call, Call::New))
        {
            let lost = tabs.tabs_by_id.remove(lost_id);
            tabs.detached_tab_ids.insert(lost_id.into());
            tabs.reported = false;
            tabs.empty_after_close = false;
            state.just_detached = true;
            if let Some(owner) = lost
                .and_then(|tab| tab.owner)
                .or_else(|| self.owner.cloned())
            {
                let url = if url.is_empty() || url == BLANK {
                    self.requested_url.as_deref().unwrap_or(url)
                } else {
                    url
                };
                state.detached_tabs.push(DetachedTab {
                    url: url.into(),
                    normalized_url: sites::normalize_url(url),
                    site: sites::from_url(url),
                    owner,
                    detached_at: Instant::now(),
                });
            }
            return true;
        }
        let rows = parse_rows(blocks);
        let page_id = sites::page_tab_id(blocks);
        let ok = result.is_error != Some(true);
        let created = match self.call {
            Call::New if tabs.hidden_only => page_id.filter(|id| {
                ok && !tabs.tabs_by_id.contains_key(*id)
                    && !tabs.removed.contains_key(*id)
                    && rows.as_ref().is_some_and(|rows| {
                        rows.iter()
                            .any(|r| r.id == *id && r.opener.is_none() && !r.crashed)
                    })
            }),
            Call::New => page_id.filter(|id| {
                !self
                    .before
                    .as_ref()
                    .is_some_and(|before| before.contains(*id))
            }),
            Call::FailedNewProbe
                if !tabs.hidden_only && ok && !self.owner.is_some_and(|o| o.child) =>
            {
                self.before.as_ref().and_then(|before| {
                    let mut added = rows
                        .as_ref()?
                        .iter()
                        .filter(|r| !before.contains(r.id) && r.opener.is_none());
                    let row = added.next()?;
                    added.next().is_none().then_some(row.id)
                })
            }
            _ => None,
        };
        let target = created.or(id);
        let epoch = tabs.revision;
        let closed = matches!(self.call, Call::Close(_)) && ok;
        if !closed
            && let Some(id) = target
            && !tabs.detached_tab_ids.contains(id)
            && let Some(url) = sites::page_url(blocks)
                .filter(|_| page_id == Some(id))
                .or_else(|| {
                    rows.as_ref()?
                        .iter()
                        .find(|row| row.id == id)
                        .map(|row| row.url)
                })
        {
            let tab = tabs.upsert(id, url);
            tab.last_active = epoch;
            if let Some(row) = rows
                .as_ref()
                .and_then(|rows| rows.iter().find(|r| r.id == id))
            {
                tab.opener_tab_id = row.opener.map(str::to_owned);
                tab.crashed = row.crashed;
            }
            if created.is_some() {
                tab.owner = self.owner.cloned();
            }
            if created.is_some() || matches!(self.call, Call::Navigate) {
                tab.initial_requested_url.clone_from(&self.requested_url);
            }
            if page_id == Some(id) {
                tab.snapshot.update(blocks, Some(url.into()), None, false);
                tab.snapshot.tab_id = Some(id.into());
            }
        }
        // A sibling completing while list is in flight does not invalidate the
        // entire list. Reconcile each row against its own last change.
        tabs.reported = rows.is_some();
        if let Some(rows) = rows {
            tabs.reconcile(
                &rows,
                matches!(self.call, Call::List | Call::FailedNewProbe),
                self.revision,
            );
        }
        // Give any last popup in the close report a chance to inherit first.
        if closed && let Some(id) = id {
            tabs.tabs_by_id.remove(id);
            tabs.removed.insert(id.into(), epoch);
        }
        if !tabs.tabs_by_id.is_empty() || closed {
            tabs.empty_after_close = tabs.tabs_by_id.is_empty() && tabs.reported;
            state.just_detached = false;
        }
        false
    }
}
