//! Offline end-to-end checks through the gateway, including the real approval and run lifetimes.

use std::{sync::Arc, time::Duration};

use cortana_core::{InMemoryTapeStore, Tape, ToolContext};
use rmcp::model::{CallToolResult, ContentBlock, Tool, ToolAnnotations};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::{
    Approval, ApprovalDefault, DeferredDecision, ServerConfig, SiteActionReview, TabHold,
    server::{DETACH_NOTE, Guard, Server},
    tabs::{self, BROWSER_NAVIGATE as NAV, BROWSER_TABS as TABS},
    testing::{FakeConnector, Harness, server, settle, transport},
};

const SNAP: &str = "browser_snapshot";
const CLICK: &str = "browser_click";
const UPLOAD: &str = "browser_file_upload";
const DIALOG: &str = "browser_handle_dialog";
const DROP: &str = "browser_drop";
const EVAL: &str = "browser_evaluate";
const A: &str = "https://one.test/";
const B: &str = "https://two.test/";
const EMPTY: &str = "### Open tabs\nNo open tabs.";
const WAIT: Duration = Duration::from_secs(3);

fn listing(tabs: &[(&str, &str)]) -> String {
    if tabs.is_empty() {
        return EMPTY.into();
    }
    let mut text = "### Open tabs".to_string();
    for (id, url) in tabs {
        text.push_str(&format!("\n- {id}: [Title]({url})"));
    }
    text
}

fn page(id: &str, url: &str, rows: &str) -> String {
    format!("### Page\n- Tab ID: {id}\n- Page URL: {url}\n- Page Title: {id}\n\n{rows}")
}

fn snapshot(id: &str, url: &str, label: &str, rows: &str) -> String {
    let yaml = format!("### Snapshot r7\n```yaml\n- button \"{label}\" [ref=e1]\n```\n\n{rows}");
    page(id, url, &yaml)
}

fn args(tool: &str, arguments: Value) -> Value {
    json!({"name":format!("edge__{tool}"), "arguments":arguments})
}

fn list() -> Value {
    json!({"action":"list"})
}
fn new(url: &str) -> Value {
    json!({"action":"new", "url":url})
}
fn close(id: &str) -> Value {
    json!({"action":"close", "tabId":id})
}
fn tab(id: &str) -> Value {
    json!({"tabId":id})
}
fn nav(id: &str, url: &str) -> Value {
    json!({"tabId":id,"url":url})
}

fn config() -> ServerConfig {
    let mut cfg = server("edge");
    cfg.sites = true;
    cfg.policy.approval = ApprovalDefault::Allow;
    cfg
}

struct Browser {
    h: Harness,
    fake: Arc<FakeConnector>,
    other: ToolContext,
}

impl Browser {
    fn new(edit: impl FnOnce(&mut ServerConfig)) -> Self {
        Self::with_contexts(false, edit)
    }
    fn with_contexts(isolated: bool, edit: impl FnOnce(&mut ServerConfig)) -> Self {
        let mut cfg = config();
        edit(&mut cfg);
        let hidden = cfg.transport == transport(&["--shared-background"]);
        let fake = FakeConnector::with_tools(
            [TABS, NAV, SNAP, CLICK, DIALOG, UPLOAD, DROP, EVAL]
                .into_iter()
                .map(|name| {
                    let mut schema = json!({"type":"object","properties":{"tabId":{"type":"string"}},
                    "required":if name == TABS {vec!["action"]} else {vec!["tabId"]}});
                    if hidden && name == TABS {
                        schema["properties"]["hiddenOnly"] = json!({"type":"boolean", "const":true});
                    }
                    if isolated && name==TABS{schema["properties"]["isolatedContext"]=json!({"type":"string"});}
                    Tool::new(name, name, schema.as_object().unwrap().clone()).with_annotations(
                        ToolAnnotations::new()
                            .open_world(true)
                            .read_only(name == SNAP),
                    )
                })
                .collect(),
        );
        let h = Harness::new(vec![cfg], fake.clone());
        let mut other = h.ctx.clone();
        other.run.tape = Tape::new("other", Arc::new(InMemoryTapeStore::default()));
        Self { h, fake, other }
    }

    fn server(&self) -> &Server {
        &self.h.mcp.0.servers[0]
    }
    async fn conn(&self) -> Guard {
        self.server().ready_browser().await.unwrap()
    }

    fn reply(&self, tool: &str, arguments: Value, text: impl Into<String>) {
        self.fake.offer(|o| {
            o.scripted_calls.push_back((
                tool.into(),
                arguments,
                CallToolResult::success(vec![ContentBlock::text(text.into())]),
            ))
        });
    }

    fn fail(&self, tool: &str, arguments: Value, text: impl Into<String>) {
        self.fake.offer(|o| {
            o.scripted_calls.push_back((
                tool.into(),
                arguments,
                CallToolResult::error(vec![ContentBlock::text(text.into())]),
            ))
        });
    }

    async fn call(&self, tool: &str, arguments: Value) -> String {
        self.h.call(args(tool, arguments)).await.unwrap()
    }

    async fn other(&self, tool: &str, arguments: Value) -> String {
        self.h.mcp.tools()[1]
            .call(&self.other, args(tool, arguments))
            .await
            .unwrap()
    }

    async fn sync(&self, rows: &str) {
        self.reply(TABS, list(), rows);
        self.call(TABS, list()).await;
    }

    async fn open_pair(&self) {
        self.reply(TABS, list(), EMPTY);
        self.reply(TABS, new(A), page("t1", A, &listing(&[("t1", A)])));
        self.call(TABS, new(A)).await;
        self.reply(TABS, list(), listing(&[("t1", A)]));
        self.reply(
            TABS,
            new(B),
            page("t2", B, &listing(&[("t1", A), ("t2", B)])),
        );
        self.other(TABS, new(B)).await;
    }

    fn owns(&self, tape: &str, id: &str) -> bool {
        self.server()
            .is_safe_tab_call(TABS, close(id).as_object().unwrap(), tape)
    }

    async fn wait_for_calls(&self, count: usize) {
        while self.fake.link(0).calls().len() < count {
            tokio::task::yield_now().await;
        }
    }
}

#[tokio::test]
async fn detects_cached_browser_schema_and_excludes_non_site_servers() {
    let b = Browser::new(|_| {});
    b.sync(EMPTY).await;
    assert!(b.server().supports_tab_id());
    let h = b.h.reopen(vec![config()], b.fake.clone());
    assert!(h.mcp.0.servers[0].supports_tab_id());
    assert_eq!(b.fake.connects(), 1);
    let mut cfg = config();
    cfg.sites = false;
    let h = h.reopen(vec![cfg], b.fake);
    assert!(!h.mcp.0.servers[0].supports_tab_id());
}

#[tokio::test]
async fn independent_stripes_complete_while_a_page_is_in_flight_and_late_lists_cannot_roll_back() {
    let b = Browser::new(|_| {});
    let both = listing(&[("t1", A), ("t2", B)]);
    b.sync(&both).await;
    let next = "https://two.test/next";
    b.reply(SNAP, tab("t1"), snapshot("t1", A, "First", &both));
    b.reply(
        NAV,
        nav("t2", next),
        snapshot("t2", next, "Second", &listing(&[("t1", A), ("t2", next)])),
    );
    let link = b.fake.link(0);
    let release = link.hold_next_call();
    timeout(WAIT, async {
        tokio::join!(b.call(SNAP, tab("t1")), async {
            b.wait_for_calls(2).await;
            b.other(NAV, nav("t2", next)).await;
            assert!(
                timeout(Duration::from_millis(20), b.server().lock_tab("t1"))
                    .await
                    .is_err()
            );
            release.notify_one();
        });
    })
    .await
    .unwrap();
    let conn = b.conn().await;
    assert_eq!(conn.page_for(Some("t2")).as_deref(), Some(next));
    assert!(
        conn.snapshot_for(Some("t2"))
            .yaml
            .unwrap()
            .contains("Second")
    );
}

