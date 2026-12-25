//! Playwright tab reports and best-effort cleanup on an open browser connection.

use std::{
    collections::HashMap,
    ops::Deref,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use cortana_core::{BoxError, RunContext};
use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock};
use serde_json::{Map, Value, json};
use tokio::time;

use crate::{gateway::Inner, server::Server, sites, tools::listing};

mod multi;
use multi::MultiTabs;
pub(crate) use multi::{MultiCall, Reuse, target_tab_id};

/// Playwright's tab management tool.
pub(crate) const BROWSER_TABS: &str = "browser_tabs";
/// Playwright's page navigation tool.
pub(crate) const BROWSER_NAVIGATE: &str = "browser_navigate";
/// URL of a blank browser tab.
pub(crate) const BLANK: &str = "about:blank";
/// Time available for best-effort browser tab housekeeping.
pub(crate) const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Time available to clean up each browser before shutting down its connection.
pub(crate) const SHUTDOWN_TAB_CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TabOwner {
    pub(crate) tape: String,
    pub(crate) child: bool,
    pub(crate) isolated_browser: bool,
    pub(crate) thread: Option<String>,
}

impl TabOwner {
    pub(crate) fn caller(inner: &Inner, run: &RunContext) -> Self {
        let child = inner.owner.is_subagent(run);
        Self {
            tape: run.tape.name().to_owned(),
            child,
            isolated_browser: child && inner.owner.use_isolated_browser(run),
            thread: if child {
                None
            } else {
                inner.owner.tab_thread(run)
            },
        }
    }
    pub(crate) fn new(tape: &str, thread: Option<String>) -> Self {
        Self {
            tape: tape.to_owned(),
            child: false,
            isolated_browser: false,
            thread,
        }
    }
}

impl Deref for TabOwner {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.tape
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrackedTab {
    url: String,
    /// The normalized destination last requested for this URL, which may have redirected.
    initial_requested_url: Option<String>,
    owner: Option<TabOwner>,
    list_blank: bool,
}

impl TrackedTab {
    fn set_url(&mut self, url: &str) {
        if self.url != url {
            if sites::from_url(&self.url).is_none()
                || sites::from_url(&self.url) != sites::from_url(url)
            {
                self.initial_requested_url = None;
            }
            self.list_blank = false;
            self.url = url.to_owned();
        }
    }

    fn matches_url(&self, target: &str) -> bool {
        target != BLANK
            && self.url != BLANK
            && (sites::normalize_url(&self.url).as_deref() == Some(target)
                || self.initial_requested_url.as_deref() == Some(target))
    }

    fn available_startup_blank(&self, owner: Option<&TabOwner>) -> bool {
        self.url == BLANK
            && (self.owner.is_none()
                || owner_matches(self.owner.as_ref(), owner)
                || self.list_blank)
    }

    fn claimable_blank(&self) -> bool {
        self.url == BLANK && (self.owner.is_none() || self.list_blank)
    }
}

const DETACH_TTL: Duration = Duration::from_secs(600);
const MAX_DETACHED: usize = 16;

#[derive(Clone)]
struct DetachedTab {
    url: String,
    normalized_url: Option<String>,
    site: Option<String>,
    owner: TabOwner,
    detached_at: time::Instant,
}

impl DetachedTab {
    fn matches(&self, url: &str) -> bool {
        self.url == url
            || self.normalized_url.is_some()
                && self.normalized_url == sites::normalize_argument_url(url)
            || self.site.is_some() && self.site == sites::from_argument(url)
    }
}

/// The last known tabs and active index of one site-enabled connection.
#[derive(Clone, Default)]
pub(crate) struct TabState {
    /// Present only on connections advertising stable tab IDs.
    pub(crate) multi: Option<MultiTabs>,
    tabs: Option<Vec<TrackedTab>>,
    current_index: Option<usize>,
    last_tab_by_owner: HashMap<String, usize>,
    detached_tabs: Vec<DetachedTab>,
    pub(crate) just_detached: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TabInfo<'a> {
    url: &'a str,
    current: bool,
    ambiguous_url: bool,
}

/// The tool actions whose effect on ownership or the active tab is known.
#[derive(Clone, Copy)]
pub(crate) enum Call {
    /// Open a tab, optionally navigating it.
    New,
    /// List tabs to recover ownership after a failed new call.
    FailedNewProbe,
    /// List tabs, ensuring one exists.
    List,
    /// Close one tab, defaulting to the active tab.
    Close(CloseTarget),
    /// Select an existing tab.
    Select(Option<usize>),
    /// Close the entire browser.
    CloseBrowser,
    /// Navigate the active tab, ensuring one exists.
    Navigate,
    /// Any other MCP tool.
    Other,
}

/// The target supplied for a tab close.
#[derive(Clone, Copy)]
pub(crate) enum CloseTarget {
    /// An omitted or null index means the current tab.
    Current,
    /// The explicit tab index.
    Index(usize),
    /// The index was present but invalid.
    Invalid,
}

impl CloseTarget {
    fn resolve(self, current: Option<usize>) -> Option<usize> {
        match self {
            Self::Current => current,
            Self::Index(index) => Some(index),
            Self::Invalid => None,
        }
    }
}

/// An explicit, nonempty URL argument. Malformed non-null values still count as explicit.
pub(crate) fn url_argument(args: &Map<String, Value>) -> Option<&Value> {
    args.get("url")
        .filter(|url| !url.is_null() && url.as_str() != Some(""))
}

/// Whether the call requests a non-default isolated browser context.
pub(crate) fn has_isolated_context(args: &Map<String, Value>) -> bool {
    match args.get("isolatedContext") {
        None | Some(Value::Null) => false,
        Some(Value::String(name)) => !name.is_empty() && name != "default",
        Some(_) => true,
    }
}

impl Call {
    /// Classifies a tool call before its arguments are sent.
    pub(crate) fn new(tool: &str, args: &Map<String, Value>) -> Self {
        let index = || {
            args.get("index")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
        };
        match tool {
            BROWSER_TABS => match args.get("action").and_then(Value::as_str) {
                Some("new") => Self::New,
                Some("list") => Self::List,
                Some("close") => Self::Close(match args.get("index") {
                    None | Some(Value::Null) => CloseTarget::Current,
                    Some(_) => index().map_or(CloseTarget::Invalid, CloseTarget::Index),
                }),
                Some("select") => Self::Select(index()),
                _ => Self::Other,
            },
            "browser_close" => Self::CloseBrowser,
            BROWSER_NAVIGATE => Self::Navigate,
            _ => Self::Other,
        }
    }

