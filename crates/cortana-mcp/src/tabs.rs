//! Playwright tab reports and best-effort cleanup on an open browser connection.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use cortana_core::{BoxError, RunContext};
use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock};
use serde_json::{Map, Value, json};
use tokio::time;

use crate::{gateway::Inner, server::Server, sites, tools::listing};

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
struct TrackedTab {
    url: String,
    /// The normalized destination last requested for this URL, which may have redirected.
    pub(crate) requested_url: Option<String>,
    owner: Option<String>,
    list_blank: bool,
}

impl TrackedTab {
    fn set_url(&mut self, url: &str) {
        if self.url != url {
            self.requested_url = None;
            self.list_blank = false;
            self.url = url.to_owned();
        }
    }

    fn matches_url(&self, target: &str) -> bool {
        target != BLANK
            && self.url != BLANK
            && (sites::normalize_url(&self.url).as_deref() == Some(target)
                || self.requested_url.as_deref() == Some(target))
    }

    fn available_startup_blank(&self, owner: Option<&str>) -> bool {
        self.url == BLANK
            && (self.owner.is_none() || self.owner.as_deref() == owner || self.list_blank)
    }

    fn claimable_blank(&self) -> bool {
        self.url == BLANK && (self.owner.is_none() || self.list_blank)
    }
}