#[tokio::test]
async fn other_tab_work_during_both_review_and_deferred_approval_keeps_the_original_page() {
    let b = Browser::new(|_| {});
    b.open_pair().await;
    b.h.owner.grant_site("test", "edge", "one.test");
    let both = listing(&[("t1", A), ("t2", B)]);
    b.reply(SNAP, tab("t1"), snapshot("t1", A, "First", &both));
    let hold = b.h.owner.hold_review().await;
    b.h.owner.answer_review(SiteActionReview::Ask {
        reason: None,
        summary: None,
    });
    let (answer, receipt) = b.h.owner.defer("pending");
    let click = json!({"tabId":"t1","target":"e1"});
    let next = "https://two.test/next";
    let after = listing(&[("t1", A), ("t2", next)]);
    let (pending, ()) = timeout(WAIT, async {
        tokio::join!(b.call(CLICK, click.clone()), async {
            while b.h.owner.reviewed().is_empty() {
                tokio::task::yield_now().await;
            }
            b.reply(NAV, nav("t2", next), page("t2", next, &after));
            b.other(NAV, nav("t2", next)).await;
            b.reply(CLICK, tab("t2"), page("t2", next, &after));
            b.other(CLICK, tab("t2")).await;
            drop(hold);
        })
    })
    .await
    .unwrap();
    assert!(pending.contains("Approval pending"));
    assert_eq!(b.h.owner.reviewed()[0].page.as_deref(), Some(A));
    assert_eq!(b.h.owner.requests()[0].site.as_deref(), Some("one.test"));
    b.reply(SNAP, tab("t2"), snapshot("t2", next, "Other", &after));
    b.other(SNAP, tab("t2")).await;
    b.reply(TABS, close("t2"), listing(&[("t1", A)]));
    b.other(TABS, close("t2")).await;
    b.reply(TABS, list(), listing(&[("t1", A)]));
    b.reply(
        TABS,
        new(B),
        page("t3", B, &listing(&[("t1", A), ("t3", B)])),
    );
    b.other(TABS, new(B)).await;
    b.reply(CLICK, click, page("t1", A, ""));
    answer.send(DeferredDecision::Allow).unwrap();
    let result = timeout(WAIT, receipt).await.unwrap().unwrap();
    assert!(
        !result.is_error && result.output.contains("Tab ID: t1"),
        "{result:?}"
    );
}

#[tokio::test]
async fn same_tab_navigation_even_to_the_same_url_close_and_detach_cancel_approved_actions() {
    for (tool, change) in [
        (DIALOG, "reload"),
        (UPLOAD, "close"),
        (DROP, "detach"),
        (CLICK, "reload"),
        (EVAL, "detach"),
    ] {
        let b = Browser::new(|cfg| cfg.policy.ask = vec![tool.into()]);
        let rows = listing(&[("t1", A), ("t2", B)]);
        b.sync(&rows).await;
        let (answer, receipt) = b.h.owner.defer("pending");
        b.reply(SNAP, tab("t1"), snapshot("t1", A, "Confirm", &rows));
        let request = json!({"tabId":"t1","accept":true,"target":"e1","paths":["file"]});
        assert!(b.call(tool, request).await.contains("Approval pending"));
        match change {
            "reload" => {
                b.reply(NAV, nav("t1", A), page("t1", A, &rows));
                b.other(NAV, nav("t1", A)).await;
            }
            "close" => {
                b.reply(TABS, close("t1"), listing(&[("t2", B)]));
                b.other(TABS, close("t1")).await;
            }
            _ => {
                b.fail(SNAP, tab("t1"), format!("### Error\nTab t1 was closed/detached: {A}. Chrome may have detached the debugger."));
                assert!(
                    b.h.call(args(SNAP, tab("t1")))
                        .await
                        .unwrap_err()
                        .contains("调试器已脱离")
                );
                b.sync(&listing(&[("t2", B)])).await;
            }
        }
        answer.send(DeferredDecision::Allow).unwrap();
        let result = timeout(WAIT, receipt).await.unwrap().unwrap();
        let expected = if change == "detach" {
            DETACH_NOTE
        } else {
            "page_changed"
        };
        assert!(
            result.is_error && result.output.contains(expected),
            "{tool} {result:?}"
        );
        assert!(b.fake.link(0).calls().iter().all(|(name, _)| name != tool));
    }
}

#[tokio::test]
async fn full_and_targeted_inspection_and_cache_are_bound_to_tab_even_at_identical_urls() {
    let b = Browser::new(|cfg| cfg.policy.ask = vec![CLICK.into()]);
    let rows = listing(&[("t1", A), ("t2", A)]);
    b.sync(&rows).await;
    b.reply(SNAP, tab("t2"), snapshot("t2", A, "Second", &rows));
    b.call(SNAP, tab("t2")).await;
    b.reply(SNAP, tab("t1"), page("t1", A, &rows));
    b.reply(
        SNAP,
        json!({"tabId":"t1","target":"e1","depth":3}),
        snapshot("t1", A, "First", &rows),
    );
    for id in ["t1", "t2", "t1"] {
        assert!(
            b.h.call(args(CLICK, json!({"tabId":id,"target":"e1"})))
                .await
                .is_err()
        );
    }
    let seen: Vec<_> =
        b.h.owner
            .requests()
            .into_iter()
            .map(|req| {
                let ctx = req.context.unwrap();
                (ctx.source, ctx.elements[0].name.clone())
            })
            .collect();
    assert_eq!(
        seen,
        [
            ("targeted".into(), "First".into()),
            ("cache".into(), "Second".into()),
            ("cache".into(), "First".into())
        ]
    );
    assert_eq!(b.fake.link(0).calls().len(), 4);
}

#[tokio::test]
async fn focus_and_protected_closes_never_borrow_an_approved_site_or_a_stray_url() {
    let b = Browser::new(|cfg| cfg.policy.approval = ApprovalDefault::Ask);
    b.h.owner.grant_site("test", "edge", "one.test");
    b.sync(&listing(&[("t0", A)])).await;
    for action in ["focus", "close"] {
        let arguments = json!({"action":action,"tabId":"t0","url":A,"index":0});
        assert!(
            !b.server()
                .is_safe_tab_call(TABS, arguments.as_object().unwrap(), "test")
        );
        assert!(b.h.call(args(TABS, arguments)).await.is_err());
    }
    assert!(!b.server().is_safe_tab_call(
        TABS,
        json!({"action":"select","index":0}).as_object().unwrap(),
        "test"
    ));
    assert_eq!(b.h.owner.asked(), [TABS, TABS]);
    assert!(
        b.h.owner
            .requests()
            .iter()
            .all(|r| r.site.is_none() && r.page.is_none())
    );
    assert_eq!(b.fake.link(0).calls().len(), 1);
}