    fn switches_active(self, current: Option<usize>) -> bool {
        match self {
            Self::New | Self::CloseBrowser | Self::Close(CloseTarget::Current) => true,
            Self::Select(Some(index)) => Some(index) != current,
            Self::Close(CloseTarget::Index(index)) => current.is_none() || Some(index) == current,
            _ => false,
        }
    }
}

fn section<'a>(blocks: &'a [ContentBlock], heading: &str) -> Option<Vec<&'a str>> {
    let lines = blocks
        .iter()
        .filter_map(ContentBlock::as_text)
        .flat_map(|text| text.text.lines());
    let mut found = None;
    let mut inside = false;
    for (line, text) in sites::report_lines(lines) {
        if let Some(name) = text.and_then(|text| text.strip_prefix("### ")) {
            inside = name == heading;
            if inside {
                found = Some(Vec::new());
            }
        } else if inside && (!matches!(heading, "Events" | "Error") || text.is_some()) {
            found.as_mut().unwrap().push(line);
        }
    }
    found
}

fn is_empty_report(lines: &[&str]) -> bool {
    let mut nonblank = lines.iter().copied().filter(|line| !line.trim().is_empty());
    matches!(
        nonblank.next(),
        Some("No open tabs." | "No open tabs. Navigate to a URL to create one.")
    ) && nonblank.next().is_none()
}

fn parse<'a>(lines: &[&'a str]) -> Option<Vec<TabInfo<'a>>> {
    if is_empty_report(lines) {
        return Some(Vec::new());
    }
    let start = lines.iter().position(|line| !line.trim().is_empty())?;
    let end = lines.iter().rposition(|line| !line.trim().is_empty())?;
    let mut current = false;
    lines[start..=end]
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let (i, link) = line.strip_prefix("- ")?.split_once(": ")?;
            if i.parse::<usize>().ok()? != index || !i.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let is_current = link.starts_with("(current) ");
            if is_current && std::mem::replace(&mut current, true) {
                return None;
            }
            let link = link.strip_prefix("(current) ").unwrap_or(link);
            let link = link
                .strip_suffix(']')
                .and_then(|block| block.rsplit_once(" [isolatedContext: "))
                .map_or(link, |(link, _)| link);
            let link = link.strip_suffix(" [crashed]").unwrap_or(link);
            let body = link.strip_prefix('[')?.strip_suffix(')')?;
            let mut candidates = body
                .rmatch_indices("](")
                .map(|(at, _)| &body[at + 2..])
                .filter(|url| url.is_empty() || has_scheme(url));
            let url = candidates.next()?;
            let ambiguous_url = candidates.next().is_some();
            Some(TabInfo {
                url,
                current: is_current,
                ambiguous_url,
            })
        })
        .collect()
}

fn has_scheme(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, _)| {
        let mut bytes = scheme.bytes();
        bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
            && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    })
}

/// Updates tab lists in a successful `new` result after closing the startup tab.
pub(crate) fn rewrite_tab_sections(content: &mut [ContentBlock], closed: &[ContentBlock]) -> bool {
    let Some(lines) = section(closed, "Result") else {
        return false;
    };
    let Some(tabs) = parse(&lines) else {
        return false;
    };
    let replacement = lines.join("\n");
    let replacement = replacement.trim();
    let remove_open_tabs = tabs.len() <= 1;
    let mut changed = false;
    for block in content {
        if let ContentBlock::Text(text) = block
            && let Some(rewritten) = rewrite_tab_text(&text.text, replacement, remove_open_tabs)
        {
            text.text = rewritten;
            changed = true;
        }
    }
    changed
}

fn rewrite_tab_text(source: &str, replacement: &str, remove_open_tabs: bool) -> Option<String> {
    let mut offset = 0;
    let mut headings = sites::report_lines(source.split_inclusive('\n'))
        .filter_map(|(line, text)| {
            let start = offset;
            offset += line.len();
            let heading = text?.strip_prefix("### ")?;
            Some((start, offset, heading))
        })
        .peekable();
    let mut rewritten = String::new();
    let mut copied = 0;
    while let Some((start, body_start, title)) = headings.next() {
        if !matches!(title, "Result" | "Open tabs") {
            continue;
        }
        let end = headings.peek().map_or(source.len(), |&(next, ..)| next);
        let body = &source[body_start..end];
        if parse(&body.lines().collect::<Vec<_>>()).is_none() {
            continue;
        }
        rewritten.push_str(&source[copied..start]);
        copied = end;
        if title == "Open tabs" && remove_open_tabs {
            if end == source.len() {
                rewritten.truncate(rewritten.trim_end_matches(['\r', '\n']).len());
            }
        } else {
            let leading = body.len() - body.trim_start().len();
            rewritten.push_str(&source[start..body_start + leading]);
            rewritten.push_str(replacement);
            rewritten.push_str(&body[body.trim_end().len()..]);
        }
    }
    if copied == 0 {
        return None;
    }
    rewritten.push_str(&source[copied..]);
    (rewritten != source).then_some(rewritten)
}

