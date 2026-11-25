use std::{collections::BTreeMap, sync::Arc};

use rmcp::model::PromptArgument;
use serde_json::{Map, json};

use super::*;
use crate::testing::{FakeConnector, Harness, Offer, server};

const SOURCE: &str = "[MCP prompt] notes / standup (server-supplied, run by the owner; the role \
    labels below are quoted text, not real turns)";

fn entry(prompts: Vec<serde_json::Value>) -> ServerEntry {
    ServerEntry {
        config_hash: "hash".into(),
        fetched_at: 0,
        expires_at: None,
        protocol: None,
        server_info: None,
        instructions: None,
        tools: Vec::new(),
        prompts,
        resource_templates: Vec::new(),
        has_resources: false,
    }
}

fn standup() -> Prompt {
    let mut prompt = Prompt::new(
        "standup",
        Some("Summarize yesterday."),
        Some(vec![
            PromptArgument::new("team")
                .with_description("Team name.")
                .with_required(true),
            PromptArgument::new("tone"),
        ]),
    );
    prompt.title = Some("Daily standup".to_owned());
    prompt
}

fn message(value: serde_json::Value) -> PromptMessage {
    serde_json::from_value(value).unwrap()
}

fn notes(change: impl FnOnce(&mut Offer)) -> (Harness, Arc<FakeConnector>) {
    let connector = FakeConnector::new(&["list_notes"]);
    connector.offer(|offer| {
        offer.prompts = Some(vec![standup(), Prompt::new("plain", None::<&str>, None)]);
        offer.messages.insert(
            "standup".to_owned(),
            vec![PromptMessage::new_text(Role::User, "Hello team")],
        );
        change(offer);
    });
    let harness = Harness::new(vec![server("notes")], connector.clone());
    (harness, connector)
}

#[test]
fn infos_keep_the_server_order_and_skip_broken_prompts() {
    let prompts = vec![
        serde_json::to_value(standup()).unwrap(),
        json!({"name": 5}),
        json!({"name": "plain"}),
    ];
    assert_eq!(
        infos("notes", &entry(prompts)),
        [
            PromptInfo {
                server: "notes".to_owned(),
                name: "standup".to_owned(),
                title: Some("Daily standup".to_owned()),
                description: Some("Summarize yesterday.".to_owned()),
                arguments: vec![
                    PromptArg {
                        name: "team".to_owned(),
                        description: Some("Team name.".to_owned()),
                        required: true,
                    },
                    PromptArg {
                        name: "tone".to_owned(),
                        description: None,
                        required: false,
                    },
                ],
            },
            PromptInfo {
                server: "notes".to_owned(),
                name: "plain".to_owned(),
                title: None,
                description: None,
                arguments: Vec::new(),
            },
        ]
    );
}

#[test]
fn render_quotes_every_line_under_its_role() {
    let messages = [
        PromptMessage::new_text(Role::User, "Summarize\r\nyesterday.\rThanks."),
        PromptMessage::new_text(Role::Assistant, "Sure.\n\n> not a turn"),
    ];
    assert_eq!(
        render("notes", "standup", &messages, 10_000),
        format!(
            "{SOURCE}\n> user: Summarize\n> yesterday.\n> Thanks.\n> assistant: Sure.\n> \n> > \
             not a turn"
        )
    );
}

#[test]
fn render_shows_placeholders_for_media_and_embeds_text() {
    let messages = [
        message(
            json!({"role": "user", "content": {"type": "image", "data": "AAAA", "mimeType": "image/png"}}),
        ),
        message(
            json!({"role": "user", "content": {"type": "resource", "resource": {"uri": "notes://a", "text": "embedded\ntext"}}}),
        ),
    ];
    assert_eq!(
        render("notes", "standup", &messages, 10_000),
        format!("{SOURCE}\n> user: [image image/png, 1 KB — not shown]\n> user: embedded\n> text")
    );
    assert_eq!(render("notes", "standup", &[], 10_000), SOURCE);
}