#[tokio::test]
async fn new_is_atomic_even_on_goto_error_and_only_the_creator_can_reuse_a_redirect() {
    for with_id in [true, false] {
        let b = Browser::new(|_| {});
        b.sync(EMPTY).await;
        let actual = "https://one.test/redirect";
        let first = listing(&[("t1", actual)]);
        b.reply(TABS, list(), EMPTY);
        let error = if with_id {
            format!(
                "### Error\nNavigation failed\n\n{}",
                page("t1", actual, &first)
            )
        } else {
            "### Error\nNavigation failed".into()
        };
        b.fail(TABS, new(A), error);
        if !with_id {
            b.reply(TABS, list(), &first);
        }
        b.reply(TABS, list(), &first);
        b.reply(
            TABS,
            new(A),
            page("t2", A, &listing(&[("t1", actual), ("t2", A)])),
        );
        let release = b.fake.link(0).hold_next_call();
        timeout(WAIT, async {
            let first_call = b.h.call(args(TABS, new(A)));
            tokio::join!(
                async {
                    assert!(first_call.await.unwrap_err().contains("Navigation failed"));
                },
                async {
                    b.wait_for_calls(2).await;
                    let other = b.other(TABS, new(A));
                    tokio::pin!(other);
                    assert!(
                        timeout(Duration::from_millis(20), &mut other)
                            .await
                            .is_err()
                    );
                    assert_eq!(b.fake.link(0).calls().len(), 2);
                    release.notify_one();
                    other.await;
                }
            );
        })
        .await
        .unwrap();
        assert!(b.owns("test", "t1") && b.owns("other", "t2"));
        assert!(!b.owns("other", "t1") && !b.owns("test", "t2"));
        b.reply(TABS, list(), listing(&[("t1", actual), ("t2", A)]));
        let reused = b.call(TABS, new(A)).await;
        assert!(
            reused.contains("已复用已有标签页 t1（https://one.test/redirect）")
                && reused.contains("tabId=\"t1\""),
            "{reused}"
        );
    }
}

#[tokio::test]
async fn reuse_never_focuses_or_overwrites_user_or_sibling_tabs() {
    let b = Browser::new(|_| {});
    let user = listing(&[("t0", A)]);
    b.reply(TABS, list(), &user);
    let reused = b.call(TABS, new(A)).await;
    assert!(reused.contains(&user) && reused.contains("已复用已有标签页 t0"));
    assert!(!b.owns("test", "t0"));
    let next = "https://one.test/next";
    b.reply(TABS, list(), &user);
    let pair = listing(&[("t0", A), ("t1", next)]);
    b.reply(TABS, new(next), page("t1", next, &pair));
    b.call(TABS, new(next)).await;
    b.reply(TABS, list(), &pair);
    let three = listing(&[("t0", A), ("t1", next), ("t2", next)]);
    b.reply(TABS, new(next), page("t2", next, &three));
    b.other(TABS, new(next)).await;
    let final_url = "https://one.test/final";
    b.reply(TABS, list(), &three);
    b.reply(
        NAV,
        nav("t1", final_url),
        page(
            "t1",
            final_url,
            &listing(&[("t0", A), ("t1", final_url), ("t2", next)]),
        ),
    );
    assert!(
        b.call(TABS, new(final_url))
            .await
            .contains("同站点标签页 t1")
    );
    assert_eq!(b.conn().await.page_for(Some("t2")).as_deref(), Some(next));
    assert!(b.owns("test", "t1") && b.owns("other", "t2") && !b.owns("test", "t0"));
    assert_eq!(b.fake.link(0).calls().len(), 7);

    let b = Browser::new(|_| {});
    b.reply(TABS, list(), listing(&[("t4", "about:blank")]));
    b.reply(NAV, nav("t4", A), page("t4", A, &listing(&[("t4", A)])));
    b.call(TABS, new(A)).await;
    assert!(b.owns("test", "t4"));
    assert_eq!(b.fake.link(0).calls().len(), 2);
}

#[tokio::test]
async fn opening_a_popup_inherits_only_the_explicit_opener_even_after_a_missing_list() {
    let b = Browser::new(|cfg| cfg.policy.approval = ApprovalDefault::Ask);
    b.h.owner.answer(Approval::Allow);
    b.reply(TABS, list(), EMPTY);
    b.reply(TABS, new(A), page("t1", A, &listing(&[("t1", A)])));
    b.call(TABS, new(A)).await;
    b.reply(SNAP, tab("t1"), page("t1", A, ""));
    b.call(SNAP, tab("t1")).await;
    let rows = format!(
        "{}\n- t3: [User](https://owner.test/)\n- t2: [Child \\[x\\]](https://two.test/(x)) [opener: t1] [crashed]",
        listing(&[("t1", A)])
    );
    b.reply(TABS, list(), rows);
    let two = listing(&[("t1", A), ("t3", "https://owner.test/")]);
    b.reply(TABS, close("t2"), &two);
    b.call(TABS, close("t2")).await;
    assert!(!b.owns("test", "t3"));
    assert!(b.h.call(args(TABS, close("t3"))).await.is_err());
    assert_eq!(b.h.owner.asked(), [TABS, TABS]);
    b.reply(TABS, close("t1"), listing(&[("t3", "https://owner.test/")]));
    b.h.mcp.cleanup_tabs("test").await;
    assert_eq!(b.fake.link(0).calls().len(), 6);
    assert_eq!(
        b.conn().await.page_for(Some("t3")).as_deref(),
        Some("https://owner.test/")
    );
}

#[tokio::test]
async fn detach_is_local_and_blocks_only_that_tapes_repeated_site_until_a_new_instruction() {
    let b = Browser::new(|cfg| cfg.transport = transport(&["--extension"]));
    b.open_pair().await;
    let both = listing(&[("t1", A), ("t2", B)]);
    b.reply(SNAP, tab("t1"), snapshot("t1", A, "Alive", &both));
    b.call(SNAP, tab("t1")).await;
    let stamp = b.conn().await.stamp_for(Some("t1"));
    b.fail(
        SNAP,
        tab("t2"),
        format!("### Events\n- Tab t2 was closed: {B}\n- Chrome may have detached the debugger."),
    );
    let result = b.h.mcp.tools()[1]
        .call(&b.other, args(SNAP, tab("t2")))
        .await
        .unwrap_err();
    assert!(result.to_string().contains("调试器已脱离"));
    let one = listing(&[("t1", A)]);
    for url in [B, "two.test/again"] {
        b.reply(TABS, list(), &one);
        let error = b.h.mcp.tools()[1]
            .call(&b.other, args(TABS, new(url)))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("已拦截重复开页"));
    }
    assert!(!b.fake.link(0).terminated());
    assert_eq!(b.fake.link(0).calls().len(), 8);
    let conn = b.conn().await;
    assert!(conn.unchanged(&stamp));
    assert!(
        conn.snapshot_for(Some("t1"))
            .yaml
            .unwrap()
            .contains("Alive")
    );
    assert!(conn.just_detached_tab(Some("t2")) && !conn.just_detached_tab(Some("t1")));
    b.reply(TABS, list(), &one);
    let new_pair = listing(&[("t1", A), ("t3", B)]);
    b.reply(TABS, new(B), page("t3", B, &new_pair));
    b.call(TABS, new(B)).await;
    b.h.mcp.clear_detached_tabs("other", None);
    b.reply(TABS, list(), &new_pair);
    b.reply(
        TABS,
        new(B),
        page("t4", B, &listing(&[("t1", A), ("t3", B), ("t4", B)])),
    );
    b.other(TABS, new(B)).await;
    assert!(b.owns("test", "t3") && b.owns("other", "t4"));
}