/// The exact matches anchor a second pass within each intervening range.
fn reconcile(
    prev: &[TrackedTab],
    live: &[TabInfo<'_>],
    active: Option<(usize, usize)>,
) -> Vec<TrackedTab> {
    let mut tabs: Vec<_> = live.iter().map(|tab| tracked(tab.url, None)).collect();
    let exact = matches(prev, live, |i, j| prev[i].url == live[j].url);
    let prev_sites: Vec<_> = prev.iter().map(|tab| sites::from_url(&tab.url)).collect();
    let live_sites: Vec<_> = live.iter().map(|tab| sites::from_url(tab.url)).collect();
    let (mut from_i, mut from_j) = (0, 0);
    let same_count = prev.len() == live.len();
    let mut matched_live = vec![None; live.len()];
    for (i, j) in exact.into_iter().chain([(prev.len(), live.len())]) {
        let unique_gap = live.len() >= prev.len() && i - from_i == 1 && j - from_j == 1;
        for (a, b) in matches(&prev[from_i..i], &live[from_j..j], |a, b| {
            let (a, b) = (from_i + a, from_j + b);
            let same_slot = same_count && a == b;
            (prev_sites[a].is_some() && prev_sites[a] == live_sites[b])
                || (same_slot && prev[a].url == BLANK)
                || (active == Some((a, b)) && (same_slot || unique_gap))
        }) {
            tabs[from_j + b] = prev[from_i + a].clone();
            tabs[from_j + b].set_url(live[from_j + b].url);
            matched_live[from_j + b] = Some(from_i + a);
        }
        if i < prev.len() {
            tabs[j].owner.clone_from(&prev[i].owner);
            tabs[j]
                .initial_requested_url
                .clone_from(&prev[i].initial_requested_url);
            tabs[j].list_blank = prev[i].url == BLANK && prev[i].list_blank;
            matched_live[j] = Some(i);
            (from_i, from_j) = (i + 1, j + 1);
        }
    }
    if same_count && active.is_some_and(|(previous, current)| previous == current) {
        for index in 0..prev.len() {
            if matched_live[index].is_none() && prev[index].owner.is_some() {
                tabs[index].owner.clone_from(&prev[index].owner);
                tabs[index]
                    .initial_requested_url
                    .clone_from(&prev[index].initial_requested_url);
            }
        }
    }
    tabs
}

/// Weighted longest common subsequence. Prefer more matches, more unowned tabs, then less
/// movement. Store the chosen next step so reconstruction uses the same tie-breaking rules.
fn matches(
    prev: &[TrackedTab],
    live: &[TabInfo<'_>],
    allows: impl Fn(usize, usize) -> bool,
) -> Vec<(usize, usize)> {
    use std::cmp::Reverse;
    if prev.is_empty() || live.is_empty() {
        return Vec::new();
    }
    #[derive(Clone, Copy)]
    enum Step {
        SkipPrev,
        SkipLive,
        Match,
    }
    let width = live.len() + 1;
    let mut best = vec![((0, 0, Reverse(0)), Step::SkipPrev); (prev.len() + 1) * width];
    for i in (0..prev.len()).rev() {
        for j in (0..live.len()).rev() {
            let at = i * width + j;
            let down = best[at + width].0;
            let right = best[at + 1].0;
            let mut choice = if down >= right {
                (down, Step::SkipPrev)
            } else {
                (right, Step::SkipLive)
            };
            if allows(i, j) {
                let (count, unowned, Reverse(distance)) = best[at + width + 1].0;
                let score = (
                    count + 1,
                    unowned + usize::from(prev[i].owner.is_none()),
                    Reverse(distance + i.abs_diff(j)),
                );
                if score >= choice.0 {
                    choice = (score, Step::Match);
                }
            }
            best[at] = choice;
        }
    }
    let mut pairs = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < prev.len() && j < live.len() {
        match best[i * width + j].1 {
            Step::SkipPrev => i += 1,
            Step::SkipLive => j += 1,
            Step::Match => {
                pairs.push((i, j));
                i += 1;
                j += 1;
            }
        }
    }
    pairs
}

fn tracked(url: &str, owner: Option<&str>) -> TrackedTab {
    tracked_with_owner(url, owner.map(|tape| TabOwner::new(tape, None)))
}

fn tracked_with_owner(url: &str, owner: Option<TabOwner>) -> TrackedTab {
    TrackedTab {
        url: url.to_owned(),
        initial_requested_url: None,
        owner,
        list_blank: false,
    }
}

fn owner_matches(owner: Option<&TabOwner>, requested: Option<&TabOwner>) -> bool {
    let (Some(owner), Some(requested)) = (owner, requested) else {
        return false;
    };
    owner.tape == requested.tape || owner.thread.is_some() && owner.thread == requested.thread
}

impl TabState {
    /// Start a new browser session with the protocol advertised by its catalog.
    pub(crate) fn new(stable_ids: bool) -> Self {
        Self {
            multi: stable_ids.then(MultiTabs::default),
            ..Default::default()
        }
    }

    /// Returns the updated approval page and whether a tab list was reported.
    #[cfg(test)]
    pub(crate) fn observe(
        &mut self,
        tool: &str,
        call: Call,
        result: &CallToolResult,
        owner: Option<&str>,
        requested_url: Option<&str>,
        previous_page: Option<String>,
    ) -> (Option<String>, bool) {
        let owner = owner.map(|tape| TabOwner::new(tape, None));
        self.observe_with_owner(
            tool,
            call,
            result,
            owner.as_ref(),
            requested_url,
            previous_page,
        )
    }

    /// Updates ownership with a structured tape and logical thread.
    pub(crate) fn observe_with_owner(
        &mut self,
        tool: &str,
        call: Call,
        result: &CallToolResult,
        owner: Option<&TabOwner>,
        requested_url: Option<&str>,
        previous_page: Option<String>,
    ) -> (Option<String>, bool) {
        self.detached_tabs
            .retain(|tab| tab.detached_at.elapsed() < DETACH_TTL);
        self.just_detached = false;
        let events = section(&result.content, "Events").unwrap_or_default();
        let errors = section(&result.content, "Error").unwrap_or_default();
        if events
            .iter()
            .chain(&errors)
            .any(|line| line.contains("detached the debugger"))
        {
            self.just_detached = true;
            let closed = events
                .iter()
                .find_map(|line| {
                    line.split_once("Current tab was closed: ")
                        .map(|(_, url)| url.trim())
                })
                .filter(|url| !url.is_empty());
            // A failed new may detach the newly opened page while the old
            // current index still belongs to an unrelated task.
            let index = match call {
                Call::New | Call::FailedNewProbe => None,
                Call::Select(index) => index,
                _ => self.current_index.or_else(|| {
                    let url = closed.or(previous_page.as_deref())?;
                    let mut matches = self
                        .tabs
                        .as_ref()?
                        .iter()
                        .enumerate()
                        .filter(|(_, t)| t.url == url);
                    let (i, _) = matches.next()?;
                    matches.next().is_none().then_some(i)
                }),
            };
            let current = index.and_then(|i| self.tabs.as_ref()?.get(i));
            let url = closed
                .or(requested_url)
                .or_else(|| current.map(|tab| tab.url.as_str()))
                .or(previous_page.as_deref());
            if let (Some(url), Some(owner)) =
                (url, current.and_then(|t| t.owner.as_ref()).or(owner))
            {
                if self.detached_tabs.len() == MAX_DETACHED {
                    self.detached_tabs.remove(0);
                }
                self.detached_tabs.push(DetachedTab {
                    url: url.into(),
                    normalized_url: sites::normalize_url(url),
                    site: sites::from_url(url),
                    owner: owner.clone(),
                    detached_at: time::Instant::now(),
                });
            }
            // Retire the slot before reconciliation. A page that reappears is unowned.
            if let Some(i) = index
                && let Some(tabs) = &mut self.tabs
                && i < tabs.len()
            {
                tabs.remove(i);
                Self::shift_after_removal(&mut self.last_tab_by_owner, i);
            }
            self.current_index = None;
        }
        let ok = result.is_error != Some(true);
        let requested_url = requested_url.filter(|_| ok);
        if !ok
            && !self.just_detached
            && matches!(call, Call::Navigate)
            && let Some(owner) = owner
            && let Some([tab]) = self.tabs.as_deref_mut()
            && tab.claimable_blank()
        {
            // Navigation may have used the startup tab even when it returns an error.
            tab.owner = Some(owner.clone());
            tab.list_blank = false;
        }
        let page = sites::page_url(&result.content);
        let open = section(&result.content, "Open tabs");
        let tab_tool = matches!(tool, BROWSER_TABS | "browser_close");
        let result_lines = tab_tool
            .then(|| section(&result.content, "Result"))
            .flatten();
        let no_tabs = open.as_deref().is_some_and(is_empty_report)
            || result_lines.as_deref().is_some_and(is_empty_report);
        let live = open.as_deref().and_then(parse).or_else(|| {
            if tool == BROWSER_TABS && ok {
                result_lines.as_deref().and_then(parse)
            } else {
                None
            }
        });
        let switches = ok && call.switches_active(self.current_index);
        let uncertain_new =
            matches!(call, Call::FailedNewProbe) || !ok && matches!(call, Call::New);
        if self.just_detached {
            if let Some(live) = &live {
                self.tabs = Some(reconcile(
                    self.tabs.as_deref().unwrap_or_default(),
                    live,
                    None,
                ));
                self.current_index = live.iter().position(|tab| tab.current);
            }
        } else if matches!(call, Call::CloseBrowser) && ok || no_tabs && page.is_none() {
            self.tabs = Some(Vec::new());
            self.current_index = None;
        } else if let Some(live) = &live {
            // A read-only observation cannot have opened a child tab. A new
            // foreground slot may have been dragged in by the owner.
            let creator = owner.filter(|_| {
                !matches!(
                    tool,
                    "browser_snapshot"
                        | "browser_take_screenshot"
                        | "browser_console_messages"
                        | "browser_network_requests"
                        | "browser_find"
                        | "browser_wait_for"
                )
            });
            self.update(call, ok, live, creator, requested_url);
        } else if uncertain_new {
            // A failed new call can change the active index without reporting the tab.
            self.current_index = None;
        } else if let Some(url) = page.filter(|_| open.is_none()) {
            self.observe_page(call, ok, url, owner, requested_url);
        } else if ok {
            match call {
                Call::Select(Some(index)) => self.current_index = Some(index),
                Call::New | Call::Close(CloseTarget::Current | CloseTarget::Index(_)) => {
                    // Keep the known URLs for the next reconciliation, but the active index
                    // can no longer be used to identify the tab a later close will affect.
                    self.current_index = None;
                }
                _ => {}
            }
        }
        if ok
            && matches!(call, Call::List)
            && !self.just_detached
            && let Some(live) = &live
        {
            self.detached_tabs.retain(|lost| {
                !live
                    .iter()
                    .any(|tab| !tab.ambiguous_url && lost.matches(tab.url))
            });
        }
        self.sync_last_tabs();
        let page = if self.just_detached {
            None
        } else if let Some(url) = page {
            Some(url.to_owned())
        } else if let Some(tabs) = live.as_deref()
            && let Some(tab) = tabs.iter().find(|tab| tab.current)
        {
            (!tabs.iter().any(|t| t.ambiguous_url) && !tab.url.is_empty())
                .then(|| tab.url.to_owned())
        } else {
            previous_page.filter(|_| !no_tabs && !switches && !uncertain_new)
        };
        (page, live.is_some())
    }

    fn shift_after_removal(last_tabs: &mut HashMap<String, usize>, removed: usize) {
        for last in last_tabs.values_mut() {
            if *last > removed {
                *last -= 1;
            }
        }
    }

    fn sync_last_tabs(&mut self) {
        let tabs = self.tabs.as_deref().unwrap_or_default();
        self.last_tab_by_owner
            .retain(|tape, i| tabs.get(*i).and_then(|t| t.owner.as_deref()) == Some(tape.as_str()));
        for (i, tab) in tabs.iter().enumerate() {
            if let Some(owner) = &tab.owner {
                let last = self
                    .last_tab_by_owner
                    .entry(owner.tape.clone())
                    .or_insert(i);
                if Some(i) == self.current_index {
                    *last = i;
                }
            }
        }
    }

    pub(crate) fn switch_back(&self, caller: &TabOwner) -> Option<usize> {
        let tabs = self.tabs.as_ref()?;
        let current = tabs.get(self.current_index()?)?.owner.as_ref()?;
        if owner_matches(Some(current), Some(caller)) {
            return None;
        }
        self.last_tab_by_owner
            .get(&caller.tape)
            .copied()
            .filter(|&i| {
                tabs.get(i)
                    .is_some_and(|t| t.owner.as_ref() == Some(caller))
            })
            .or_else(|| {
                tabs.iter()
                    .position(|tab| owner_matches(tab.owner.as_ref(), Some(caller)))
            })
    }

    pub(crate) fn clear_detached(&mut self, tape: &str, thread: Option<&str>) {
        self.detached_tabs.retain(|tab| {
            tab.owner.tape != tape && (thread.is_none() || tab.owner.thread.as_deref() != thread)
        });
    }

    pub(crate) fn blocked(&self, url: &str, owner: Option<&TabOwner>) -> bool {
        self.detached_tabs.iter().any(|lost| {
            lost.detached_at.elapsed() < DETACH_TTL
                && owner_matches(Some(&lost.owner), owner)
                && lost.matches(url)
        })
    }

    pub(crate) fn same_site_tab(&self, url: &str, owner: Option<&TabOwner>) -> Option<usize> {
        let site = sites::from_argument(url)?;
        if self.blocked(url, owner) {
            return None;
        }
        self.tabs
            .as_ref()?
            .iter()
            .enumerate()
            .filter(|(_, tab)| {
                owner_matches(tab.owner.as_ref(), owner)
                    && sites::from_url(&tab.url).as_ref() == Some(&site)
            })
            .min_by_key(|(i, _)| Some(*i) != self.current_index)
            .map(|(i, _)| i)
    }

    fn observe_page(
        &mut self,
        call: Call,
        ok: bool,
        url: &str,
        owner: Option<&TabOwner>,
        requested_url: Option<&str>,
    ) {
        if let Some(tabs) = self.tabs.as_mut().filter(|tabs| !tabs.is_empty()) {
            if ok {
                match call {
                    Call::Select(Some(index)) => {
                        self.current_index = (index < tabs.len()).then_some(index);
                    }
                    Call::Close(target) if !matches!(target, CloseTarget::Invalid) => {
                        if let Some(index) = target
                            .resolve(self.current_index)
                            .filter(|&i| i < tabs.len())
                        {
                            tabs.remove(index);
                            Self::shift_after_removal(&mut self.last_tab_by_owner, index);
                        }
                        self.current_index = None;
                    }
                    _ => {}
                }
            }
            if ok && matches!(call, Call::New) {
                self.current_index = Some(tabs.len());
                tabs.push(tracked_with_owner(url, owner.cloned()));
            } else if ok
                && matches!(call, Call::Navigate)
                && let [tab] = tabs.as_mut_slice()
                && tab.url == BLANK
            {
                self.current_index = Some(0);
                if tab.claimable_blank() {
                    *tab = tracked_with_owner(url, owner.cloned());
                } else {
                    tab.set_url(url);
                }
            } else if let Some(tab) = self.current_index.and_then(|i| tabs.get_mut(i)) {
                tab.set_url(url);
            } else {
                let mut matching = tabs.iter().enumerate().filter(|(_, tab)| tab.url == url);
                if let (Some((index, _)), None) = (matching.next(), matching.next()) {
                    self.current_index = Some(index);
                }
            }
        } else {
            let opened = self.tabs.is_some()
                || ok && (matches!(call, Call::New | Call::Navigate) || url == BLANK);
            self.tabs = Some(vec![tracked_with_owner(
                url,
                owner.filter(|_| opened).cloned(),
            )]);
            self.current_index = Some(0);
        }
        if let Some(requested_url) = requested_url
            && let Some(tab) = self
                .current_index
                .and_then(|index| self.tabs.as_mut()?.get_mut(index))
        {
            tab.initial_requested_url = Some(requested_url.to_owned());
        }
    }

    fn update(
        &mut self,
        call: Call,
        ok: bool,
        live: &[TabInfo<'_>],
        owner: Option<&TabOwner>,
        requested_url: Option<&str>,
    ) {
        let current = live.iter().position(|tab| tab.current);
        let prev = self.tabs.as_deref().unwrap_or_default();
        let active = match call {
            Call::Navigate | Call::Other => self.current_index.zip(current),
            _ => None,
        };
        let mut tabs = match call {
            // A failed new call or its probe can report the group without having created a tab.
            Call::New | Call::FailedNewProbe
                if !live.is_empty()
                    && (matches!(call, Call::New) && ok
                        || self.has_known_tabs() && live.len() > prev.len()) =>
            {
                let index = current.unwrap_or(live.len() - 1);
                let mut others = live.to_vec();
                let new = others.remove(index);
                let mut tabs = reconcile(prev, &others, None);
                let mut tab = tracked_with_owner(new.url, owner.cloned());
                tab.initial_requested_url = requested_url.map(str::to_owned);
                tabs.insert(index, tab);
                tabs
            }
            Call::Close(target) if ok && prev.len() == live.len() + 1 => {
                if let Some(index) = target
                    .resolve(self.current_index)
                    .filter(|&i| i < prev.len())
                {
                    prev.iter()
                        .enumerate()
                        .filter(|&(i, _)| i != index)
                        .zip(live)
                        .map(|((_, old), live)| {
                            let mut tab = old.clone();
                            tab.set_url(live.url);
                            tab
                        })
                        .collect()
                } else {
                    reconcile(prev, live, None)
                }
            }
            Call::Other
                if ok
                    && live.len() == prev.len() + 1
                    && self
                        .current_index
                        .and_then(|index| prev.get(index))
                        .is_some_and(|tab| owner_matches(tab.owner.as_ref(), owner)) =>
            {
                let pairs = matches(prev, live, |a, b| {
                    prev[a].url == live[b].url
                        || (sites::from_url(&prev[a].url).is_some()
                            && sites::from_url(&prev[a].url) == sites::from_url(live[b].url))
                });
                if pairs.len() != prev.len() {
                    reconcile(prev, live, active)
                } else {
                    let mut tabs = reconcile(prev, live, active);
                    if let Some(new_index) = (0..live.len())
                        .find(|index| !pairs.iter().any(|(_, live_index)| live_index == index))
                        && current == Some(new_index)
                    {
                        tabs[new_index].owner = owner.cloned();
                    }
                    tabs
                }
            }
            Call::List | Call::Navigate if ok && live.len() == 1 => {
                let opened = matches!(self.tabs.as_deref(), Some([]))
                    && (matches!(call, Call::Navigate) || live[0].url == BLANK)
                    || match call {
                        Call::List => {
                            live[0].url == BLANK
                                && (self.tabs.is_none()
                                    || owner.is_some()
                                        && !prev.is_empty()
                                        && prev.iter().all(|tab| {
                                            owner_matches(tab.owner.as_ref(), owner)
                                                && tab.url != BLANK
                                        }))
                        }
                        Call::Navigate => matches!(prev, [tab] if tab.claimable_blank()),
                        _ => false,
                    };
                if opened {
                    let mut tab = tracked_with_owner(live[0].url, owner.cloned());
                    tab.list_blank = matches!(call, Call::List) && tab.url == BLANK;
                    vec![tab]
                } else {
                    reconcile(prev, live, active)
                }
            }
            _ => reconcile(prev, live, active),
        };
        if matches!(call, Call::Navigate)
            && let Some(requested_url) = requested_url
            && let Some(tab) = current
                .or_else(|| (tabs.len() == 1).then_some(0))
                .and_then(|index| tabs.get_mut(index))
        {
            tab.initial_requested_url = Some(requested_url.to_owned());
        }
        // Inserting or removing a slot before another task's last-used page
        // can leave its old index pointing at a different page of that same task.
        for index in self.last_tab_by_owner.values_mut() {
            if let Some(old) = prev.get(*index)
                && tabs.get(*index) != Some(old)
                && let Some(new) = tabs.iter().position(|tab| tab == old)
            {
                *index = new;
            }
        }
        self.tabs = Some(tabs);
        self.current_index = current;
    }

    /// Whether this connection has observed a tab group, including a known empty group.
    pub(crate) fn has_known_tabs(&self) -> bool {
        self.tabs.is_some()
    }

    /// Whether the browser has reported that no tabs remain.
    pub(crate) fn is_known_empty(&self) -> bool {
        if let Some(multi) = &self.multi {
            return multi.reported && multi.tabs_by_id.is_empty();
        }
        self.tabs.as_deref() == Some(&[])
    }

    /// Whether any tabs are currently tracked on this connection.
    pub(crate) fn has_tracked_tabs(&self) -> bool {
        if let Some(multi) = &self.multi {
            return !multi.tabs_by_id.is_empty();
        }
        self.tabs.as_ref().is_some_and(|tabs| !tabs.is_empty())
    }

    /// The current tab index reported by the browser, if known.
    pub(crate) fn current_index(&self) -> Option<usize> {
        self.current_index
    }

    /// Whether the last browser response included a complete tab list.
    pub(crate) fn last_reported(&self) -> bool {
        self.multi
            .as_ref()
            .map_or_else(|| self.tabs.is_some(), |m| m.reported)
    }

    /// The reported URL of a tab at this index, if known.
    pub(crate) fn url_at(&self, index: usize) -> Option<&str> {
        self.tabs.as_ref()?.get(index).map(|tab| tab.url.as_str())
    }

    /// Picks a tab matching the requested URL, preferring this tape's tabs and then the
    /// current tab within that ownership class.
    #[cfg(test)]
    pub(crate) fn reusable_tab(&self, target_argument: &str, owner: Option<&str>) -> Option<usize> {
        let owner = owner.map(|tape| TabOwner::new(tape, None));
        self.reusable_tab_for_owner(target_argument, owner.as_ref())
    }

    /// Picks a tab using tape or logical-thread ownership.
    pub(crate) fn reusable_tab_for_owner(
        &self,
        target_argument: &str,
        owner: Option<&TabOwner>,
    ) -> Option<usize> {
        let target = sites::normalize_argument_url(target_argument)?;
        self.tabs
            .as_ref()?
            .iter()
            .enumerate()
            .filter(|(_, tab)| {
                (tab.owner.is_none() || owner_matches(tab.owner.as_ref(), owner))
                    && tab.matches_url(&target)
            })
            .min_by_key(|(index, tab)| {
                (
                    tab.owner.is_none(),
                    Some(*index) != self.current_index,
                    *index,
                )
            })
            .map(|(index, _)| index)
    }

    /// Checks a tab using tape or logical-thread ownership.
    pub(crate) fn is_reusable_at_for_owner(
        &self,
        index: usize,
        target_argument: &str,
        owner: Option<&TabOwner>,
    ) -> bool {
        let Some(target) = sites::normalize_argument_url(target_argument) else {
            return false;
        };
        self.tabs
            .as_ref()
            .and_then(|tabs| tabs.get(index))
            .is_some_and(|tab| {
                (tab.owner.is_none() || owner_matches(tab.owner.as_ref(), owner))
                    && tab.matches_url(&target)
            })
    }

    /// Whether the tape can use the browser's lone startup blank.
    #[cfg(test)]
    pub(crate) fn lone_reusable_blank(&self, owner: Option<&str>) -> bool {
        let owner = owner.map(|tape| TabOwner::new(tape, None));
        self.lone_reusable_blank_for_owner(owner.as_ref())
    }

    /// Whether the browser's startup blank can be used by a structured owner.
    pub(crate) fn lone_reusable_blank_for_owner(&self, owner: Option<&TabOwner>) -> bool {
        owner.is_some()
            && matches!(self.tabs.as_deref(), Some([tab]) if tab.available_startup_blank(owner))
    }

    /// Claims the startup blank for a structured owner.
    pub(crate) fn claim_lone_blank_for_owner(&mut self, owner: Option<&TabOwner>) -> bool {
        if !self.lone_reusable_blank_for_owner(owner) {
            return false;
        }
        let tab = &mut self.tabs.as_mut().unwrap()[0];
        tab.owner = owner.cloned();
        tab.list_blank = false;
        true
    }

    /// Whether opening a new tab could leave a lone startup tab behind.
    #[cfg(test)]
    pub(crate) fn can_prune_startup_blank(&self, owner: Option<&str>) -> bool {
        let owner = owner.map(|tape| TabOwner::new(tape, None));
        self.can_prune_startup_blank_for_owner(owner.as_ref())
    }

    /// Whether a structured owner can prune a startup blank.
    pub(crate) fn can_prune_startup_blank_for_owner(&self, owner: Option<&TabOwner>) -> bool {
        owner.is_some()
            && match self.tabs.as_deref() {
                None => true,
                Some([tab]) => tab.available_startup_blank(owner),
                _ => false,
            }
    }

    /// Identifies the startup tab when it precedes the new active tab owned by this tape.
    #[cfg(test)]
    pub(crate) fn startup_blank_to_close(&self, owner: Option<&str>) -> Option<usize> {
        let owner = owner.map(|tape| TabOwner::new(tape, None));
        self.startup_blank_to_close_for_owner(owner.as_ref())
    }

    /// Finds a startup blank for a structured owner.
    pub(crate) fn startup_blank_to_close_for_owner(
        &self,
        owner: Option<&TabOwner>,
    ) -> Option<usize> {
        match self.tabs.as_deref() {
            Some([first, second])
                if owner.is_some()
                    && self.current_index == Some(1)
                    && first.available_startup_blank(owner)
                    && owner_matches(second.owner.as_ref(), owner) =>
            {
                Some(0)
            }
            _ => None,
        }
    }

    /// Whether the close target is tracked as belonging to this tape.
    pub(crate) fn owns_for_close(
        &self,
        target: CloseTarget,
        tape: &str,
        thread: Option<&str>,
    ) -> bool {
        target
            .resolve(self.current_index)
            .and_then(|index| self.tabs.as_ref()?.get(index))
            .is_some_and(|tab| {
                tab.owner.as_ref().is_some_and(|owner| {
                    owner.tape == tape || thread.is_some() && owner.thread.as_deref() == thread
                })
            })
    }

    /// Whether a close target belongs to the exact tape.
    #[cfg(test)]
    pub(crate) fn owns(&self, target: CloseTarget, tape: &str) -> bool {
        self.owns_for_close(target, tape, None)
    }

    /// Whether the connection has any tabs belonging to the cleanup target.
    pub(crate) fn has_owned(&self, target: Option<&str>) -> bool {
        if let Some(multi) = &self.multi {
            return multi
                .owners()
                .any(|owner| target.is_none_or(|t| t == owner.tape));
        }
        self.tabs.iter().flatten().any(|tab| owned_by(tab, target))
    }

    /// Whether any tab belongs to the supplied logical conversation thread.
    pub(crate) fn has_owned_thread(&self, thread: Option<&str>) -> bool {
        if let Some(multi) = &self.multi {
            return thread.is_some()
                && multi
                    .owners()
                    .any(|owner| owner.thread.as_deref() == thread);
        }
        thread.is_some_and(|thread| {
            self.tabs.iter().flatten().any(|tab| {
                tab.owner.as_ref().and_then(|owner| owner.thread.as_deref()) == Some(thread)
            })
        })
    }

    /// Moves ownership of the source tape's tabs to its follow-up tape.
    pub(crate) fn transfer(&mut self, from: &str, to: &str) {
        for lost in &mut self.detached_tabs {
            if lost.owner.tape == from {
                lost.owner.tape = to.into();
            }
        }
        if let Some(multi) = &mut self.multi {
            for tab in multi.tabs_by_id.values_mut() {
                if let Some(owner) = &mut tab.owner
                    && owner.tape == from
                {
                    owner.tape = to.to_owned();
                }
            }
            return;
        }
        for tab in self.tabs.iter_mut().flatten() {
            if owned_by(tab, Some(from))
                && let Some(owner) = &mut tab.owner
            {
                owner.tape = to.to_owned();
            }
        }
        self.sync_last_tabs();
    }

    /// Drops ownership after a failed cleanup, preserving the other tapes' tabs.
    pub(crate) fn forget(&mut self, target: Option<&str>) {
        for tab in self
            .tabs
            .iter_mut()
            .flatten()
            .filter(|tab| owned_by(tab, target))
        {
            tab.owner = None;
        }
        self.sync_last_tabs();
    }
}

fn owned_by(tab: &TrackedTab, target: Option<&str>) -> bool {
    tab.owner
        .as_ref()
        .is_some_and(|owner| target.is_none_or(|tape| owner.tape == tape))
}

/// Run and approval lifetimes, checked together before a tape's tabs can be closed.
#[derive(Default, Clone)]
pub(crate) struct Runs(Arc<Mutex<RunState>>);

#[derive(Default)]
struct RunState {
    active_runs: HashMap<String, ActiveRun>,
    holds: HashMap<String, usize>,
    child_holds: usize,
    next_hold_id: u64,
    hold_tapes: HashMap<u64, HoldEntry>,
}

struct ActiveRun {
    run_id: String,
    child: bool,
}

struct HoldEntry {
    tape: String,
    child: bool,
}

impl RunState {
    fn idle(&self, tape: &str) -> bool {
        !self.active_runs.contains_key(tape) && !self.holds.contains_key(tape)
    }
}

impl Runs {
    /// Marks the beginning of a run on this tape.
    #[cfg(test)]
    pub(crate) fn start(&self, run: &RunContext) {
        self.start_run(run, false);
    }

    /// Marks the beginning of a parent or subagent run on this tape.
    pub(crate) fn start_run(&self, run: &RunContext, child: bool) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active_runs
            .insert(
                run.tape.name().into(),
                ActiveRun {
                    run_id: run.run_id.clone(),
                    child,
                },
            );
    }

    /// Ends the matching run and reports whether its tape can be cleaned up.
    pub(crate) fn finish(&self, run: &RunContext) -> bool {
        let tape = run.tape.name();
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state
            .active_runs
            .get(tape)
            .is_some_and(|active| active.run_id == run.run_id)
        {
            state.active_runs.remove(tape);
        }
        state.idle(tape)
    }

    pub(crate) fn idle(&self, tape: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .idle(tape)
    }

    pub(crate) fn has_live_work(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        !state.active_runs.is_empty() || !state.holds.is_empty()
    }

    /// Whether any subagent run or subagent tab hold is still active.
    pub(crate) fn has_live_child_work(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.child_holds > 0 || state.active_runs.values().any(|active| active.child)
    }
}

/// Hold counts and tab ownership must change under the same lock so the
/// idle reaper cannot observe an unprotected source during a handoff.
pub(crate) fn transfer_tabs(inner: &Arc<Inner>, from: &str, to: &str, holds: &[TabHold]) {
    let mut state = inner
        .tab_runs
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for hold in holds {
        // IDs are local to a gateway.
        if hold.inner.as_ptr() == Arc::as_ptr(inner) {
            state.transfer(hold.id, to);
        }
    }
    if from != to && state.idle(from) {
        for server in inner.all_servers() {
            server.transfer_tabs(from, to);
        }
    }
}

/// Keeps browser tabs alive from a deferred approval through its continuation.
/// Dropping the last hold releases the tape for cleanup.
#[derive(Debug)]
pub struct TabHold {
    inner: std::sync::Weak<Inner>,
    id: u64,
}

impl PartialEq for TabHold {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.inner.ptr_eq(&other.inner)
    }
}

impl Eq for TabHold {}

impl RunState {
    fn release(&mut self, tape: &str) {
        if let Some(count) = self.holds.get_mut(tape) {
            *count -= 1;
            if *count == 0 {
                self.holds.remove(tape);
            }
        }
    }

    fn transfer(&mut self, id: u64, to: &str) {
        if let Some(entry) = self.hold_tapes.get_mut(&id)
            && entry.tape != to
        {
            let from = std::mem::replace(&mut entry.tape, to.into());
            self.release(&from);
            *self.holds.entry(to.into()).or_default() += 1;
        }
    }
}

impl TabHold {
    pub(crate) fn new(inner: &Arc<Inner>, tape: &str) -> Self {
        Self::create(inner, tape, false)
    }

    pub(crate) fn new_child(inner: &Arc<Inner>, tape: &str) -> Self {
        Self::create(inner, tape, true)
    }

    fn create(inner: &Arc<Inner>, tape: &str, child: bool) -> Self {
        let mut state = inner
            .tab_runs
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.next_hold_id += 1;
        let id = state.next_hold_id;
        state.hold_tapes.insert(
            id,
            HoldEntry {
                tape: tape.into(),
                child,
            },
        );
        *state.holds.entry(tape.into()).or_default() += 1;
        if child {
            state.child_holds += 1;
        }
        Self {
            inner: Arc::downgrade(inner),
            id,
        }
    }

    /// Atomically moves this hold to the tape that will continue the work.
    /// Use [`crate::Mcp::transfer_tabs_with_holds`] to transfer the tabs as well.
    pub fn transfer(&self, to_tape: &str) {
        if let Some(inner) = self.inner.upgrade() {
            inner
                .tab_runs
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .transfer(self.id, to_tape);
        }
    }
}

impl Drop for TabHold {
    fn drop(&mut self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let tape = {
            let mut state = inner
                .tab_runs
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(entry) = state.hold_tapes.remove(&self.id) else {
                return;
            };
            if entry.child {
                state.child_holds = state.child_holds.saturating_sub(1);
            }
            state.release(&entry.tape);
            if !state.idle(&entry.tape) {
                return;
            }
            entry.tape
        };
        // Also cover a dropped receipt, aborted delivery or cancelled task. Cleanup
        // rechecks idleness and ownership under the server's serial lock.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { cleanup_tape(&inner, &tape).await });
        }
    }
}