/// The last known tabs and active index of one site-enabled connection.
#[derive(Clone, Default)]
pub(crate) struct TabState {
    tabs: Option<Vec<TrackedTab>>,
    current_index: Option<usize>,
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
        } else if inside {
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
    for (i, j) in exact.into_iter().chain([(prev.len(), live.len())]) {
        let unique_gap = live.len() >= prev.len() && i - from_i == 1 && j - from_j == 1;
        for (a, b) in matches(&prev[from_i..i], &live[from_j..j], |a, b| {
            let (a, b) = (from_i + a, from_j + b);
            let same_slot = same_count && a == b;
            (prev_sites[a].is_some() && prev_sites[a] == live_sites[b])
                || (same_slot && prev[a].url == BLANK)
                || (active == Some((a, b)) && (same_slot || unique_gap))
        }) {
            tabs[from_j + b].owner.clone_from(&prev[from_i + a].owner);
        }
        if i < prev.len() {
            tabs[j].owner.clone_from(&prev[i].owner);
            tabs[j].requested_url.clone_from(&prev[i].requested_url);
            tabs[j].list_blank = prev[i].url == BLANK && prev[i].list_blank;
            (from_i, from_j) = (i + 1, j + 1);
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
    TrackedTab {
        url: url.to_owned(),
        requested_url: None,
        owner: owner.map(str::to_owned),
        list_blank: false,
    }
}

impl TabState {
    /// Returns the updated approval page and whether a tab list was reported.
    pub(crate) fn observe(
        &mut self,
        tool: &str,
        call: Call,
        result: &CallToolResult,
        owner: Option<&str>,
        requested_url: Option<&str>,
        previous_page: Option<String>,
    ) -> (Option<String>, bool) {
        let ok = result.is_error != Some(true);
        let requested_url = requested_url.filter(|_| ok);
        if !ok
            && matches!(call, Call::Navigate)
            && let Some(owner) = owner
            && let Some([tab]) = self.tabs.as_deref_mut()
            && tab.claimable_blank()
        {
            // Navigation may have used the startup tab even when it returns an error.
            tab.owner = Some(owner.to_owned());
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
        if matches!(call, Call::CloseBrowser) && ok || no_tabs && page.is_none() {
            self.tabs = Some(Vec::new());
            self.current_index = None;
        } else if let Some(live) = &live {
            self.update(call, ok, live, owner, requested_url);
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
        let page = if let Some(url) = page {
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

    fn observe_page(
        &mut self,
        call: Call,
        ok: bool,
        url: &str,
        owner: Option<&str>,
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
                        }
                        self.current_index = None;
                    }
                    _ => {}
                }
            }
            if ok && matches!(call, Call::New) {
                self.current_index = Some(tabs.len());
                tabs.push(tracked(url, owner));
            } else if ok
                && matches!(call, Call::Navigate)
                && let [tab] = tabs.as_mut_slice()
                && tab.url == BLANK
            {
                self.current_index = Some(0);
                if tab.claimable_blank() {
                    *tab = tracked(url, owner);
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
            self.tabs = Some(vec![tracked(url, owner.filter(|_| opened))]);
            self.current_index = Some(0);
        }
        if let Some(requested_url) = requested_url
            && let Some(tab) = self
                .current_index
                .and_then(|index| self.tabs.as_mut()?.get_mut(index))
        {
            tab.requested_url = Some(requested_url.to_owned());
        }
    }

    fn update(
        &mut self,
        call: Call,
        ok: bool,
        live: &[TabInfo<'_>],
        owner: Option<&str>,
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
                let mut tab = tracked(new.url, owner);
                tab.requested_url = requested_url.map(str::to_owned);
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
            Call::List | Call::Navigate if ok && live.len() == 1 => {
                let opened = matches!(self.tabs.as_deref(), Some([]))
                    || match call {
                        Call::List => {
                            live[0].url == BLANK
                                && (self.tabs.is_none()
                                    || owner.is_some()
                                        && !prev.is_empty()
                                        && prev
                                            .iter()
                                            .all(|tab| owned_by(tab, owner) && tab.url != BLANK))
                        }
                        Call::Navigate => matches!(prev, [tab] if tab.claimable_blank()),
                        _ => false,
                    };
                if opened {
                    let mut tab = tracked(live[0].url, owner);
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
            tab.requested_url = Some(requested_url.to_owned());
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
        self.tabs.as_deref() == Some(&[])
    }

    /// The current tab index reported by the browser, if known.
    pub(crate) fn current_index(&self) -> Option<usize> {
        self.current_index
    }

    /// The reported URL of a tab at this index, if known.
    pub(crate) fn url_at(&self, index: usize) -> Option<&str> {
        self.tabs.as_ref()?.get(index).map(|tab| tab.url.as_str())
    }

    /// Picks a tab matching the requested URL, preferring this tape's tabs and then the
    /// current tab within that ownership class.
    pub(crate) fn reusable_tab(&self, target_argument: &str, owner: Option<&str>) -> Option<usize> {
        let target = sites::normalize_argument_url(target_argument)?;
        self.tabs
            .as_ref()?
            .iter()
            .enumerate()
            .filter(|(_, tab)| {
                (tab.owner.is_none() || tab.owner.as_deref() == owner) && tab.matches_url(&target)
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

    /// Whether the tab at `index` still matches `target_argument` and can be reused by `owner`.
    pub(crate) fn is_reusable_at(
        &self,
        index: usize,
        target_argument: &str,
        owner: Option<&str>,
    ) -> bool {
        let Some(target) = sites::normalize_argument_url(target_argument) else {
            return false;
        };
        self.tabs
            .as_ref()
            .and_then(|tabs| tabs.get(index))
            .is_some_and(|tab| {
                (tab.owner.is_none() || tab.owner.as_deref() == owner) && tab.matches_url(&target)
            })
    }

    /// Whether the tape can use the browser's lone startup blank.
    pub(crate) fn lone_reusable_blank(&self, owner: Option<&str>) -> bool {
        owner.is_some()
            && matches!(self.tabs.as_deref(), Some([tab]) if tab.available_startup_blank(owner))
    }

    /// Records that the tape took the startup tab for its own use.
    pub(crate) fn claim_lone_blank(&mut self, owner: Option<&str>) -> bool {
        if !self.lone_reusable_blank(owner) {
            return false;
        }
        let tab = &mut self.tabs.as_mut().unwrap()[0];
        tab.owner = owner.map(str::to_owned);
        tab.list_blank = false;
        true
    }

    /// Whether opening a new tab could leave a lone startup tab behind.
    pub(crate) fn can_prune_startup_blank(&self, owner: Option<&str>) -> bool {
        owner.is_some()
            && match self.tabs.as_deref() {
                None => true,
                Some([tab]) => tab.available_startup_blank(owner),
                _ => false,
            }
    }

    /// Identifies the startup tab when it precedes the new active tab owned by this tape.
    pub(crate) fn startup_blank_to_close(&self, owner: Option<&str>) -> Option<usize> {
        match self.tabs.as_deref() {
            Some([first, second])
                if owner.is_some()
                    && self.current_index == Some(1)
                    && first.available_startup_blank(owner)
                    && second.owner.as_deref() == owner =>
            {
                Some(0)
            }
            _ => None,
        }
    }

    /// Whether the close target is tracked as belonging to this tape.
    pub(crate) fn owns(&self, target: CloseTarget, tape: &str) -> bool {
        target
            .resolve(self.current_index)
            .and_then(|index| self.tabs.as_ref()?.get(index))
            .is_some_and(|tab| owned_by(tab, Some(tape)))
    }

    /// Whether the connection has any tabs belonging to the cleanup target.
    pub(crate) fn has_owned(&self, target: Option<&str>) -> bool {
        self.tabs.iter().flatten().any(|tab| owned_by(tab, target))
    }

    /// Moves ownership of the source tape's tabs to its follow-up tape.
    pub(crate) fn transfer(&mut self, from: &str, to: &str) {
        for tab in self.tabs.iter_mut().flatten() {
            if owned_by(tab, Some(from)) {
                tab.owner = Some(to.to_owned());
            }
        }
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
    }
}

fn owned_by(tab: &TrackedTab, target: Option<&str>) -> bool {
    tab.owner
        .as_deref()
        .is_some_and(|owner| target.is_none_or(|tape| owner == tape))
}

/// Run and approval lifetimes, checked together before a tape's tabs can be closed.
#[derive(Default)]
pub(crate) struct Runs(Mutex<RunState>);

#[derive(Default)]
struct RunState {
    active_runs: HashMap<String, String>,
    pending_approvals: HashMap<String, usize>,
}

impl RunState {
    fn idle(&self, tape: &str) -> bool {
        !self.active_runs.contains_key(tape) && !self.pending_approvals.contains_key(tape)
    }
}

impl Runs {
    /// Marks the beginning of a run on this tape.
    pub(crate) fn start(&self, run: &RunContext) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active_runs
            .insert(run.tape.name().into(), run.run_id.clone());
    }

    /// Ends the matching run and reports whether its tape can be cleaned up.
    pub(crate) fn finish(&self, run: &RunContext) -> bool {
        let tape = run.tape.name();
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.active_runs.get(tape) == Some(&run.run_id) {
            state.active_runs.remove(tape);
        }
        state.idle(tape)
    }

    fn idle(&self, tape: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .idle(tape)
    }

    /// Runs a synchronous ownership update only while the tape has no run or approval.
    pub(crate) fn if_idle(&self, tape: &str, action: impl FnOnce()) {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.idle(tape) {
            action();
        }
    }
}

/// Keeps a tape's owned tabs available while a deferred tool call is pending.
pub(crate) struct PendingApproval {
    inner: Arc<Inner>,
    tape: String,
}

impl PendingApproval {
    /// Records the pending approval before its task can start.
    pub(crate) fn new(inner: Arc<Inner>, tape: &str) -> Self {
        *inner
            .tab_runs
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending_approvals
            .entry(tape.into())
            .or_default() += 1;
        Self {
            inner,
            tape: tape.into(),
        }
    }
}

impl Drop for PendingApproval {
    fn drop(&mut self) {
        let mut state = self
            .inner
            .tab_runs
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = state.pending_approvals.get_mut(&self.tape) {
            *count -= 1;
            if *count == 0 {
                state.pending_approvals.remove(&self.tape);
            }
        }
    }
}

/// Cleans up a tape once it has no run or approval that needs its tabs.
pub(crate) async fn cleanup_tape(inner: &Inner, tape: &str) {
    if !inner.tab_runs.idle(tape) {
        return;
    }
    for server in &inner.servers {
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

fn visible(inner: &Inner, server: &Server) -> bool {
    server.config.sites
        && inner.entry(&server.config).is_some_and(|entry| {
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
    if !mode.due(inner, server) || !server.has_owned_tabs(target) || !visible(inner, server) {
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
        cleanup_call(&conn, Call::List, json!({"action": "list"})).await?;
        let mut state = conn.tabs();
        let live = state
            .tabs
            .clone()
            .ok_or("browser list did not report tabs")?;
        let spawned = spawned_blank(before.tabs.as_deref().unwrap_or_default(), &live, target);
        let mut remaining = live.len();
        for (i, tab) in live.iter().enumerate().rev() {
            if !spawned && !owned_by(tab, target) {
                continue;
            }
            if !spawned
                && !state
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
                && conn.tabs().is_known_empty()
            {
                server.close_empty(&conn).await;
            }
            return;
        }
        Ok(Err(error)) => error,
        Err(error) => error.into(),
    };
    conn.forget_tabs(target);
    tracing::warn!(server = %server.config.name, ?target, %error, "cannot clean up browser tabs");
}

async fn cleanup_call(
    conn: &crate::server::Guard,
    call: Call,
    arguments: Value,
) -> Result<(), BoxError> {
    let previous = conn.take_page();
    let CallToolResponse::Complete(result) = conn
        .call_tool(BROWSER_TABS, arguments.as_object().unwrap().clone())
        .await?
    else {
        return Err("browser_tabs did not return a complete result".into());
    };
    let reported_tabs = conn.observe_tabs(BROWSER_TABS, call, &result, None, None, previous);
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