#[tokio::test]
async fn last_tab_detaching_during_inspection_never_disconnects_an_empty_extension() {
    let b = Browser::new(|cfg| {
        cfg.transport = transport(&["--extension"]);
        cfg.policy.ask = vec![CLICK.into()];
    });
    b.sync(&listing(&[("t1", A)])).await;
    b.fail(
        SNAP,
        tab("t1"),
        format!("### Events\n- Tab t1 was closed: {A}\n- Chrome may have detached the debugger."),
    );
    let error =
        b.h.call(args(CLICK, json!({"tabId":"t1","target":"e1"})))
            .await
            .unwrap_err();
    assert!(error.contains(DETACH_NOTE));
    assert!(b.h.owner.asked().is_empty());
    b.sync(EMPTY).await;
    b.h.mcp.cleanup_tabs("test").await;
    assert!(!b.fake.link(0).terminated());
}

#[tokio::test]
async fn detach_while_the_judge_waits_keeps_its_warning_after_a_sibling_snapshot() {
    let b = Browser::new(|_| {});
    b.h.owner.grant_site("test", "edge", "one.test");
    let rows = listing(&[("t1", A), ("t2", B)]);
    b.sync(&rows).await;
    b.reply(SNAP, tab("t1"), snapshot("t1", A, "First", &rows));
    let hold = b.h.owner.hold_review().await;
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(b.h.call(args(CLICK, json!({"tabId":"t1","target":"e1"}))), async {
            while b.h.owner.reviewed().is_empty() { tokio::task::yield_now().await; }
            b.fail(SNAP, tab("t1"), format!("### Error\nTab t1 was closed/detached: {A}. Chrome may have detached the debugger."));
            assert!(b.h.call(args(SNAP, tab("t1"))).await.is_err());
            b.reply(TABS, list(), listing(&[("t2", B)]));
            b.reply(SNAP, tab("t2"), page("t2", B, &listing(&[("t2", B)])));
            b.other(SNAP, tab("t2")).await;
            drop(hold);
        })
    }).await.unwrap();
    assert!(result.unwrap_err().contains(DETACH_NOTE));
}

#[tokio::test]
async fn hold_handoff_and_cleanup_only_lock_the_idle_tapes_tab() {
    let b = Browser::new(|_| {});
    b.open_pair().await;
    let rows = listing(&[("t0", A), ("t1", A), ("t2", B)]);
    b.sync(&rows).await;
    let inner = &b.h.mcp.0;
    let holds = [TabHold::new(inner, "test")];
    inner.tab_runs.start(&b.other.run);
    b.h.mcp.transfer_tabs_with_holds("test", "follow", &holds);
    assert!(b.owns("follow", "t1") && !b.owns("test", "t1"));
    b.h.mcp.cleanup_tabs("follow").await;
    tabs::cleanup_idle(inner, b.server(), WAIT).await;
    assert_eq!(b.fake.link(0).calls().len(), 5);
    let remaining = listing(&[("t0", A), ("t2", B)]);
    b.reply(SNAP, tab("t2"), snapshot("t2", B, "Second", &rows));
    b.reply(TABS, close("t1"), &remaining);
    let link = b.fake.link(0);
    let release = link.hold_next_call();
    timeout(WAIT, async {
        tokio::join!(b.other(SNAP, tab("t2")), async {
            b.wait_for_calls(6).await;
            drop(holds);
            b.wait_for_calls(7).await;
            while b.owns("follow", "t1") {
                tokio::task::yield_now().await;
            }
            release.notify_one();
        });
    })
    .await
    .unwrap();
    settle().await;
    assert!(b.owns("other", "t2") && !b.owns("other", "t0"));
    assert_eq!(b.conn().await.page_for(Some("t0")).as_deref(), Some(A));
    assert_eq!(link.calls().len(), 7);
    // Shutdown closes even active runs' owned tabs, while leaving unowned tabs intact.
    b.reply(TABS, close("t2"), listing(&[("t0", A)]));
    tabs::cleanup_all(inner, b.server(), WAIT).await;
    assert!(!b.owns("other", "t2"));
    assert_eq!(b.conn().await.page_for(Some("t0")).as_deref(), Some(A));
    assert_eq!(link.calls().len(), 8);
}

#[tokio::test]
async fn clean_last_close_disconnects_only_after_live_work_finishes() {
    let b = Browser::new(|cfg| cfg.transport = transport(&["--extension"]));
    b.h.mcp.0.tab_runs.start(&b.h.ctx.run);
    b.reply(TABS, list(), EMPTY);
    b.reply(TABS, new(A), page("t1", A, &listing(&[("t1", A)])));
    b.call(TABS, new(A)).await;
    b.reply(TABS, close("t1"), EMPTY);
    b.call(TABS, close("t1")).await;
    assert!(!b.fake.link(0).terminated());
    assert!(b.h.mcp.0.tab_runs.finish(&b.h.ctx.run));
    b.h.mcp.cleanup_tabs("test").await;
    assert!(b.fake.link(0).terminated());
}

#[tokio::test]
async fn wrong_tab_and_unknown_fields_cannot_borrow_the_approved_site() {
    let b = Browser::new(|cfg| cfg.policy.approval = ApprovalDefault::Ask);
    b.h.owner.grant_site("test", "edge", "one.test");
    let rows = listing(&[("t1", A), ("t2", B)]);
    b.sync(&rows).await;
    b.reply(SNAP, tab("t2"), snapshot("t2", B, "Second", &rows));
    for id in [json!("t2"), Value::Null, json!(17), json!("")] {
        let request = json!({"target":"e1","tabId":id,"url":A});
        assert!(b.h.call(args(CLICK, request)).await.is_err());
    }
    let asked = b.h.owner.requests();
    assert_eq!(asked.len(), 4);
    assert_eq!(asked[0].page.as_deref(), Some(B));
    assert_eq!(asked[0].site.as_deref(), Some("two.test"));
    assert!(
        asked[1..]
            .iter()
            .all(|r| r.page.is_none() && r.site.is_none())
    );
    assert!(b.h.owner.reviewed().is_empty());
    assert_eq!(b.fake.link(0).calls().len(), 2);
}

#[tokio::test]
async fn stale_list_cannot_restore_a_closed_tab_or_change_a_siblings_newer_page() {
    let b = Browser::new(|_| {});
    let rows = listing(&[("t1", A), ("t2", B)]);
    b.sync(&rows).await;
    let after = "https://one.test/new";
    b.reply(TABS, list(), &rows);
    b.reply(
        NAV,
        nav("t1", after),
        snapshot("t1", after, "Updated", &rows),
    );
    b.reply(TABS, close("t2"), listing(&[("t1", after)]));
    let release = b.fake.link(0).hold_next_call();
    timeout(WAIT, async {
        tokio::join!(b.call(TABS, list()), async {
            b.wait_for_calls(2).await;
            b.other(NAV, nav("t1", after)).await;
            b.other(TABS, close("t2")).await;
            release.notify_one();
        });
    })
    .await
    .unwrap();
    let conn = b.conn().await;
    assert_eq!(conn.page_for(Some("t1")).as_deref(), Some(after));
    assert!(
        conn.snapshot_for(Some("t1"))
            .yaml
            .unwrap()
            .contains("Updated")
    );
    assert_eq!(conn.page_for(Some("t2")), None);
}