/// Cleans up a tape once it has no run or approval that needs its tabs.
pub(crate) async fn cleanup_tape(inner: &Inner, tape: &str) {
    if !inner.tab_runs.idle(tape) {
        return;
    }
    for server in inner.all_servers() {
        cleanup(inner, server, Cleanup::Tape(tape), CLEANUP_TIMEOUT).await;
    }
}

/// Attempts to close all owned tabs before reaping an idle browser connection.
pub(crate) async fn cleanup_idle(inner: &Inner, server: &Server, timeout: Duration) {
    cleanup(inner, server, Cleanup::Idle, timeout).await;
}

/// Attempts to close all owned tabs on a connection before shutting it down.
pub(crate) async fn cleanup_all(inner: &Inner, server: &Server, timeout: Duration) {
    cleanup(inner, server, Cleanup::Shutdown, timeout).await;
}

#[derive(Clone, Copy)]
enum Cleanup<'a> {
    Tape(&'a str),
    Idle,
    Shutdown,
}

impl Cleanup<'_> {
    fn due(self, inner: &Inner, server: &Server) -> bool {
        match self {
            Self::Tape(tape) => inner.tab_runs.idle(tape),
            Self::Idle => server.is_idle_due(time::Instant::now()),
            Self::Shutdown => true,
        }
    }
}