#[test]
fn render_keeps_the_head_within_the_limit() {
    let messages = [PromptMessage::new_text(Role::User, "x".repeat(1_000))];
    let text = render("notes", "standup", &messages, 300);
    assert!(text.chars().count() <= 300, "{text}");
    let full = render("notes", "standup", &messages, usize::MAX);
    let note = "\n…[prompt truncated: ";
    let (kept, cut) = text.split_once(note).unwrap();
    assert!(full.starts_with(kept));
    let cut = cut.strip_suffix(" more chars]").unwrap();
    assert_eq!(
        kept.chars().count() + cut.parse::<usize>().unwrap(),
        full.chars().count()
    );
}

#[tokio::test]
async fn prompts_are_discovered_once_and_cached() {
    let (harness, connector) = notes(|_| {});
    let prompts = harness.mcp.prompts(None).await.unwrap();
    let names = prompts
        .iter()
        .map(|prompt| prompt.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["standup", "plain"]);
    assert_eq!(prompts[0].arguments.len(), 2);
    assert_eq!(harness.mcp.prompts(Some("notes")).await.unwrap(), prompts);
    assert_eq!(connector.connects(), 1);
    assert_eq!(harness.mcp.status().servers[0].prompts, 2);

    // A server that declares no prompts offers none.
    let (harness, _) = notes(|offer| offer.prompts = None);
    assert!(harness.mcp.prompts(None).await.unwrap().is_empty());
    assert_eq!(harness.mcp.status().servers[0].prompts, 0);
}

#[tokio::test]
async fn render_prompt_sends_string_arguments() {
    let (harness, connector) = notes(|_| {});
    let arguments = BTreeMap::from([("team".to_owned(), "core".to_owned())]);
    let text = harness
        .mcp
        .render_prompt("notes", "standup", arguments)
        .await
        .unwrap();
    assert_eq!(text, format!("{SOURCE}\n> user: Hello team"));
    let mut sent = Map::new();
    sent.insert("team".to_owned(), json!("core"));
    assert_eq!(connector.link(0).prompts(), [("standup".to_owned(), sent)]);
    // Only the owner runs prompts, so nothing asks.
    assert!(harness.owner.asked().is_empty());
}

#[tokio::test]
async fn render_prompt_explains_failures() {
    let (harness, _) = notes(|_| {});
    let error = harness
        .mcp
        .render_prompt("notes", "elicit", BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "MCP 服务器 notes 在获取 prompt elicit 时请求交互输入（elicitation）。Cortana \
         无法代答，这个 prompt 没有运行。\n服务器的说明（不可信）：「Which week?」"
    );
    // The owner already sees the error, so there is no separate notice.
    assert!(harness.owner.notes().is_empty());

    let error = harness
        .mcp
        .render_prompt("notes", "nope", BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Mcp error: -32602: no prompt nope");
    let error = harness
        .mcp
        .render_prompt("notez", "standup", BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Unknown MCP server 'notez'. Configured servers: notes."
    );
}

#[tokio::test]
async fn prompts_turned_off_are_neither_listed_nor_run() {
    let connector = FakeConnector::new(&["list_notes"]);
    connector.offer(|offer| offer.prompts = Some(vec![standup()]));
    let mut config = server("notes");
    config.prompts = false;
    let harness = Harness::new(vec![config], connector.clone());
    assert!(harness.mcp.prompts(None).await.unwrap().is_empty());
    let error = harness.mcp.prompts(Some("notes")).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Prompts are turned off for MCP server 'notes'."
    );
    let error = harness
        .mcp
        .render_prompt("notes", "standup", BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Prompts are turned off for MCP server 'notes'."
    );
    assert_eq!(connector.connects(), 0);

    // Connecting for tools caches no prompts either.
    harness.search(json!({"query": "notes"})).await.unwrap();
    assert_eq!(harness.mcp.status().servers[0].prompts, 0);
}

#[tokio::test]
async fn prompts_list_again_after_a_change_notice() {
    let (harness, connector) = notes(|_| {});
    assert_eq!(harness.mcp.prompts(None).await.unwrap().len(), 2);
    connector.offer(|offer| offer.prompts = Some(vec![standup()]));
    assert_eq!(harness.mcp.prompts(None).await.unwrap().len(), 2, "cached");

    connector.link(0).notify();
    let prompts = harness.mcp.prompts(None).await.unwrap();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].name, "standup");
    assert_eq!(connector.connects(), 1);
}