#[tokio::test(start_paused = true)]
async fn failed_creation_detach_blocks_its_site_for_ten_minutes() {
    let b = Browser::new(|cfg| cfg.idle_timeout = None);
    b.reply(TABS, list(), EMPTY);
    b.fail(
        TABS,
        new(A),
        format!("### Events\n- Tab t1 was closed: {A}\n- Chrome may have detached the debugger."),
    );
    let result = b.h.call(args(TABS, new(A))).await.unwrap_err();
    assert!(result.contains("调试器已脱离"));
    tokio::time::advance(Duration::from_secs(599)).await;
    b.reply(TABS, list(), EMPTY);
    assert!(
        b.h.call(args(TABS, new(A)))
            .await
            .unwrap_err()
            .contains("已拦截重复开页")
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    b.reply(TABS, list(), EMPTY);
    b.reply(TABS, new(A), page("t2", A, &listing(&[("t2", A)])));
    b.call(TABS, new(A)).await;
    assert!(b.owns("test", "t2"));
}

#[tokio::test]
async fn reuse_rechecks_ownership_after_waiting_for_the_destination_tab_lock() {
    let b = Browser::new(|_| {});
    b.open_pair().await;
    b.reply(TABS, list(), listing(&[("t1", A), ("t2", B)]));
    let lock = b.server().lock_tab("t1").await;
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(b.h.call(args(TABS, new("https://one.test/next"))), async {
            b.wait_for_calls(5).await;
            b.h.mcp.transfer_tabs("test", "other");
            drop(lock);
        })
    })
    .await
    .unwrap();
    assert!(result.unwrap_err().contains("标签页已变化"));
    assert_eq!(b.fake.link(0).calls().len(), 5);
    assert!(b.owns("other", "t1"));
}

#[tokio::test]
async fn overlapping_close_does_not_hide_a_new_popup_in_a_late_page_report() {
    let b = Browser::new(|_| {});
    b.open_pair().await;
    let rows = format!(
        "{}\n- t3: [Popup](https://one.test/popup) [opener: t1]",
        listing(&[("t1", A), ("t2", B)])
    );
    b.reply(CLICK, tab("t1"), page("t1", A, &rows));
    b.reply(TABS, close("t2"), listing(&[("t1", A)]));
    let release = b.fake.link(0).hold_next_call();
    timeout(WAIT, async {
        tokio::join!(b.call(CLICK, tab("t1")), async {
            b.wait_for_calls(5).await;
            b.other(TABS, close("t2")).await;
            release.notify_one();
        });
    })
    .await
    .unwrap();
    assert!(b.owns("test", "t3"));
    assert_eq!(b.conn().await.page_for(Some("t2")), None);
}

#[tokio::test]
async fn approving_untracked_tab_id_runs_without_false_page_changed() {
    let b = Browser::new(|cfg| cfg.policy.approval = ApprovalDefault::Ask);
    b.server().ensure_ready().await.unwrap();
    let focus = json!({"action": "focus", "tabId": "t0"});
    b.reply(TABS, list(), EMPTY);
    b.reply(TABS, focus.clone(), page("t0", A, &listing(&[("t0", A)])));
    let (answer, receipt) = b.h.owner.defer("focus-untracked");
    b.call(TABS, focus).await;
    answer.send(DeferredDecision::Allow).unwrap();
    let result = timeout(WAIT, receipt).await.unwrap().unwrap();
    assert!(
        !result.is_error && result.output.contains("Tab ID: t0"),
        "{result:?}"
    );
    assert_eq!(b.conn().await.page_for(Some("t0")).as_deref(), Some(A));

    // If an untracked tab appears while approval is pending, fail closed instead of acting blindly.
    let (answer2, receipt2) = b.h.owner.defer("focus-discovered");
    b.call(TABS, json!({"action": "focus", "tabId": "t9"}))
        .await;
    b.sync(&listing(&[("t0", A), ("t9", B)])).await;
    answer2.send(DeferredDecision::Allow).unwrap();
    let result2 = timeout(WAIT, receipt2).await.unwrap().unwrap();
    assert!(
        result2.is_error && result2.output.contains("page_changed"),
        "{result2:?}"
    );
}

fn child(b: &Browser) -> ToolContext {
    let mut ctx = b.other.clone();
    ctx.run.tape = Tape::new(
        "cortana:subagent:one",
        Arc::new(InMemoryTapeStore::default()),
    );
    ctx
}

#[tokio::test]
async fn child_owns_only_its_pages_and_popups_and_scrubs_every_report() {
    let b = Browser::new(|cfg| cfg.mount = true);
    b.open_pair().await;
    let ctx = child(&b);
    let tools = b.h.mcp.subagent_tools();
    assert_eq!(tools.len(), 2);
    let invoke = |name: &str, arguments| tools[1].call(&ctx, args(name, arguments));
    let before = b.fake.link(0).calls().len();
    for (name, arguments) in [
        (SNAP, tab("t1")),
        (SNAP, tab("missing")),
        (TABS, close("t2")),
        (TABS, json!({"action":"focus","tabId":"t1"})),
    ] {
        assert!(
            invoke(name, arguments)
                .await
                .unwrap_err()
                .to_string()
                .starts_with("TabBusy:")
        );
    }
    assert!(
        b.h.call(args(SNAP, tab("t2")))
            .await
            .unwrap_err()
            .contains("TabBusy:")
    );
    assert!(
        invoke(TABS, new(A))
            .await
            .unwrap_err()
            .to_string()
            .starts_with("SiteBusy:")
    );
    assert_eq!(b.fake.link(0).calls().len(), before);
    let url = "https://third.test/";
    let rows = format!(
        "{}\n- t4: [child popup]({url}) [opener: t3]",
        listing(&[("t1", A), ("t2", B), ("t3", url)])
    );
    b.reply(
        TABS,
        json!({"action":"new","url":url,"background":true}),
        page("t3", url, &rows),
    );
    let output = invoke(TABS, new(url)).await.unwrap();
    assert!(
        output.contains("t3")
            && output.contains("child popup")
            && !output.contains(A)
            && !output.contains(B)
    );
    assert!(
        b.h.call(args(SNAP, tab("t3")))
            .await
            .unwrap_err()
            .contains("TabBusy:")
    );
    b.reply(SNAP, tab("t4"), page("t4", url, &rows));
    assert!(!invoke(SNAP, tab("t4")).await.unwrap().contains("t1:"));
    b.reply(TABS, list(), format!("{rows}\n\n{rows}"));
    assert!(!invoke(TABS, list()).await.unwrap().contains(A));
    assert!(b.h.mcp.mounted(&ctx.run.tape).await.is_empty());
    assert!(
        b.h.call(args(NAV, nav("t1", url)))
            .await
            .unwrap_err()
            .contains("SiteBusy:")
    );
}

#[tokio::test]
async fn child_redirect_conflict_closes_new_tab_without_returning_content() {
    let b = Browser::new(|_| {});
    b.open_pair().await;
    let ctx = child(&b);
    let url = "https://redirect.test/";
    b.reply(
        TABS,
        json!({"action":"new","url":url,"background":true}),
        page("t3", A, &listing(&[("t1", A), ("t2", B), ("t3", A)])),
    );
    b.reply(TABS, close("t3"), listing(&[("t1", A), ("t2", B)]));
    let error = b.h.mcp.subagent_tools()[1]
        .call(&ctx, args(TABS, new(url)))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.starts_with("SiteBusy:") && !error.contains(A));
    assert!(b.conn().await.page_for(Some("t3")).is_none());
}

#[tokio::test]
async fn child_cannot_search_or_invoke_unmediated_servers() {
    let b = Browser::new(|cfg| cfg.sites = false);
    let ctx = child(&b);
    let tools = b.h.mcp.subagent_tools();
    assert!(
        !tools[0]
            .call(&ctx, json!({}))
            .await
            .unwrap()
            .contains("edge")
    );
    assert!(
        tools[0]
            .call(&ctx, json!({"kind":"resource"}))
            .await
            .is_err()
    );
    assert!(tools[1].call(&ctx, args(SNAP, tab("t1"))).await.is_err());
    assert_eq!(b.server().status().state, "idle");
}