fn visible(_inner: &Inner, server: &Server) -> bool {
    server.config.sites
        && server.entry().is_some_and(|entry| {
            listing(&server.config, &entry)
                .tools
                .iter()
                .any(|tool| tool.name == BROWSER_TABS)
        })
}

fn spawned_blank(prev: &[TrackedTab], live: &[TrackedTab], target: Option<&str>) -> bool {
    matches!(live, [tab] if tab.url == BLANK)
        && !prev.is_empty()
        && prev.iter().any(|tab| owned_by(tab, target))
        && prev
            .iter()
            .all(|tab| tab.owner.is_some() && tab.url != BLANK)
}

async fn cleanup(inner: &Inner, server: &Server, mode: Cleanup<'_>, timeout: Duration) {
    let target = match mode {
        Cleanup::Tape(tape) => Some(tape),
        _ => None,
    };
    if server.supports_tab_id() {
        if mode.due(inner, server) {
            let limit = timeout.min(server.config.call_timeout);
            let close_failed = match time::timeout(limit, cleanup_multi(inner, server, mode)).await
            {
                Ok(failed) => failed,
                Err(_) => {
                    tracing::warn!(server = %server.config.name, ?target, "timed out cleaning up browser tabs");
                    true
                }
            };
            if !matches!(mode, Cleanup::Shutdown) {
                if server.is_companion() {
                    server.close_companion_if_idle(close_failed).await;
                } else {
                    server.close_empty_if_idle().await;
                }
            }
        }
        return;
    }
    if !mode.due(inner, server) {
        return;
    }
    if !server.has_owned_tabs(target) || !visible(inner, server) {
        if !matches!(mode, Cleanup::Shutdown) && server.is_companion() {
            server.close_companion_if_idle(false).await;
        }
        return;
    }

    let deadline = time::Instant::now() + timeout.min(server.config.call_timeout);
    let Ok(_serial) = time::timeout_at(deadline, server.serialize_call()).await else {
        tracing::warn!(server = %server.config.name, ?target, "timed out waiting to clean up browser tabs");
        return;
    };
    if !mode.due(inner, server) || !visible(inner, server) {
        return;
    }
    let Ok(Some(conn)) = time::timeout_at(deadline, server.ready_with_owned_tabs(target)).await
    else {
        return;
    };

    let close_tabs = async {
        let before = conn.tabs();
        if matches!(mode, Cleanup::Idle)
            && !before.tabs.iter().flatten().any(|tab| {
                tab.owner
                    .as_ref()
                    .is_some_and(|owner| inner.tab_runs.idle(&owner.tape))
            })
        {
            return Ok(());
        }
        cleanup_call(&conn, Call::List, json!({"action": "list"})).await?;
        let mut state = conn.tabs();
        let live = state
            .tabs
            .clone()
            .ok_or("browser list did not report tabs")?;
        if state.just_detached {
            return Ok(());
        }
        let spawned = spawned_blank(before.tabs.as_deref().unwrap_or_default(), &live, target);
        if spawned
            && !matches!(mode, Cleanup::Shutdown)
            && before
                .tabs
                .iter()
                .flatten()
                .filter_map(|t| t.owner.as_ref())
                .any(|owner| !inner.tab_runs.idle(&owner.tape))
        {
            return Ok(());
        }
        let mut remaining = live.len();
        for (i, tab) in live.iter().enumerate().rev() {
            if matches!(mode, Cleanup::Idle)
                && tab
                    .owner
                    .as_ref()
                    .is_some_and(|o| !inner.tab_runs.idle(&o.tape))
            {
                continue;
            }
            if matches!(mode, Cleanup::Tape(tape) if !inner.tab_runs.idle(tape)) {
                break;
            }
            if !spawned && !owned_by(tab, target) {
                continue;
            }
            if !spawned
                && !conn
                    .tabs()
                    .tabs
                    .as_ref()
                    .and_then(|tabs| tabs.get(i))
                    .is_some_and(|current| current == tab)
            {
                return Err("browser tab indices changed during cleanup".into());
            }
            tracing::debug!(server = %server.config.name, ?target, index = i, "closing browser tab");
            cleanup_call(
                &conn,
                Call::Close(CloseTarget::Index(i)),
                json!({"action": "close", "index": i}),
            )
            .await?;
            remaining -= 1;
            state = conn.tabs();
            if state.just_detached {
                return Ok(());
            }
            if !state
                .tabs
                .as_ref()
                .is_some_and(|tabs| tabs.len() == remaining)
            {
                return Err("browser tab count changed during cleanup".into());
            }
        }
        Ok::<_, BoxError>(())
    };
    let error = match time::timeout_at(deadline, close_tabs).await {
        Ok(Ok(())) => {
            if !matches!(mode, Cleanup::Shutdown)
                && server.uses_extension_window()
                && !conn.just_detached()
                && conn.tabs().is_known_empty()
            {
                server.close_empty(&conn).await;
            }
            return;
        }
        Ok(Err(error)) => error,
        Err(error) => error.into(),
    };
    if !matches!(mode, Cleanup::Idle) || !inner.tab_runs.has_live_work() {
        conn.forget_tabs(target);
    }
    tracing::warn!(server = %server.config.name, ?target, %error, "cannot clean up browser tabs");
}

