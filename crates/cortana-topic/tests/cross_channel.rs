use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use cortana_core::{
    AssistantMessage, BoxError, Delta, EntryKind, InMemoryTapeStore, LlmRequest, LlmResponse,
    Message, Model, Tape, TapeEntry, TapeStore,
};
use cortana_topic::{
    ClarificationCandidate, ClarificationResolution, ExternalMatch, JudgeKind, OwnerBinding,
    PendingClarification, RouteHint, RouteOutcome, RouteRequest, TopicWork, Topics, TopicsConfig,
};
use serde_json::{Value, json};

#[derive(Clone)]
struct Script {
    replies: Arc<Mutex<VecDeque<Result<LlmResponse, String>>>>,
    requests: Arc<Mutex<Vec<LlmRequest>>>,
}

impl Script {
    fn new(replies: impl IntoIterator<Item = Result<&'static str, &'static str>>) -> Self {
        Self::responses(replies.into_iter().map(|reply| match reply {
            Ok(text) => Ok(text_response(text, None)),
            Err(err) => Err(err.to_owned()),
        }))
    }

    fn responses(replies: impl IntoIterator<Item = Result<LlmResponse, String>>) -> Self {
        Self {
            replies: Arc::new(Mutex::new(replies.into_iter().collect())),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

fn text_response(text: &str, provider_data: Option<Value>) -> LlmResponse {
    LlmResponse {
        message: AssistantMessage {
            content: text.into(),
            provider_data,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn prob_response(text: &str, p: f64) -> LlmResponse {
    text_response(text, Some(json!({"probabilities": {"continue": p}})))
}

#[async_trait]
impl Model for Script {
    async fn complete(
        &self,
        request: &LlmRequest,
        _on_event: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        self.requests.lock().unwrap().push(request.clone());
        match self.replies.lock().unwrap().pop_front() {
            Some(Ok(response)) => Ok(response),
            Some(Err(err)) => Err(err.into()),
            None => Err("unexpected judge call".into()),
        }
    }
}

/// TapeStore wrapper that can inject deterministic read/append failures on specific tapes.
#[derive(Clone)]
struct FaultStore {
    inner: Arc<InMemoryTapeStore>,
    fail_reads: Arc<Mutex<HashMap<String, usize>>>,
    fail_appends: Arc<Mutex<HashMap<String, usize>>>,
    append_count: Arc<AtomicUsize>,
}

impl FaultStore {
    fn new() -> Self {
        Self {
            inner: Arc::new(InMemoryTapeStore::default()),
            fail_reads: Arc::new(Mutex::new(HashMap::new())),
            fail_appends: Arc::new(Mutex::new(HashMap::new())),
            append_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn fail_next_read(&self, tape: &str, times: usize) {
        self.fail_reads
            .lock()
            .unwrap()
            .insert(tape.to_owned(), times);
    }

    fn fail_next_append(&self, tape: &str, times: usize) {
        self.fail_appends
            .lock()
            .unwrap()
            .insert(tape.to_owned(), times);
    }
}

#[async_trait]
impl TapeStore for FaultStore {
    async fn append(
        &self,
        tape: &str,
        kind: EntryKind,
        meta: Value,
    ) -> Result<TapeEntry, BoxError> {
        let should_fail = {
            let mut map = self.fail_appends.lock().unwrap();
            if let Some(left) = map.get_mut(tape)
                && *left > 0
            {
                *left -= 1;
                true
            } else {
                false
            }
        };
        if should_fail {
            return Err(format!("injected append failure on {tape}").into());
        }
        self.append_count.fetch_add(1, Ordering::SeqCst);
        self.inner.append(tape, kind, meta).await
    }

    async fn read(&self, tape: &str) -> Result<Vec<TapeEntry>, BoxError> {
        let should_fail = {
            let mut map = self.fail_reads.lock().unwrap();
            if let Some(left) = map.get_mut(tape)
                && *left > 0
            {
                *left -= 1;
                true
            } else {
                false
            }
        };
        if should_fail {
            return Err(format!("injected read failure on {tape}").into());
        }
        self.inner.read(tape).await
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn topics_with(store: Arc<dyn TapeStore>, judge: Script, kind: JudgeKind) -> Topics {
    let model: Arc<dyn Model> = Arc::new(judge);
    Topics::new(
        store,
        TopicsConfig::new(model.clone(), kind, model.clone(), model, 4_000),
    )
}

struct DormantSeed<'a> {
    id: u64,
    tape_name: &'a str,
    title: &'a str,
    hours_ago: u64,
    user_text: &'a str,
    summary: Option<&'a str>,
}

async fn seed_dormant_topic(store: &Arc<dyn TapeStore>, space: &str, seed: DormantSeed<'_>) {
    let DormantSeed {
        id,
        tape_name,
        title,
        hours_ago,
        user_text,
        summary,
    } = seed;
    let at = now() - hours_ago * 3_600_000;
    let ledger = Tape::new(format!("{space}~topics"), store.clone());
    ledger
        .event(
            "topic_open",
            json!({"topic": id, "tape": tape_name, "at": at, "fallback_title": title}),
        )
        .await
        .unwrap();
    ledger
        .event("topic_title", json!({"topic": id, "title": title}))
        .await
        .unwrap();
    let tape = Tape::new(tape_name, store.clone());
    if let Some(summary) = summary {
        tape.handoff("summary", json!(summary)).await.unwrap();
    }
    tape.append(
        EntryKind::Message(Message::User(user_text.to_owned())),
        json!({}),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn legacy_migration_is_atomic_crash_safe_concurrent_and_idempotent() {
    let fault = Arc::new(FaultStore::new());
    let store: Arc<dyn TapeStore> = fault.clone();
    let topics = topics_with(store.clone(), Script::new([]), JudgeKind::OpenAi);

    // Seed legacy desktop~topics (IDs 1 and 2) and legacy telegram:1001~topics (colliding IDs 1 and 2, colliding message_id "42").
    let t_now = now();
    let desktop_ledger = Tape::new("desktop~topics", store.clone());
    desktop_ledger
        .event(
            "topic_open",
            json!({"topic": 1, "tape": "desktop", "at": t_now - 2_000, "fallback_title": "PR #42 鉴权"}),
        )
        .await
        .unwrap();
    desktop_ledger
        .event(
            "topic_route",
            json!({"topic": 1, "message": "42", "how": "auto", "at": t_now - 1_500, "text": "desktop msg 42"}),
        )
        .await
        .unwrap();
    desktop_ledger
        .event(
            "topic_open",
            json!({"topic": 2, "tape": "desktop~t2", "at": t_now - 1_000, "fallback_title": "发布检查"}),
        )
        .await
        .unwrap();

    let tg_ledger = Tape::new("telegram:1001~topics", store.clone());
    tg_ledger
        .event(
            "topic_open",
            json!({"topic": 1, "tape": "telegram:1001", "at": t_now - 1_800, "fallback_title": "支付超时"}),
        )
        .await
        .unwrap();
    tg_ledger
        .event(
            "topic_route",
            json!({"topic": 1, "message": "42", "how": "auto", "at": t_now - 1_200, "text": "telegram msg 42"}),
        )
        .await
        .unwrap();
    tg_ledger
        .event(
            "topic_sent",
            json!({"topic": 1, "messages": [901], "at": t_now - 1_100, "trigger_message_id": 42}),
        )
        .await
        .unwrap();
    tg_ledger
        .event(
            "topic_task",
            json!({"topic": 1, "task_id": 7, "trigger_message_id": 42, "at": t_now - 1_050}),
        )
        .await
        .unwrap();

    // Seed original user tapes and snapshot them to verify zero mutation.
    Tape::new("desktop", store.clone())
        .append(
            EntryKind::Message(Message::User("original desktop".into())),
            json!({}),
        )
        .await
        .unwrap();
    Tape::new("telegram:1001", store.clone())
        .append(
            EntryKind::Message(Message::User("original telegram".into())),
            json!({}),
        )
        .await
        .unwrap();
    // Also seed an unregistered pre-existing tape "desktop~t3" to verify collision-free allocation.
    Tape::new("desktop~t3", store.clone())
        .append(
            EntryKind::Message(Message::User("unregistered tape".into())),
            json!({}),
        )
        .await
        .unwrap();

    let orig_desktop_tape = store.read("desktop").await.unwrap();
    let orig_tg_tape = store.read("telegram:1001").await.unwrap();
    let orig_desktop_ledger = store.read("desktop~topics").await.unwrap();
    let orig_tg_ledger = store.read("telegram:1001~topics").await.unwrap();

    // 1. Inject legacy read failure -> must fail cleanly without touching owner~topics.
    fault.fail_next_read("desktop~topics", 1);
    assert!(
        topics
            .import_legacy_ledger("owner", "desktop", None)
            .await
            .is_err()
    );
    assert!(store.read("owner~topics").await.unwrap().is_empty());

    // 2. Inject append failure on owner~topics -> single atomic event fails cleanly, zero partial entries.
    fault.fail_next_append("owner~topics", 1);
    assert!(
        topics
            .import_legacy_ledger("owner", "desktop", None)
            .await
            .is_err()
    );
    assert!(store.read("owner~topics").await.unwrap().is_empty());

    // 3. Concurrent dual import of desktop -> serialized, only one writes, zero duplicate topics.
    let (r1, r2) = tokio::join!(
        topics.import_legacy_ledger("owner", "desktop", None),
        topics.import_legacy_ledger("owner", "desktop", None),
    );
    assert_ne!(
        r1.unwrap(),
        r2.unwrap(),
        "exactly one concurrent caller imports"
    );
    assert_eq!(store.read("owner~topics").await.unwrap().len(), 1);

    // 4. Import telegram:1001 with owner binding 1001 (also simulate transient append failure first).
    fault.fail_next_append("owner~topics", 1);
    assert!(
        topics
            .import_legacy_ledger("owner", "telegram:1001", Some(1001))
            .await
            .is_err()
    );
    assert_eq!(store.read("owner~topics").await.unwrap().len(), 1);
    assert!(
        topics
            .import_legacy_ledger("owner", "telegram:1001", Some(1001))
            .await
            .unwrap()
    );
    assert_eq!(store.read("owner~topics").await.unwrap().len(), 2);

    // 5. Simulate crash/duplicate event replay by appending an identical import event directly,
    //    then reconstruct Topics (simulated restart) and verify strict idempotency.
    let raw_events = store.read("owner~topics").await.unwrap();
    if let EntryKind::Event { name, data } = raw_events[1].kind.clone() {
        store
            .append("owner~topics", EntryKind::Event { name, data }, json!({}))
            .await
            .unwrap();
    }
    let restarted = topics_with(store.clone(), Script::new([]), JudgeKind::OpenAi);
    assert!(
        !restarted
            .import_legacy_ledger("owner", "desktop", None)
            .await
            .unwrap()
    );
    assert!(
        !restarted
            .import_legacy_ledger("owner", "telegram:1001", Some(1001))
            .await
            .unwrap()
    );

    let all = restarted.list("owner", true).await.unwrap();
    assert_eq!(
        all.len(),
        3,
        "desktop, desktop~t2, telegram:1001 with zero duplicates"
    );
    assert_eq!(restarted.owner_binding("owner").await.unwrap(), Some(1001));

    // Verify colliding message_id "42" stayed strictly separated by physical channel.
    let desk_42 = restarted
        .lookup_routed_message_in("owner", "desktop", "42")
        .await
        .unwrap()
        .unwrap();
    let tg_42 = restarted
        .lookup_routed_message_in("owner", "telegram:1001", "42")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(desk_42.text, "desktop msg 42");
    assert_eq!(tg_42.text, "telegram msg 42");
    assert_ne!(desk_42.topic_id, tg_42.topic_id);

    // Sent and task trigger lookup scoped by channel.
    assert_eq!(
        restarted
            .lookup_external_message_in("owner", "telegram:1001", 901)
            .await
            .unwrap(),
        Some(ExternalMatch::Topic(tg_42.topic_id))
    );
    assert_eq!(
        restarted
            .lookup_external_message_in("owner", "desktop", 901)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        restarted
            .lookup_task_trigger_in("owner", "telegram:1001", 7, tg_42.topic_id)
            .await
            .unwrap(),
        Some(42)
    );

    // Verify new topic allocation skips pre-existing unregistered tape "desktop~t3" -> uses desktop~t4.
    let opened = restarted
        .route_in_space(
            "owner",
            RouteRequest {
                channel: "desktop",
                message_id: "m-new",
                text: "Brand new thread",
                hint: RouteHint::New,
                activity: &HashMap::new(),
                memory_excerpts: &[],
                allow_ambiguous: true,
            },
        )
        .await
        .unwrap();
    let RouteOutcome::Selected(opened) = opened else {
        panic!("expected Selected");
    };
    assert_ne!(
        opened.tape, "desktop~t3",
        "must never collide with pre-existing tape"
    );

    // Verify original user tapes and legacy ledgers were NEVER mutated.
    assert_eq!(store.read("desktop").await.unwrap(), orig_desktop_tape);
    assert_eq!(store.read("telegram:1001").await.unwrap(), orig_tg_tape);
    assert_eq!(
        store.read("desktop~topics").await.unwrap(),
        orig_desktop_ledger
    );
    assert_eq!(
        store.read("telegram:1001~topics").await.unwrap(),
        orig_tg_ledger
    );
}

#[tokio::test]
async fn owner_binding_rejects_different_telegram_user_and_persists_across_restart() {
    let store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let topics = topics_with(store.clone(), Script::new([]), JudgeKind::OpenAi);

    assert_eq!(topics.owner_binding("owner").await.unwrap(), None);
    assert_eq!(
        topics.ensure_owner_binding("owner", 1001).await.unwrap(),
        OwnerBinding::Matched(1001)
    );
    assert_eq!(
        topics.ensure_owner_binding("owner", 1001).await.unwrap(),
        OwnerBinding::Matched(1001)
    );
    assert_eq!(
        topics.ensure_owner_binding("owner", 2002).await.unwrap(),
        OwnerBinding::Conflict { bound: 1001 }
    );
    assert!(
        topics
            .import_legacy_ledger("owner", "telegram:2002", Some(2002))
            .await
            .is_err()
    );

    // Reconstruct after restart -> binding still locked to 1001.
    let restarted = topics_with(store, Script::new([]), JudgeKind::OpenAi);
    assert_eq!(restarted.owner_binding("owner").await.unwrap(), Some(1001));
    assert_eq!(
        restarted.ensure_owner_binding("owner", 2002).await.unwrap(),
        OwnerBinding::Conflict { bound: 1001 }
    );
}

#[tokio::test]
async fn dormant_topics_revive_only_with_concrete_evidence_or_active_work() {
    let store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    seed_dormant_topic(
        &store,
        "owner",
        DormantSeed {
            id: 1,
            tape_name: "desktop",
            title: "支付网关超时重构",
            hours_ago: 48,
            user_text: "上周排查支付网关超时问题，准备拆分重试队列",
            summary: Some("支付网关超时原因定位到重试队列阻塞，计划下周切换新队列。"),
        },
    )
    .await;
    seed_dormant_topic(
        &store,
        "owner",
        DormantSeed {
            id: 2,
            tape_name: "desktop~t2",
            title: "旧报表脚本",
            hours_ago: 72,
            user_text: "导出一份季度报表",
            summary: Some("季度报表已导出归档。"),
        },
    )
    .await;

    // 1. Vague message ("审得怎么样了？") has NO concrete anchor -> opens new without blind reuse or judge call.
    let judge = Script::new([]);
    let topics = topics_with(store.clone(), judge.clone(), JudgeKind::OpenAi);
    let vague = topics
        .route_in_space(
            "owner",
            RouteRequest {
                channel: "telegram:1001",
                message_id: "10",
                text: "审得怎么样了？",
                hint: RouteHint::Auto,
                activity: &HashMap::new(),
                memory_excerpts: &[],
                allow_ambiguous: true,
            },
        )
        .await
        .unwrap();
    let RouteOutcome::Selected(vague) = vague else {
        panic!("expected Selected");
    };
    assert!(vague.is_new);
    assert_eq!(judge.requests.lock().unwrap().len(), 0);

    // 2. Message bridged via MEMORY.md ("阿波罗项目" -> "支付网关超时重构") triggers revive judge and revives topic 1.
    let judge = Script::new([Ok("new"), Ok("continue")]);
    let topics = topics_with(store.clone(), judge.clone(), JudgeKind::OpenAi);
    let memory = vec!["阿波罗项目即支付网关超时重构与重试队列拆分计划。".to_owned()];
    let revived = topics
        .route_in_space(
            "owner",
            RouteRequest {
                channel: "telegram:1001",
                message_id: "11",
                text: "阿波罗项目新队列现在可以切了吗？",
                hint: RouteHint::Auto,
                activity: &HashMap::new(),
                memory_excerpts: &memory,
                allow_ambiguous: true,
            },
        )
        .await
        .unwrap();
    let RouteOutcome::Selected(revived) = revived else {
        panic!("expected Selected");
    };
    assert_eq!(revived.topic_id, 1);
    assert!(!revived.is_new);
    {
        let reqs = judge.requests.lock().unwrap();
        assert_eq!(
            reqs.len(),
            2,
            "hot judge says new, then revive judge confirms"
        );
        assert!(reqs[1].system.contains("DORMANT"));
        assert!(
            reqs[1]
                .messages
                .iter()
                .any(|m| matches!(m, Message::User(s) if s.contains("Relevant memory notes")))
        );
    }

    // 3. Dormant topic 2 with active background work is NEVER cut off by dormancy.
    // Hot candidates ordered by recency: 1 = topic 1 (revived), 2 = topic 3 (vague), 3 = topic 2 (72h ago w/ bg task).
    let judge = Script::new([Ok("3")]);
    let topics = topics_with(store.clone(), judge.clone(), JudgeKind::OpenAi);
    let mut activity = HashMap::new();
    activity.insert(
        2,
        TopicWork {
            foreground: None,
            background_tasks: vec!["Task #9: 后台核对季度报表数据".into()],
            pending_approvals: 0,
        },
    );
    let bg = topics
        .route_in_space(
            "owner",
            RouteRequest {
                channel: "telegram:1001",
                message_id: "12",
                text: "后台核对完了吗？",
                hint: RouteHint::Auto,
                activity: &activity,
                memory_excerpts: &[],
                allow_ambiguous: true,
            },
        )
        .await
        .unwrap();
    let RouteOutcome::Selected(bg) = bg else {
        panic!("expected Selected");
    };
    assert_eq!(bg.topic_id, 2);
    assert!(
        judge.requests.lock().unwrap()[0].messages.iter().any(
            |m| matches!(m, Message::User(s) if s.contains("Running background task: Task #9"))
        )
    );

    // 4. QuotedDormant: judge refuses unrelated new request on a quoted dormant message.
    seed_dormant_topic(
        &store,
        "owner",
        DormantSeed {
            id: 10,
            tape_name: "desktop~t10",
            title: "老日志归档",
            hours_ago: 96,
            user_text: "归档去年日志",
            summary: Some("去年日志已归档。"),
        },
    )
    .await;
    // Revive judge rejects ("new"), then hot judge rejects ("new") -> opens brand new topic.
    let judge = Script::new([Ok("new"), Ok("new")]);
    let topics = topics_with(store, judge, JudgeKind::OpenAi);
    let quoted_unrelated = topics
        .route_in_space(
            "owner",
            RouteRequest {
                channel: "telegram:1001",
                message_id: "13",
                text: "对了帮我订明天的高铁票",
                hint: RouteHint::QuotedDormant {
                    topic_id: 10,
                    text: Some("去年日志已归档。".into()),
                },
                activity: &HashMap::new(),
                memory_excerpts: &[],
                allow_ambiguous: true,
            },
        )
        .await
        .unwrap();
    let RouteOutcome::Selected(quoted_unrelated) = quoted_unrelated else {
        panic!("expected Selected");
    };
    assert!(quoted_unrelated.is_new);
    assert_ne!(quoted_unrelated.topic_id, 10);
}

#[tokio::test]
async fn multi_candidate_ambiguity_and_clarification_persistence_work_for_openai_and_typesafe() {
    let store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let setup_topics = topics_with(store.clone(), Script::new([]), JudgeKind::OpenAi);
    let t1 = setup_topics
        .route("owner", "m1", "帮我审 PR #42 鉴权逻辑", RouteHint::New)
        .await
        .unwrap();
    let t2 = setup_topics
        .route("owner", "m2", "帮我审 PR #43 内存泄漏", RouteHint::New)
        .await
        .unwrap();

    // OpenAI judge returns "ambiguous 1,2" -> Ambiguous without mutating ledger.
    let openai = topics_with(
        store.clone(),
        Script::new([Ok("ambiguous 1,2")]),
        JudgeKind::OpenAi,
    );
    let outcome = openai
        .route_in_space(
            "owner",
            RouteRequest {
                channel: "telegram:1001",
                message_id: "50",
                text: "审得怎么样了？",
                hint: RouteHint::Auto,
                activity: &HashMap::new(),
                memory_excerpts: &[],
                allow_ambiguous: true,
            },
        )
        .await
        .unwrap();
    let RouteOutcome::Ambiguous { candidates } = outcome else {
        panic!("expected Ambiguous, got {outcome:?}");
    };
    assert_eq!(candidates.len(), 2);
    assert!(
        openai
            .lookup_routed_message_in("owner", "telegram:1001", "50")
            .await
            .unwrap()
            .is_none(),
        "ambiguous message must not be erroneously recorded into a candidate topic"
    );

    // TypeSafe judge with close probabilities -> Ambiguous.
    let ts_judge = Script::responses([
        Ok(prob_response("continue", 0.72)),
        Ok(prob_response("continue", 0.68)),
    ]);
    let typesafe = topics_with(store.clone(), ts_judge, JudgeKind::TypeSafe);
    let ts_outcome = typesafe
        .route_in_space(
            "owner",
            RouteRequest {
                channel: "telegram:1001",
                message_id: "51",
                text: "审得怎么样了？",
                hint: RouteHint::Auto,
                activity: &HashMap::new(),
                memory_excerpts: &[],
                allow_ambiguous: true,
            },
        )
        .await
        .unwrap();
    assert!(matches!(ts_outcome, RouteOutcome::Ambiguous { candidates } if candidates.len() == 2));

    // Persist clarification & sent message ID, restart, and verify resolution modes.
    let pending = PendingClarification {
        id: "clar-1".into(),
        asked_channel: "telegram:1001".into(),
        original_message_id: "50".into(),
        original_text: "审得怎么样了？".into(),
        original_attachments: vec![json!({"name": "diff.patch"})],
        original_reply_to: Some(json!({
            "channel":"telegram:1001", "message_id":49, "from_bot":true, "text":"quoted context"
        })),
        candidates: vec![
            ClarificationCandidate {
                topic_id: t1.topic_id,
                tape: t1.tape.clone(),
                label: "审 PR #42 鉴权逻辑".into(),
            },
            ClarificationCandidate {
                topic_id: t2.topic_id,
                tape: t2.tape.clone(),
                label: "审 PR #43 内存泄漏".into(),
            },
        ],
        prompt_text: "你是指「审 PR #42 鉴权逻辑」，还是「审 PR #43 内存泄漏」？".into(),
        created_at: now(),
    };
    let mut legacy = serde_json::to_value(&pending).unwrap();
    legacy.as_object_mut().unwrap().remove("original_reply_to");
    let legacy: PendingClarification = serde_json::from_value(legacy).unwrap();
    assert_eq!(legacy.original_reply_to, None);
    openai
        .set_clarification("owner", pending.clone())
        .await
        .unwrap();
    openai
        .record_clarification_sent("owner", "telegram:1001", "clar-1", &[777])
        .await
        .unwrap();

    // Reconstruct after restart.
    let restarted = topics_with(
        store,
        Script::new([Ok("2"), Ok("neither"), Ok("unrelated")]),
        JudgeKind::OpenAi,
    );
    assert_eq!(
        restarted.pending_clarification("owner").await.unwrap(),
        Some(pending.clone())
    );
    assert_eq!(
        restarted
            .lookup_external_message_in("owner", "telegram:1001", 777)
            .await
            .unwrap(),
        Some(ExternalMatch::Clarification("clar-1".into()))
    );
    // Direct ordinal resolves immediately without consuming judge script.
    assert_eq!(
        restarted
            .resolve_clarification("owner", &pending, "第一个", false)
            .await
            .unwrap(),
        ClarificationResolution::Topic(t1.topic_id)
    );
    // Semantic selection via judge.
    assert_eq!(
        restarted
            .resolve_clarification("owner", &pending, "内存泄漏那个", true)
            .await
            .unwrap(),
        ClarificationResolution::Topic(t2.topic_id)
    );
    assert_eq!(
        restarted
            .resolve_clarification("owner", &pending, "都不是，换个事", false)
            .await
            .unwrap(),
        ClarificationResolution::Neither
    );
    assert_eq!(
        restarted
            .resolve_clarification("owner", &pending, "明天北京天气如何", false)
            .await
            .unwrap(),
        ClarificationResolution::Unrelated
    );
    restarted
        .clear_clarification("owner", Some("clar-1"))
        .await
        .unwrap();
    assert_eq!(
        restarted.pending_clarification("owner").await.unwrap(),
        None
    );
}