#[tokio::test]
async fn cancelling_an_inflight_isolated_creation_still_closes_its_late_tab() {
    let b = Browser::with_contexts(true, |_| {});
    b.open_pair().await;
    let ctx = child(&b);
    let hook = b.h.mcp.hook();
    hook.on_run_start(&ctx.run, "").await.unwrap();
    assert!(b.server().supports_isolated_context());
    let before = b.fake.link(0).calls().len();
    let hold = b.fake.link(0).hold_next_call();
    let rows = listing(&[("t1", A), ("t2", B), ("t3", A)]);
    b.reply(
        TABS,
        json!({"action":"new","url":A,"background":true,"isolatedContext":ctx.run.tape.name()}),
        page("t3", A, &rows),
    );
    b.reply(TABS, close("t3"), listing(&[("t1", A), ("t2", B)]));
    let tools = b.h.mcp.subagent_tools();
    let open = tools[1].call(
        &ctx,
        args(
            TABS,
            json!({"action":"new","url":A,"background":false,"isolatedContext":"foreign"}),
        ),
    );
    timeout(WAIT, async {
        tokio::select! {
            _=open=>panic!("open is held"),
            _=b.wait_for_calls(before+1)=>{}
        }
        hook.on_run_cancel(&ctx.run);
        hold.notify_one();
        b.wait_for_calls(before + 2).await;
    })
    .await
    .unwrap();
    settle().await;
    assert!(b.owns("test", "t1") && b.owns("other", "t2"));
    assert_eq!(b.conn().await.page_for(Some("t3")), None);
}

#[tokio::test]
async fn shared_profile_reserves_a_site_before_navigation_completes() {
    let b = Browser::new(|_| {});
    b.open_pair().await;
    let ctx = child(&b);
    let dest = "https://third.test/";
    b.reply(
        NAV,
        nav("t1", dest),
        page("t1", dest, &listing(&[("t1", dest), ("t2", B)])),
    );
    let count = b.fake.link(0).calls().len();
    let hold = b.fake.link(0).hold_next_call();
    timeout(WAIT, async {
        tokio::join!(b.call(NAV, nav("t1", dest)), async {
            b.wait_for_calls(count + 1).await;
            let err = b.h.mcp.subagent_tools()[1]
                .call(&ctx, args(TABS, new(dest)))
                .await
                .unwrap_err();
            assert!(err.to_string().starts_with("SiteBusy:"));
            hold.notify_one();
        });
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn isolated_companion_routes_separately_keeps_parent_catalog_clean_and_shared_uses_primary() {
    use crate::IsolatedBrowser;
    use serde_json::Map;

    let companion_transport = transport(&["--headless", "--isolated-profile"]);
    let b = Browser::with_contexts(true, |cfg| {
        cfg.transport = transport(&["--shared-background"]);
        cfg.isolated_browser = IsolatedBrowser::Companion(companion_transport.clone());
    });
    // Record initial disk catalog state (empty / not created).
    let catalog_path = b.h.dir.path("catalog.json");
    assert!(!catalog_path.exists());

    // Default subagent (isolated mode) discovers and calls the companion server (link 0),
    // NEVER connecting the primary `--shared-background` server or writing parent's `mcp-catalog.json`.
    let iso_ctx = child(&b);
    let tools = b.h.mcp.subagent_tools();
    let search_out = tools[0]
        .call(&iso_ctx, json!({"server": "edge"}))
        .await
        .unwrap();
    assert!(search_out.contains("edge__browser_tabs"), "{search_out}");
    assert_eq!(b.server().status().state, "idle");
    assert!(
        !catalog_path.exists(),
        "companion must not pollute parent catalog"
    );

    let rows = listing(&[("t1", A)]);
    b.reply(
        TABS,
        json!({"action":"new","url":A,"background":true,"isolatedContext":iso_ctx.run.tape.name()}),
        page("t1", A, &rows),
    );
    let open_out = tools[1].call(&iso_ctx, args(TABS, new(A))).await.unwrap();
    assert!(open_out.contains("Tab ID: t1"), "{open_out}");
    assert_eq!(b.server().status().state, "idle");
    assert!(!catalog_path.exists());

    // Cleanup on companion closes companion tabs without touching primary.
    b.reply(TABS, close("t1"), EMPTY);
    b.h.mcp.cleanup_tabs(iso_ctx.run.tape.name()).await;
    assert_eq!(b.server().status().state, "idle");

    // Explicit `shared` subagent connects to primary server (link 1) instead of companion,
    // does NOT inject `isolatedContext`, and gets `SiteBusy` on same-origin conflicts.
    let mut shared_ctx_1 = child(&b);
    let mut state = Map::new();
    state.insert("browser_mode".into(), json!("shared"));
    shared_ctx_1.run.state = Arc::new(state.clone());
    b.reply(TABS, list(), EMPTY);
    let shared_rows = listing(&[("t2", A)]);
    b.reply(
        TABS,
        json!({"action":"new","url":A,"background":true}),
        page("t2", A, &shared_rows),
    );
    let _ = tools[1]
        .call(&shared_ctx_1, args(TABS, new(A)))
        .await
        .unwrap();
    assert_eq!(b.server().status().state, "ready");
    assert!(catalog_path.exists());
    assert_eq!(b.fake.link_count(), 2);

    // Second explicit `shared` subagent hitting the same site is rejected with `SiteBusy:`.
    let mut shared_ctx_2 = child(&b);
    shared_ctx_2.run.tape = Tape::new(
        "cortana:subagent:two",
        Arc::new(InMemoryTapeStore::default()),
    );
    shared_ctx_2.run.state = Arc::new(state);
    let site_err = tools[1]
        .call(&shared_ctx_2, args(TABS, new(A)))
        .await
        .unwrap_err()
        .to_string();
    assert!(site_err.starts_with("SiteBusy:"), "{site_err}");

    let both = listing(&[("t2", A), ("t3", B)])
        + "\n- popup: [Injected](https://popup.test/) [opener: t3]";
    b.reply(
        TABS,
        json!({"action":"new","url":B,"background":true}),
        page("t3", B, &both),
    );
    let second = tools[1]
        .call(&shared_ctx_2, args(TABS, new(B)))
        .await
        .unwrap();
    assert!(!second.contains("t2:") && second.contains("t3:"));
    assert!(!second.contains("Injected"));
    assert!(
        tools[1]
            .call(&shared_ctx_2, args(TABS, close("popup")))
            .await
            .unwrap_err()
            .to_string()
            .contains("TabBusy")
    );
    let count = b.fake.link(1).calls().len();
    let (read, close_foreign) = tokio::join!(
        tools[1].call(&shared_ctx_1, args(SNAP, tab("t3"))),
        tools[1].call(&shared_ctx_2, args(TABS, close("t2")))
    );
    assert!(read.unwrap_err().to_string().contains("TabBusy"));
    assert!(close_foreign.unwrap_err().to_string().contains("TabBusy"));
    assert_eq!(b.fake.link(1).calls().len(), count);
    b.reply(TABS, close("t2"), listing(&[("t3", B)]));
    b.h.mcp.cleanup_tabs(shared_ctx_1.run.tape.name()).await;
    b.reply(
        SNAP,
        tab("t3"),
        snapshot("t3", B, "survivor", &listing(&[("t3", B)])),
    );
    assert!(
        tools[1]
            .call(&shared_ctx_2, args(SNAP, tab("t3")))
            .await
            .unwrap()
            .contains("survivor")
    );
    b.reply(TABS, close("t3"), EMPTY);
    b.h.mcp.cleanup_tabs(shared_ctx_2.run.tape.name()).await;
    assert_eq!(b.fake.link(1).calls().len(), count + 3);

    b.h.mcp.shutdown().await;
    assert!(b.fake.link(0).terminated());
    assert!(b.fake.link(1).terminated());
}

#[tokio::test]
async fn unavailable_isolated_browser_fails_closed_without_touching_primary() {
    use crate::IsolatedBrowser;

    let b = Browser::new(|cfg| {
        cfg.transport = transport(&["--extension"]);
        cfg.isolated_browser = IsolatedBrowser::Unavailable("stale external dist/cli.js".into());
    });
    let ctx = child(&b);
    let tools = b.h.mcp.subagent_tools();
    let search_err = tools[0]
        .call(&ctx, json!({"server": "edge"}))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        search_err.contains("IsolatedBrowserUnavailable"),
        "{search_err}"
    );
    let call_err = tools[1]
        .call(&ctx, args(TABS, new(A)))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        call_err.contains("IsolatedBrowserUnavailable"),
        "{call_err}"
    );
    assert_eq!(b.server().status().state, "idle");
    assert_eq!(b.fake.link_count(), 0);
}

#[tokio::test]
async fn companion_lacking_isolated_context_fails_closed() {
    use crate::IsolatedBrowser;

    let b = Browser::with_contexts(false, |cfg| {
        cfg.transport = transport(&["--extension"]);
        cfg.isolated_browser =
            IsolatedBrowser::Companion(transport(&["--headless", "--isolated-profile"]));
    });
    let ctx = child(&b);
    let tools = b.h.mcp.subagent_tools();
    let err = tools[1]
        .call(&ctx, args(TABS, new(A)))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("IsolatedBrowserUnavailable"), "{err}");
    assert_eq!(b.server().status().state, "idle");
}

