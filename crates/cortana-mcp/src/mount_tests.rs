use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use cortana_core::{
    BoxError, EntryKind, InMemoryTapeStore, RunContext, RunOutput, Tape, TapeEntry, TapeStore,
    Usage,
};
use rmcp::model::Tool as McpTool;
use serde_json::{Value, json};

use super::*;
use crate::{
    config::{ApprovalDefault, McpConfig, ServerConfig},
    policy::Approval,
    testing::{FakeConnector, Harness, Routes, server},
};

const NOTE: &str = "From the next step, call it directly.";

fn mounted_note(id: &str) -> String {
    format!("Loaded for the current context: {id}. {NOTE}")
}

/// A `github` server whose calls run without asking, offering `tools`, with `mount` set.
fn allowing(mount: bool, tools: &[&'static str]) -> (Harness, Arc<FakeConnector>) {
    allowing_with(mount, tools, |_| {})
}

fn allowing_with(
    mount: bool,
    tools: &[&'static str],
    edit: impl FnOnce(&mut McpConfig),
) -> (Harness, Arc<FakeConnector>) {
    let connector = FakeConnector::new(tools);
    let harness = Harness::with_config(vec![github(mount)], connector.clone(), edit);
    (harness, connector)
}

fn github(mount: bool) -> ServerConfig {
    let mut config = server("github");
    config.policy.approval = ApprovalDefault::Allow;
    config.mount = mount;
    config
}

async fn call(harness: &Harness, id: &str) -> Result<String, String> {
    harness.call(json!({"name": id})).await
}

/// The harness run as another run on the same tape.
fn run_as(harness: &Harness, run_id: &str) -> RunContext {
    RunContext {
        run_id: run_id.to_owned(),
        ..harness.ctx.run.clone()
    }
}

/// The tools the source gives `run`.
async fn step(harness: &Harness, run: &RunContext) -> Vec<Arc<dyn Tool>> {
    harness.mcp.tool_source().tools(run).await.unwrap()
}

async fn step_names(harness: &Harness, run: &RunContext) -> Vec<String> {
    step(harness, run)
        .await
        .iter()
        .map(|tool| tool.spec().name)
        .collect()
}

async fn mounts(harness: &Harness) -> Vec<Value> {
    harness.events(EVENT).await
}

async fn end_run(harness: &Harness, run: &RunContext) {
    let output = RunOutput {
        run_id: run.run_id.clone(),
        text: String::new(),
        steps: 1,
        usage: Usage::default(),
    };
    harness
        .mcp
        .hook()
        .on_run_end(run, Ok(&output))
        .await
        .unwrap();
}

async fn call_native(harness: &Harness, tool: &Arc<dyn Tool>) -> Result<String, String> {
    tool.call(&harness.ctx, json!({}))
        .await
        .map_err(|error| error.to_string())
}

#[tokio::test]
async fn mcp_call_mounts_a_tool_once_the_server_answers() {
    let (harness, _) = allowing(true, &["search", "failing", "invalid"]);
    let text = call(&harness, "github__search").await;
    assert_eq!(
        text,
        Ok(format!("called search\n{}", mounted_note("github__search")))
    );
    assert_eq!(mounts(&harness).await, [json!({"tool": "github__search"})]);
    // A mounted tool is not mounted again, so its result has no note.
    assert_eq!(
        call(&harness, "github__search").await.as_deref(),
        Ok("called search")
    );

    // An error result and refused arguments both reached the server.
    let failing = call(&harness, "github__failing").await.unwrap_err();
    assert_eq!(
        failing,
        format!("boom\n{}", mounted_note("github__failing"))
    );
    let invalid = call(&harness, "github__invalid").await.unwrap_err();
    assert!(
        invalid.starts_with("Mcp error: -32602: bad arguments"),
        "{invalid}"
    );
    assert!(
        invalid.ends_with(&mounted_note("github__invalid")),
        "{invalid}"
    );
    assert_eq!(
        mounts(&harness).await,
        [
            json!({"tool": "github__search"}),
            json!({"tool": "github__failing"}),
            json!({"tool": "github__invalid"}),
        ]
    );
    assert_eq!(
        harness.events("mcp_call").await.len(),
        4,
        "audited as before"
    );
}

#[tokio::test]
async fn calls_that_the_server_never_answered_mount_nothing() {
    let (harness, connector) = allowing(true, &["search", "elicit"]);
    let unknown = call(&harness, "github__missing").await.unwrap_err();
    assert!(
        unknown.starts_with("Unknown tool 'github__missing'"),
        "{unknown}"
    );
    // An input request cannot be answered, so the tool is not mounted either.
    let elicit = call(&harness, "github__elicit").await.unwrap_err();
    assert!(!elicit.contains(NOTE), "{elicit}");

    connector.link(0).lose();
    let lost = call(&harness, "github__search").await.unwrap_err();
    assert!(lost.contains("was lost during the call"), "{lost}");
    connector.fail(Some("spawn failed"));
    let failed = call(&harness, "github__search").await.unwrap_err();
    assert!(!failed.contains(NOTE), "{failed}");
    assert!(mounts(&harness).await.is_empty());
    assert!(step(&harness, &harness.ctx.run).await.is_empty());

    // The owner refusing the call mounts nothing.
    let mut config = server("github");
    config.mount = true;
    let harness = Harness::new(vec![config], FakeConnector::new(&["search"]));
    let denied = call(&harness, "github__search").await.unwrap_err();
    assert_eq!(denied, "The owner denied this call.");
    assert!(mounts(&harness).await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_call_that_timed_out_mounts_nothing() {
    let (harness, _) = allowing(true, &["slow"]);
    harness.search(json!({})).await.unwrap();
    let error = call(&harness, "github__slow").await.unwrap_err();
    assert!(error.contains("timed out"), "{error}");
    assert!(mounts(&harness).await.is_empty());
}

/// Counts the reads of an in-memory store.
#[derive(Default)]
struct CountingStore {
    inner: InMemoryTapeStore,
    reads: AtomicUsize,
}

#[async_trait]
impl TapeStore for CountingStore {
    async fn append(
        &self,
        tape: &str,
        kind: EntryKind,
        meta: Value,
    ) -> Result<TapeEntry, BoxError> {
        self.inner.append(tape, kind, meta).await
    }

    async fn read(&self, tape: &str) -> Result<Vec<TapeEntry>, BoxError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.read(tape).await
    }
}

#[tokio::test]
async fn servers_without_mount_behave_as_before() {
    let (harness, _) = allowing(false, &["search"]);
    assert_eq!(
        call(&harness, "github__search").await.as_deref(),
        Ok("called search")
    );
    assert!(mounts(&harness).await.is_empty());

    // The source neither reads the tape nor adds a tool.
    let store = Arc::new(CountingStore::default());
    let run = RunContext {
        tape: Tape::new("counted", store.clone()),
        ..harness.ctx.run.clone()
    };
    run.tape
        .event(EVENT, json!({"tool": "github__search"}))
        .await
        .unwrap();
    assert!(step(&harness, &run).await.is_empty());
    assert_eq!(store.reads.load(Ordering::SeqCst), 0);
    assert!(harness.mcp.mounted(&run.tape).await.is_empty());
}

#[tokio::test]
async fn only_servers_that_set_mount_mount_their_tools() {
    let mut plain = github(false);
    plain.name = "plain".parse().unwrap();
    let routes = Routes(vec![
        ("plain", FakeConnector::new(&["search"])),
        ("github", FakeConnector::new(&["search"])),
    ]);
    let harness = Harness::new(vec![plain, github(true)], Arc::new(routes));
    assert_eq!(
        call(&harness, "plain__search").await.as_deref(),
        Ok("called search")
    );
    assert!(
        call(&harness, "github__search")
            .await
            .unwrap()
            .ends_with(NOTE)
    );
    assert_eq!(mounts(&harness).await, [json!({"tool": "github__search"})]);
    assert_eq!(
        step_names(&harness, &harness.ctx.run).await,
        ["github__search"]
    );
}

#[tokio::test]
async fn mounted_tools_are_native_and_run_like_mcp_call() {
    let repo = json!({"type": "object", "properties": {"repo": {"type": "string"}}});
    let tools = vec![McpTool::new(
        "create_issue",
        "Create an issue.\n\nIn a repository.",
        repo.as_object().unwrap().clone(),
    )];
    let mut config = server("github");
    config.mount = true;
    let connector = FakeConnector::with_tools(tools);
    let harness = Harness::new(vec![config], connector.clone());
    harness.owner.answer(Approval::Allow);
    let text = harness
        .call(json!({"name": "github__create_issue", "arguments": {"repo": "a/b"}}))
        .await;
    assert!(text.unwrap().ends_with(NOTE));
    assert_eq!(step(&harness, &harness.ctx.run).await.len(), 1);

    let run = run_as(&harness, "next");
    let tools = step(&harness, &run).await;
    let spec = tools[0].spec();
    assert_eq!(spec.name, "github__create_issue");
    assert_eq!(
        spec.description,
        format!(
            "Create an issue. In a repository. {}",
            tools::PENDING_GUIDANCE
        )
    );
    assert_eq!(spec.parameters, repo);

    // A native call asks and is recorded like `mcp_call`, and mounts nothing more.
    let denied = call_native(&harness, &tools[0]).await.unwrap_err();
    assert_eq!(denied, "The owner denied this call.");
    harness.owner.answer(Approval::Allow);
    let text = tools[0]
        .call(&harness.ctx, json!({"repo": "c/d"}))
        .await
        .unwrap();
    assert_eq!(text, "called create_issue");
    assert_eq!(harness.owner.asked(), ["create_issue"; 3]);
    let approvals = harness
        .events("mcp_call")
        .await
        .iter()
        .map(|event| event["approval"].clone())
        .collect::<Vec<_>>();
    assert_eq!(approvals, [json!("owner"), json!("denied"), json!("owner")]);
    assert_eq!(mounts(&harness).await.len(), 1);
}

#[tokio::test]
async fn the_tool_table_grows_only_when_a_tool_is_mounted() {
    let (harness, _) = allowing(true, &["a", "b", "c"]);
    let run = harness.ctx.run.clone();
    assert!(step(&harness, &run).await.is_empty());
    call(&harness, "github__a").await.unwrap();
    let first = step(&harness, &run).await;
    let again = step(&harness, &run).await;
    assert_eq!(names(&first), ["github__a"]);
    assert!(Arc::ptr_eq(&first[0], &again[0]), "the same tool each step");

    // Calls in one step all show up in the next.
    let (b, c) = tokio::join!(call(&harness, "github__b"), call(&harness, "github__c"));
    assert!(b.unwrap().ends_with(NOTE) && c.unwrap().ends_with(NOTE));
    let next = names(&step(&harness, &run).await);
    assert_eq!(next[0], "github__a");
    assert_eq!(next.len(), 3);
}

fn names(tools: &[Arc<dyn Tool>]) -> Vec<String> {
    tools.iter().map(|tool| tool.spec().name).collect()
}

#[tokio::test]
async fn parallel_calls_mount_each_tool_once_within_the_limit() {
    let (harness, _) = allowing_with(true, &["a", "b", "c"], |config| config.max_mounted = 2);
    let results = tokio::join!(
        call(&harness, "github__a"),
        call(&harness, "github__a"),
        call(&harness, "github__b"),
        call(&harness, "github__c"),
    );
    let notes = [results.0, results.1, results.2, results.3]
        .into_iter()
        .map(Result::unwrap)
        .filter(|text| text.contains("Loaded for the current context"))
        .count();
    assert_eq!(notes, 2);
    let mut tools = mounts(&harness)
        .await
        .iter()
        .map(|event| event["tool"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    tools.sort();
    tools.dedup();
    assert_eq!(tools.len(), 2);
}

#[tokio::test]
async fn a_full_topic_keeps_calls_on_mcp_call() {
    let (harness, _) = allowing_with(true, &["a", "b", "c"], |config| config.max_mounted = 2);
    call(&harness, "github__a").await.unwrap();
    call(&harness, "github__b").await.unwrap();
    let text = call(&harness, "github__c").await;
    assert_eq!(
        text,
        Ok(
            "called c\nThe current context already has the maximum of 2 loaded tools. Keep \
            calling github__c with mcp_call."
                .to_owned()
        )
    );
    assert_eq!(mounts(&harness).await.len(), 2);
    assert_eq!(
        step_names(&harness, &harness.ctx.run).await,
        ["github__a", "github__b"]
    );
}

#[tokio::test]
async fn a_new_anchor_starts_the_topic_without_mounts() {
    let (harness, _) = allowing(true, &["a", "b"]);
    call(&harness, "github__a").await.unwrap();
    let tape = &harness.ctx.run.tape;
    assert_eq!(harness.mcp.mounted(tape).await, ["github__a"]);
    end_run(&harness, &harness.ctx.run).await;

    tape.handoff("topic", json!({})).await.unwrap();
    assert!(harness.mcp.mounted(tape).await.is_empty());
    let run = run_as(&harness, "next");
    assert!(step(&harness, &run).await.is_empty());
    // The tool mounts again in the new topic.
    assert!(call(&harness, "github__a").await.unwrap().ends_with(NOTE));
    assert_eq!(mounts(&harness).await.len(), 2);
    assert_eq!(step_names(&harness, &run).await, ["github__a"]);
}

#[tokio::test]
async fn a_run_keeps_its_mounted_tools_until_it_ends() {
    let (harness, connector) = allowing(true, &["a", "b", "c"]);
    let run = harness.ctx.run.clone();
    call(&harness, "github__a").await.unwrap();
    call(&harness, "github__b").await.unwrap();
    let tools = step(&harness, &run).await;
    assert_eq!(names(&tools), ["github__a", "github__b"]);

    // The server drops b, and something writes an anchor mid-run.
    connector.set_tools(&["a", "c"]);
    connector.link(0).notify();
    harness.search(json!({})).await.unwrap();
    run.tape.handoff("compact", json!({})).await.unwrap();
    call(&harness, "github__c").await.unwrap();
    assert_eq!(
        step_names(&harness, &run).await,
        ["github__a", "github__b", "github__c"]
    );
    let gone = call_native(&harness, &tools[1]).await.unwrap_err();
    assert_eq!(
        gone,
        "tool no longer available: MCP server 'github' no longer offers github__b. Do not \
         call it again; find tools with mcp_search."
    );
    assert_eq!(
        call_native(&harness, &tools[0]).await.as_deref(),
        Ok("called a")
    );

    // The next run starts from the topic as the tape records it.
    end_run(&harness, &run).await;
    let next = run_as(&harness, "next");
    assert_eq!(step_names(&harness, &next).await, ["github__c"]);
    // A run that never ended is replaced by the next run on the tape.
    call(&harness, "github__a").await.unwrap();
    let after = run_as(&harness, "after");
    assert_eq!(
        step_names(&harness, &after).await,
        ["github__c", "github__a"]
    );
}

#[tokio::test]
async fn ending_another_run_keeps_the_current_tools() {
    let (harness, _) = allowing(true, &["a"]);
    let run = harness.ctx.run.clone();
    call(&harness, "github__a").await.unwrap();
    let tools = step(&harness, &run).await;
    end_run(&harness, &run_as(&harness, "other")).await;
    let kept = step(&harness, &run).await;
    assert!(Arc::ptr_eq(&tools[0], &kept[0]));
}

#[tokio::test]
async fn a_restart_derives_the_mounts_from_the_tape() {
    let (harness, _) = allowing(true, &["a", "b"]);
    call(&harness, "github__a").await.unwrap();
    harness.mcp.shutdown().await;
    let ctx = harness.ctx.clone();

    let connector = FakeConnector::new(&["a", "b"]);
    let mut reopened = harness.reopen(vec![github(true)], connector.clone());
    reopened.ctx = ctx;
    assert_eq!(
        step_names(&reopened, &run_as(&reopened, "restarted")).await,
        ["github__a"]
    );
    assert_eq!(connector.connects(), 0, "registered from the catalog cache");

    // With mount turned off, the records stay but register nothing.
    let ctx = reopened.ctx.clone();
    let mut off = reopened.reopen(vec![github(false)], connector);
    off.ctx = ctx;
    assert!(step(&off, &run_as(&off, "off")).await.is_empty());
    assert!(off.mcp.mounted(&off.ctx.run.tape).await.is_empty());
}

#[tokio::test]
async fn always_loaded_tools_are_resident_and_never_mounted() {
    let (first, _) = allowing(true, &["pinned", "other"]);
    first.search(json!({})).await.unwrap();
    first.mcp.shutdown().await;
    let mut config = github(true);
    config.always_load = vec!["pinned".to_owned()];
    let harness = first.reopen(vec![config], FakeConnector::new(&["pinned", "other"]));
    let pinned = harness
        .mcp
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "github__pinned")
        .expect("registered by always_load");

    assert_eq!(
        call(&harness, "github__pinned").await.as_deref(),
        Ok("called pinned")
    );
    assert_eq!(
        call_native(&harness, &pinned).await.as_deref(),
        Ok("called pinned")
    );
    assert!(mounts(&harness).await.is_empty());
    assert!(
        call(&harness, "github__other")
            .await
            .unwrap()
            .ends_with(NOTE)
    );

    // A record from before the tool was pinned is skipped as well.
    harness
        .ctx
        .run
        .tape
        .event(EVENT, json!({"tool": "github__pinned"}))
        .await
        .unwrap();
    let run = run_as(&harness, "next");
    assert_eq!(step_names(&harness, &run).await, ["github__other"]);
    assert_eq!(
        harness.mcp.mounted(&harness.ctx.run.tape).await,
        ["github__other"]
    );
}

#[test]
fn the_topic_is_the_mount_events_after_the_last_anchor() {
    let entry = |id: u64, kind: EntryKind| TapeEntry {
        id,
        at: 0,
        kind,
        meta: Value::Null,
    };
    let mount = |id: u64, tool: &str| {
        entry(
            id,
            EntryKind::Event {
                name: EVENT.to_owned(),
                data: json!({"tool": tool}),
            },
        )
    };
    let anchor = entry(
        3,
        EntryKind::Anchor {
            name: "topic".to_owned(),
            state: json!({}),
        },
    );
    let other = entry(
        6,
        EntryKind::Event {
            name: "mcp_call".to_owned(),
            data: json!({"tool": "x__y"}),
        },
    );
    let entries = [
        mount(1, "a__old"),
        mount(2, "a__kept"),
        anchor,
        mount(4, "a__b"),
        mount(5, "a__c"),
        other,
        mount(7, "a__b"),
        mount(8, "a__d"),
    ];
    assert_eq!(topic(&entries), ["a__b", "a__c", "a__d"]);
    assert_eq!(topic(&entries[..2]), ["a__old", "a__kept"]);
    assert!(topic(&[]).is_empty());
}

#[tokio::test]
async fn status_shows_no_mounts_until_the_app_asks() {
    let (harness, _) = allowing(true, &["a"]);
    call(&harness, "github__a").await.unwrap();
    assert!(harness.mcp.status().mounted.is_empty());
    let tape = Tape::new("other", Arc::new(InMemoryTapeStore::default()));
    assert!(harness.mcp.mounted(&tape).await.is_empty());
}