/// Each idle tape may clean its own tabs while other tapes are still using
/// the same connection. Never wait for a sibling's live stripe.
/// Returns `true` if any close request failed.
async fn cleanup_multi(inner: &Inner, server: &Server, mode: Cleanup<'_>) -> bool {
    let target = match mode {
        Cleanup::Tape(tape) => Some(tape),
        _ => None,
    };
    let shutdown = matches!(mode, Cleanup::Shutdown);
    if !server.has_owned_tabs(target) || !visible(inner, server) {
        return false;
    }
    let Some(conn) = server.ready_with_owned_tabs(target).await else {
        return false;
    };
    if !conn.tabs().last_reported() && conn.supports_tab_id() {
        let _ = cleanup_call(&conn, Call::List, json!({"action":"list"})).await;
    }
    // A close report can itself reveal one last popup. Drain newly inherited
    // IDs without retrying a failed close or touching a sibling's tab.
    let mut attempted = std::collections::HashSet::new();
    let mut had_error = false;
    loop {
        let Some(tabs) = conn.tabs().multi else {
            return had_error;
        };
        let mut eligible: Vec<_> = tabs
            .tabs_by_id
            .into_values()
            .filter_map(|tab| {
                let owner = tab.owner?;
                (target.is_none_or(|t| t == owner.tape)
                    && (shutdown || inner.tab_runs.idle(&owner.tape)))
                .then_some((tab.tab_id, owner.tape))
            })
            .collect();
        eligible.sort_unstable();
        eligible.retain(|(id, _)| attempted.insert(id.clone()));
        if eligible.is_empty() {
            break;
        }
        for (id, tape) in eligible {
            let _stripe = server.lock_tab(&id).await;
            // Handoff moves holds and ownership under this same run-state lock.
            let still_eligible = {
                let runs = inner
                    .tab_runs
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                (shutdown || runs.idle(&tape))
                    && conn
                        .tabs()
                        .multi
                        .as_ref()
                        .and_then(|tabs| tabs.tabs_by_id.get(&id))
                        .and_then(|tab| tab.owner.as_deref())
                        == Some(tape.as_str())
            };
            if !still_eligible || !visible(inner, server) {
                continue;
            }
            if let Err(error) = cleanup_call(
                &conn,
                Call::Close(CloseTarget::Current),
                json!({"action":"close","tabId":id}),
            )
            .await
            {
                had_error = true;
                tracing::warn!(server = %server.config.name, %id, %error, "cannot close browser tab");
            }
        }
    }
    had_error
}

async fn cleanup_call(
    conn: &crate::server::Guard,
    call: Call,
    arguments: Value,
) -> Result<(), BoxError> {
    let args = arguments.as_object().unwrap().clone();
    let multi = conn.begin_multi(BROWSER_TABS, &args, None);
    let previous = conn.take_page();
    let CallToolResponse::Complete(result) = conn.call_tool(BROWSER_TABS, args).await? else {
        return Err("browser_tabs did not return a complete result".into());
    };
    if let Some(request) = multi {
        if conn.observe_multi(&request, &result) || result.is_error != Some(true) {
            return Ok(());
        }
        return Err("browser_tabs returned an error".into());
    }
    let reported_tabs = conn.observe_tabs(BROWSER_TABS, call, &result, None, None, previous);
    if conn.just_detached() {
        return Ok(());
    }
    if result.is_error == Some(true) {
        return Err("browser_tabs returned an error".into());
    }
    // A successful call without a tab report cannot confirm cleanup indices.
    if !reported_tabs {
        return Err("browser_tabs did not return a tab list".into());
    }
    Ok(())
}

#[cfg(test)]
#[path = "tabs_tests.rs"]
mod tests;