fn child_named(b: &Browser, tape: &str, run_id: &str) -> ToolContext {
    let mut ctx = child(b);
    ctx.run.tape = Tape::new(tape, Arc::new(InMemoryTapeStore::default()));
    ctx.run.run_id = run_id.into();
    ctx
}

#[tokio::test]
async fn isolated_companion_reuses_concurrently_and_closes_when_last_finishes() {
    use crate::IsolatedBrowser;
    use cortana_core::{RunOutput, Usage};

    let b = Browser::with_contexts(true, |cfg| {
        cfg.transport = transport(&["--extension", "--background"]);
        cfg.isolated_browser =
            IsolatedBrowser::Companion(transport(&["--headless", "--isolated-profile"]));
    });
    let hook = b.h.mcp.hook();

    // Parent topic opens a tab on the primary `--extension` server (link 0) and stays active.
    hook.on_run_start(&b.h.ctx.run, "parent").await.unwrap();
    b.reply(TABS, list(), EMPTY);
    b.reply(TABS, new(A), page("p1", A, &listing(&[("p1", A)])));
    b.call(TABS, new(A)).await;
    assert_eq!(b.fake.link_count(), 1);
    assert!(!b.fake.link(0).terminated());

    // Two concurrent subagents share ONE isolated companion connection (link 1).
    let sub_a = child_named(&b, "cortana:subagent:a", "run-a");
    let sub_b = child_named(&b, "cortana:subagent:b", "run-b");
    let sub_tools = b.h.mcp.subagent_tools();
    hook.on_run_start(&sub_a.run, "a").await.unwrap();
    hook.on_run_start(&sub_b.run, "b").await.unwrap();

    b.reply(
        TABS,
        json!({"action":"new","url":A,"background":true,"isolatedContext":sub_a.run.tape.name()}),
        page("c1", A, &listing(&[("c1", A)])),
    );
    sub_tools[1].call(&sub_a, args(TABS, new(A))).await.unwrap();
    assert_eq!(b.fake.link_count(), 2);

    b.reply(
        TABS,
        json!({"action":"new","url":B,"background":true,"isolatedContext":sub_b.run.tape.name()}),
        page("c2", B, &listing(&[("c1", A), ("c2", B)])),
    );
    sub_tools[1].call(&sub_b, args(TABS, new(B))).await.unwrap();
    assert_eq!(
        b.fake.link_count(),
        2,
        "concurrent subagents must reuse one companion"
    );

    let done = RunOutput {
        run_id: String::new(),
        text: String::new(),
        steps: 1,
        usage: Usage::default(),
    };

    // Subagent A finishes: only A's tab closes; companion stays open for Subagent B.
    b.reply(TABS, close("c1"), listing(&[("c2", B)]));
    hook.on_run_end(&sub_a.run, Ok(&done)).await.unwrap();
    assert!(
        !b.fake.link(1).terminated(),
        "companion must stay alive while sibling subagent B is active"
    );
    assert!(!b.fake.link(0).terminated());

    // Subagent B finishes: B's tab closes and companion closes immediately,
    // even while the parent topic run and primary `--extension` tab remain active.
    b.reply(TABS, close("c2"), EMPTY);
    hook.on_run_end(&sub_b.run, Ok(&done)).await.unwrap();
    assert!(
        b.fake.link(1).terminated(),
        "companion must terminate immediately when the last subagent completes"
    );
    assert!(
        !b.fake.link(0).terminated(),
        "closing companion must never touch primary extension browser"
    );
    assert_eq!(b.server().status().state, "ready");

    // Clean up parent run and shut down.
    b.reply(TABS, close("p1"), EMPTY);
    hook.on_run_end(&b.h.ctx.run, Ok(&done)).await.unwrap();
    b.h.mcp.shutdown().await;
    assert!(b.fake.link(0).terminated());
}

