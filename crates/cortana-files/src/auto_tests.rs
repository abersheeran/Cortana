use cortana_core::{AssistantMessage, BoxError, Delta, LlmResponse, Message, ToolResult};

use super::*;

struct Judge {
    answer: Result<&'static str, &'static str>,
    wait: Duration,
    requests: Mutex<Vec<LlmRequest>>,
}

impl Judge {
    fn reply(answer: &'static str) -> Arc<Self> {
        Self::with_delay(Ok(answer), Duration::ZERO)
    }

    fn with_delay(answer: Result<&'static str, &'static str>, wait: Duration) -> Arc<Self> {
        Arc::new(Self {
            answer,
            wait,
            requests: Mutex::default(),
        })
    }
}

#[async_trait]
impl Model for Judge {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        self.requests.lock().unwrap().push(request.clone());
        if !self.wait.is_zero() {
            tokio::time::sleep(self.wait).await;
        }
        Ok(LlmResponse {
            message: AssistantMessage {
                content: self.answer?.into(),
                provider_data: Some(json!({"reasoning_content":"EXCLUDE_FAST_REASONING"})),
                ..Default::default()
            },
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn auto_allows_writes_and_review_allows_edits_using_the_identical_prefix() {
    let mut fixture = Fixture::new();
    let path = fixture.dir.0.join("notes.txt");
    let fast = Judge::reply(" `Allow.` ");
    let review = Judge::reply(r#"{"decision":"allow","reason":"RAW_REVIEW_RESULT"}"#);
    fixture.config.judge = Some(AutoJudge::two_stage(fast.clone(), review.clone()));
    fixture.write(&path, "FIRST_DRAFT\n").await.unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "FIRST_DRAFT\n");
    assert_eq!(fast.requests.lock().unwrap().len(), 1);
    assert!(review.requests.lock().unwrap().is_empty());
    {
        let requests = fast.requests.lock().unwrap();
        let Message::User(payload) = &requests[0].messages[0] else {
            panic!("expected JSON")
        };
        let data: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(data["overwrites_existing"], false);
        assert!(data.get("resolved_path").is_none());
        assert_eq!(data["content_preview"], "FIRST_DRAFT\n");
    }

    let fast = Judge::reply(" `Ask.` ");
    fixture.config.judge = Some(AutoJudge::two_stage(fast.clone(), review.clone()));
    fixture
        .edit(&path, "FIRST_DRAFT", "FINAL_DRAFT", false)
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "FINAL_DRAFT\n");
    assert!(fixture.owner.asked.lock().unwrap().is_empty());
    let events = fixture.events("file").await;
    assert_eq!(events[0]["auto"], "allow");
    assert_eq!(events[1]["auto"], "allow_reviewed");
    assert!(events.iter().all(|event| event["basis"] == "auto"));
    let audit = serde_json::to_string(&events).unwrap();
    for excluded in ["FIRST_DRAFT", "FINAL_DRAFT", "RAW_REVIEW_RESULT"] {
        assert!(!audit.contains(excluded));
    }
    let fast = fast.requests.lock().unwrap();
    let review = review.requests.lock().unwrap();
    assert_eq!(fast[0].system, review[0].system);
    assert_eq!(fast[0].messages, review[0].messages[..1]);
    assert!(
        matches!(&review[0].messages[1], Message::Assistant(m) if m.content == "ask" && m.provider_data.is_none())
    );
    assert!(matches!(&review[0].messages[2], Message::User(text) if text.contains("Re-evaluate")));
    assert!(review[0].tools.is_empty());
}

#[tokio::test]
async fn ask_and_failures_escalate_without_exposing_raw_model_output_or_writing() {
    let mut fixture = Fixture::new();
    let path = fixture.dir.0.join("draft");
    let ask = Judge::reply("ask");
    let offline = Judge::with_delay(Err("SECRET_MODEL_ERROR"), Duration::ZERO);
    let long = "猫".repeat(180);
    assert_eq!(sanitize_review_reason(&long).unwrap().chars().count(), 160);
    assert_eq!(sanitize_review_reason(" \u{202e} \t "), None);
    for (judge, expected, outcome) in [
        (
            AutoJudge::single(ask.clone()),
            Escalation::Judge { reason: None },
            "ask",
        ),
        (
            AutoJudge::two_stage(
                ask.clone(),
                Judge::reply(r#"{"decision":"ask","reason":" Sc\u200bope\n unclear. "}"#),
            ),
            Escalation::Judge {
                reason: Some("Scope unclear.".into()),
            },
            "ask",
        ),
        (
            AutoJudge::single(Judge::reply("allow or ask")),
            Escalation::Failed,
            "invalid",
        ),
        (
            AutoJudge::single(offline.clone()),
            Escalation::Failed,
            "error",
        ),
        (
            AutoJudge::two_stage(ask.clone(), Judge::reply("invalid review")),
            Escalation::Judge { reason: None },
            "ask",
        ),
        (
            AutoJudge::two_stage(ask.clone(), offline),
            Escalation::Judge { reason: None },
            "ask",
        ),
    ] {
        fixture.config.judge = Some(judge);
        assert!(fixture.write(&path, "unapproved").await.is_err());
        assert!(!path.exists());
        {
            let asked = fixture.owner.asked.lock().unwrap();
            assert_eq!(asked.last().unwrap().escalation, Some(expected));
        }
        let events = fixture.events("file").await;
        let last = events.last().unwrap();
        assert_eq!(last["auto"], outcome);
        assert_eq!(last["basis"], "denied");
        assert!(!last.to_string().contains("SECRET_MODEL_ERROR"));
    }
}

#[tokio::test(start_paused = true)]
async fn files_share_the_sixty_second_deadline_across_judges() {
    let mut fixture = Fixture::new();
    let path = fixture.dir.0.join("draft");
    let slow_fast = Judge::with_delay(Ok("allow"), Duration::from_secs(65));
    fixture.config.judge = Some(AutoJudge::single(slow_fast));
    let before = tokio::time::Instant::now();
    assert!(fixture.write(&path, "unapproved").await.is_err());
    assert_eq!(before.elapsed(), Duration::from_secs(60));
    assert_eq!(fixture.events("file").await[0]["auto"], "timeout");
    assert_eq!(
        fixture.owner.asked.lock().unwrap()[0].escalation,
        Some(Escalation::Failed)
    );

    let fast = Judge::with_delay(Ok("ask"), Duration::from_secs(35));
    let review = Judge::with_delay(
        Ok(r#"{"decision":"allow","reason":"too late"}"#),
        Duration::from_secs(30),
    );
    fixture.config.judge = Some(AutoJudge::two_stage(fast, review.clone()));
    let before = tokio::time::Instant::now();
    assert!(fixture.write(&path, "unapproved").await.is_err());
    assert_eq!(before.elapsed(), Duration::from_secs(60));
    assert_eq!(review.requests.lock().unwrap().len(), 1);
    assert_eq!(fixture.events("file").await[1]["auto"], "ask");
    assert_eq!(
        fixture.owner.asked.lock().unwrap()[1].escalation,
        Some(Escalation::Judge { reason: None })
    );
    assert!(!path.exists());
}

#[tokio::test]
async fn topic_grants_precede_judges_and_never_cover_protected_hidden_or_unresolved_paths() {
    for mode in [ApprovalMode::Auto, ApprovalMode::Ask] {
        let mut fixture = Fixture::new();
        let judge = Judge::reply("allow");
        fixture.config.approval = mode;
        fixture.config.judge = Some(AutoJudge::single(judge.clone()));
        Arc::get_mut(&mut fixture.owner).unwrap().topic_allowed = true;
        let ordinary = fixture.dir.write("working", "old");
        let protected = fixture.dir.write("config/settings", "original");
        fixture
            .config
            .protected_paths
            .push(fixture.dir.0.join("config"));
        let alias = fixture.dir.0.join("innocent");
        symlink(&protected, &alias).unwrap();
        let dangling = fixture.dir.0.join("dangling");
        symlink(fixture.dir.0.join("missing"), &dangling).unwrap();
        let hidden = fixture.dir.0.join(".\u{200b}draft");
        fixture.edit(&ordinary, "old", "new", false).await.unwrap();
        for path in [
            &protected,
            &alias,
            &fixture.dir.0.join(".env"),
            &hidden,
            &dangling,
        ] {
            assert!(fixture.write(path, "no write").await.is_err(), "{path:?}");
        }
        assert_eq!(fs::read_to_string(&ordinary).unwrap(), "new");
        assert_eq!(fs::read_to_string(&protected).unwrap(), "original");
        assert_eq!(fixture.owner.topic_checks.load(Ordering::Relaxed), 1);
        assert!(judge.requests.lock().unwrap().is_empty());
        {
            let asked = fixture.owner.asked.lock().unwrap();
            assert_eq!(asked.len(), 5);
            assert!(
                asked
                    .iter()
                    .all(|request| !request.topic_allowable && request.escalation.is_none())
            );
        }
        let events = fixture.events("file").await;
        assert_eq!(events[0]["basis"], "owner_topic");
        assert!(events.iter().all(|event| event.get("auto").is_none()));
    }
}

#[tokio::test]
async fn judge_payload_contains_only_owner_notes_and_prior_call_summaries_after_anchor() {
    let fixture = Fixture::new();
    let path = fixture.dir.write("draft", "EXCLUDE_EXISTING_CONTENT");
    let alias = fixture.dir.0.join("alias");
    symlink(&path, &alias).unwrap();
    let mut run = run_context(&fixture.tape);
    run.state = Arc::new(serde_json::Map::from_iter([(
        "cortana.live.task".into(),
        json!(1),
    )]));
    let current = ToolCall {
        id: "current".into(),
        name: "file_edit".into(),
        arguments: json!({"path":alias}),
    };
    let tape = &run.tape;
    let owner = |text: &str| EntryKind::Message(Message::User(text.into()));
    tape.append(owner("EXCLUDE_BEFORE_TOPIC"), Value::Null)
        .await
        .unwrap();
    tape.handoff("topic", json!({"goal":"EXCLUDE_LEGACY_STATE"}))
        .await
        .unwrap();
    tape.append(owner("EXCLUDE_BEFORE_TAIL"), Value::Null)
        .await
        .unwrap();
    let keep = tape
        .append(owner("Keep working on the draft."), Value::Null)
        .await
        .unwrap()
        .id;
    tape.handoff(
        "compact",
        json!({"v":2, "pinned":{
        "goal":"Revise the draft", "directives":[{"text":"Keep the headings"}],
        "facts":["EXCLUDE_FACT"]
    }, "progress":"EXCLUDE_SUMMARY", "coverage":{"tail_from_id":keep}}),
    )
    .await
    .unwrap();
    tape.append(owner("Update the draft."), Value::Null)
        .await
        .unwrap();
    tape.append(
        owner("EXCLUDE_RESULT_BODY"),
        json!({"source":"approval", "owner_note":"Use plain text\nPreserve headings"}),
    )
    .await
    .unwrap();
    tape.append(
        EntryKind::Message(Message::Tool(ToolResult {
            call_id: "earlier-id".into(),
            name: "shell".into(),
            content: "EXCLUDE_TOOL_OUTPUT".into(),
            is_error: false,
            images: Vec::new(),
        })),
        Value::Null,
    )
    .await
    .unwrap();
    tape.append(
        EntryKind::Message(Message::Assistant(AssistantMessage {
            content: "EXCLUDE_ASSISTANT".into(),
            provider_data: Some(json!({"reasoning_content":"EXCLUDE_REASONING"})),
            tool_calls: vec![
                ToolCall {
                    id: "earlier-id".into(),
                    name: "file_write".into(),
                    arguments: json!({"path":path,"content":"EXCLUDE_PRIOR_CONTENT"}),
                },
                current.clone(),
                ToolCall {
                    id: "later".into(),
                    name: "file_read".into(),
                    arguments: json!({"path":"EXCLUDE_LATER"}),
                },
            ],
        })),
        Value::Null,
    )
    .await
    .unwrap();
    let ctx = ToolContext { run, call: current };
    let large = format!("head{}tail", "语".repeat(2_100));
    let action = FileAction::Edit {
        old_text: &large,
        new_text: "new\ntext",
        replace_all: true,
    };
    let payload = crate::judge_context::payload(
        &ctx,
        alias.to_str().unwrap(),
        path.to_str().unwrap(),
        action,
    )
    .await
    .unwrap();
    assert!(!payload.contains("EXCLUDE_"), "{payload}");
    let keys = [
        "is_background_task",
        "owner_goal",
        "owner_directives",
        "owner_messages",
        "recent_actions",
        "action",
        "path",
        "resolved_path",
        "bytes",
        "lines",
        "replace_all",
        "old_preview",
        "new_preview",
    ];
    let mut offset = 0;
    for key in keys {
        // A previous action can itself contain an argument named path.
        offset += payload[offset..].find(&format!("\"{key}\":")).unwrap() + key.len() + 3;
    }
    let data: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(data["owner_goal"], "Revise the draft");
    assert_eq!(data["owner_directives"], json!(["Keep the headings"]));
    assert_eq!(
        data["owner_messages"],
        json!([
            "Keep working on the draft.",
            "Update the draft.",
            "Use plain text\nPreserve headings"
        ])
    );
    assert_eq!(data["recent_actions"][0]["tool"], "file_write");
    assert_eq!(data["recent_actions"].as_array().unwrap().len(), 1);
    assert_eq!(data["resolved_path"], json!(&path));
    assert_eq!(data["bytes"], 8);
    assert_eq!(data["lines"], 2);
    assert_eq!(data["replace_all"], true);
    let preview = data["old_preview"].as_str().unwrap();
    assert!(preview.starts_with("head") && preview.ends_with("tail"));
    assert_eq!(preview.chars().count(), 1_000);
    assert!(data.get("overwrites_existing").is_none());

    let payload = crate::judge_context::payload(
        &ctx,
        path.to_str().unwrap(),
        path.to_str().unwrap(),
        FileAction::Write { content: &large },
    )
    .await
    .unwrap();
    let data: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(data["overwrites_existing"], true);
    assert_eq!(
        data["content_preview"].as_str().unwrap().chars().count(),
        2_000
    );
}