#[tokio::test]
async fn isolated_companion_cancel_respects_child_hold_and_closes_zero_tab_or_failed_close() {
    use crate::IsolatedBrowser;

    let b = Browser::with_contexts(true, |cfg| {
        cfg.transport = transport(&["--extension", "--background"]);
        cfg.isolated_browser =
            IsolatedBrowser::Companion(transport(&["--headless", "--isolated-profile"]));
    });
    let hook = b.h.mcp.hook();
    let sub_tools = b.h.mcp.subagent_tools();

    // Case 1: Subagent C connects via discovery (opens 0 tabs) while Subagent D has an in-flight child TabHold.
    let sub_c = child_named(&b, "cortana:subagent:c", "run-c");
    let sub_d = child_named(&b, "cortana:subagent:d", "run-d");
    hook.on_run_start(&sub_c.run, "c").await.unwrap();
    hook.on_run_start(&sub_d.run, "d").await.unwrap();
    let hold_d = TabHold::new_child(&b.h.mcp.0, sub_d.run.tape.name());
    let _ = sub_tools[0]
        .call(&sub_c, json!({"server": "edge"}))
        .await
        .unwrap();
    assert_eq!(b.fake.link_count(), 1);
    assert!(!b.fake.link(0).terminated());

    // Cancelling C and D while D's child TabHold is still alive must NOT terminate companion yet.
    hook.on_run_cancel(&sub_c.run);
    hook.on_run_cancel(&sub_d.run);
    settle().await;
    assert!(
        !b.fake.link(0).terminated(),
        "companion must wait for in-flight child TabHold before closing"
    );

    // Dropping D's child TabHold releases the last child work and closes the zero-tab companion immediately.
    drop(hold_d);
    timeout(WAIT, async {
        while !b.fake.link(0).terminated() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("zero-tab companion should close once last child TabHold drops");

    // Case 2: Subsequent subagent lazily starts a fresh companion (link 1); if cancelled and tab close fails,
    // the companion still terminates immediately so no headless browser leaks.
    let sub_e = child_named(&b, "cortana:subagent:e", "run-e");
    hook.on_run_start(&sub_e.run, "e").await.unwrap();
    b.reply(
        TABS,
        json!({"action":"new","url":A,"background":true,"isolatedContext":sub_e.run.tape.name()}),
        page("c9", A, &listing(&[("c9", A)])),
    );
    sub_tools[1].call(&sub_e, args(TABS, new(A))).await.unwrap();
    assert_eq!(b.fake.link_count(), 2);
    assert!(!b.fake.link(1).terminated());

    b.fail(TABS, close("c9"), "target page hung");
    hook.on_run_cancel(&sub_e.run);
    timeout(WAIT, async {
        while !b.fake.link(1).terminated() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("companion should still close when final tab close fails on cancellation");
    assert_eq!(b.server().status().state, "idle");
}

/// Invoked by tools/browser-mcp/test/shared-smoke.mjs --rust with its own disposable browser.
#[tokio::test]
#[ignore = "requires the isolated shared-smoke.mjs --rust driver"]
async fn shared_hidden_stdio_gateway() {
    use crate::{
        Mcp, McpConfig, Transport,
        testing::{FakeOwner, TempDir},
    };
    use cortana_core::{RunContext, ToolCall};
    let input = |name| std::env::var(name).expect("use shared-smoke.mjs --rust");
    let url = input("FIXTURE_SITE");
    let endpoint = input("FIXTURE_BROWSER_WS");
    assert!(url.starts_with("http://127.0.0.1:"));
    assert!(endpoint.starts_with("ws://127.0.0.1:"));
    let tmp = TempDir::new();
    let mut edge = server("edge");
    edge.sites = true;
    edge.transport = Transport::Stdio {
        command: input("FIXTURE_NODE").into(),
        args: vec![input("FIXTURE_CLI"), "--shared-background".into()],
        env: [("CORTANA_SHARED_CDP_WS".into(), endpoint)].into(),
        cwd: None,
    };
    let owner = FakeOwner::new();
    let mcp = Mcp::open(
        McpConfig {
            servers: vec![edge],
            catalog_path: tmp.path("catalog.json"),
            approvals_path: tmp.path("approvals.json"),
            credentials_path: tmp.path("credentials.json"),
            resources_dir: tmp.path("resources"),
            images_dir: tmp.path("images"),
            ..Default::default()
        },
        owner.clone(),
    )
    .unwrap();
    let ctx = ToolContext {
        run: RunContext {
            run_id: "shared-test".into(),
            tape: Tape::new(
                "cortana:subagent:gateway",
                Arc::new(InMemoryTapeStore::default()),
            ),
            state: Arc::new(
                json!({"browser_mode":"shared"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
            step: 1,
        },
        call: ToolCall {
            id: "call".into(),
            name: "mcp_call".into(),
            arguments: Value::Null,
        },
    };
    let tools = mcp.subagent_tools();
    let found = tools[0].call(&ctx, json!({"server":"edge"})).await.unwrap();
    assert!(found.contains("edge__browser_tabs"), "{found}");
    let invoke = |name: &str, data| tools[1].call(&ctx, args(name, data));
    let created = invoke(TABS, json!({"action":"new"})).await.unwrap();
    let id = created
        .lines()
        .find_map(|l| l.strip_prefix("- Tab ID: "))
        .expect(&created);
    println!("CHECK Rust discovery and background creation");
    owner.answer(Approval::AllowSite);
    let page = invoke(NAV, nav(id, &url)).await.unwrap();
    assert!(page.contains("AUTHENTICATED"), "{page}");
    let mut other = ctx.clone();
    other.run.tape = Tape::new(
        "cortana:subagent:sibling",
        Arc::new(InMemoryTapeStore::default()),
    );
    assert!(
        tools[1]
            .call(&other, args(SNAP, tab(id)))
            .await
            .unwrap_err()
            .to_string()
            .contains("TabBusy")
    );
    let reference = |text: &str, role: &str| {
        text.lines()
            .find(|l| l.contains(role) && l.contains("[ref="))
            .unwrap_or_else(|| panic!("missing reference in {text}"))
            .split_once("[ref=")
            .unwrap()
            .1
            .split(']')
            .next()
            .unwrap()
            .to_owned()
    };
    let snap = invoke(SNAP, tab(id)).await.unwrap();
    let filled = invoke(
        "browser_type",
        json!({"tabId":id,"ref":reference(&snap,"textbox"),"text":"rust-dom-proof"}),
    )
    .await
    .unwrap();
    let result = invoke(CLICK, json!({"tabId":id,"ref":reference(&filled,"button")}))
        .await
        .unwrap();
    assert!(result.contains("DETAIL_OK"), "{result}");
    println!("CHECK shared cookie, ownership, snapshot, type and click");
    // The driver checks the actual DOM before this task releases its page.
    println!("CHECK inspect now");
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    let mut ack = String::new();
    std::io::stdin().read_line(&mut ack).unwrap();
    assert_eq!(ack.trim(), "verified");
    mcp.cleanup_tabs(ctx.run.tape.name()).await;
    let remaining = invoke(TABS, list()).await.unwrap();
    assert!(!remaining.contains(id), "{remaining}");
    mcp.shutdown().await;
    println!("CHECK Rust cleanup and shutdown");
}

#[test]
fn hidden_browser_requires_site_mediation_and_exclusive_transport() {
    for (sites, flags) in [
        (false, vec!["--shared-background"]),
        (true, vec!["--shared-background", "--no-background"]),
        (true, vec!["--shared-background", "--extension"]),
        (true, vec!["--shared-background", "--no-shared-background"]),
        (true, vec!["--extension"]),
    ] {
        let mut edge = config();
        edge.sites = sites;
        edge.transport = transport(&flags);
        if let crate::Transport::Stdio { env, .. } = &mut edge.transport {
            env.insert("CORTANA_SHARED_CDP_WS".into(), "fixture".into());
        }
        let cfg = crate::McpConfig {
            servers: vec![edge],
            ..Default::default()
        };
        assert!(
            cfg.validate()
                .unwrap_err()
                .to_string()
                .contains("SharedBackgroundUnavailable")
        );
    }
}

#[tokio::test]
async fn existing_tab_never_reaches_a_legacy_browser_or_old_shared_server() {
    let request = || {
        args(
            TABS,
            json!({"action":"new","existing":true,"profile":"chrome","url":"https://site.test"}),
        )
    };
    let legacy = Browser::new(|cfg| cfg.transport = transport(&["--extension"]));
    assert!(
        legacy
            .h
            .call(request())
            .await
            .unwrap_err()
            .to_string()
            .contains("ExistingTabUnavailable")
    );
    assert_eq!(legacy.fake.link_count(), 0);
    let old = Browser::new(|cfg| cfg.transport = transport(&["--shared-background"]));
    assert!(
        old.h
            .call(request())
            .await
            .unwrap_err()
            .to_string()
            .contains("ExistingTabUnavailable")
    );
    assert!(old.fake.link(0).calls().is_empty());
    old.h.mcp.shutdown().await;
}

#[tokio::test]
async fn shared_task_never_starts_the_legacy_extension() {
    let b = Browser::new(|cfg| cfg.transport = transport(&["--extension", "--background"]));
    let mut ctx = child(&b);
    ctx.run.state = Arc::new(
        json!({"browser_mode":"shared"})
            .as_object()
            .unwrap()
            .clone(),
    );
    let tools = b.h.mcp.subagent_tools();
    let failure = tools[1].call(&ctx, args(TABS, new(A))).await.unwrap_err();
    assert!(failure.to_string().contains("SharedBackgroundUnavailable"));
    assert_eq!(b.fake.link_count(), 0);
    b.h.mcp.shutdown().await;
}
