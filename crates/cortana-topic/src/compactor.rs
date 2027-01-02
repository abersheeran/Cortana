use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use cortana_core::{
    BoxError, Context, EntryKind, Error, Hook, LlmRequest, LlmResponse, Message, Model, RunContext,
    RunOutput, TapeEntry,
};
use serde_json::json;

use crate::{
    checkpoint::{CompactMode, write_checkpoint},
    context::{
        CompactContext, DEFAULT_MIN_PRUNE_BYTES, PRUNE_EVENT, context_window,
        ensure_compact_messages, prune_event_data, pruned_content,
    },
    estimate::{estimate_entry_tokens, estimate_messages_tokens, estimate_text_tokens, percent},
};

pub(super) const DEFAULT_COMPACT_TIMEOUT: Duration = Duration::from_secs(60);

/// Shortens old tool outputs and checkpoints an ongoing run when needed.
///
/// The hook replays v2 checkpoints, verbatim tails, and pruned tool results
/// with the default [`cortana_core::LastAnchor`]. Use [`CompactContext`] when
/// earlier hooks need to inspect compacted request messages. Compaction leaves
/// the original tape intact.
pub struct Compactor {
    summarizer: Arc<dyn Model>,
    context_tokens: usize,
    timeout: Duration,
    min_prune_bytes: usize,
    states: Mutex<HashMap<String, CompactionState>>,
}

impl Compactor {
    /// Set the summarizer and approximate input token budget for compaction.
    pub fn new(summarizer: Arc<dyn Model>, context_tokens: usize) -> Self {
        Self {
            summarizer,
            context_tokens,
            timeout: DEFAULT_COMPACT_TIMEOUT,
            min_prune_bytes: DEFAULT_MIN_PRUNE_BYTES,
            states: Mutex::default(),
        }
    }

    /// Set the summary deadline for each attempt, which defaults to 60 seconds.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Supply the run-time compaction and replay hook.
    pub fn hook(self) -> Arc<dyn Hook> {
        Arc::new(self)
    }
}

#[derive(Default)]
struct CompactionState {
    run_id: String,
    calibration: Calibration,
    consecutive_failures: usize,
    retry_after_step: Option<usize>,
}

fn state_for<'a>(
    states: &'a mut HashMap<String, CompactionState>,
    run: &RunContext,
) -> &'a mut CompactionState {
    let state = states.entry(run.tape.name().into()).or_default();
    if state.run_id != run.run_id {
        *state = CompactionState {
            run_id: run.run_id.clone(),
            ..Default::default()
        };
    }
    state
}

#[async_trait]
impl Hook for Compactor {
    async fn on_step_start(&self, run: &RunContext) -> Result<(), BoxError> {
        let (calibration, in_backoff) = {
            let mut states = self.states.lock().unwrap();
            let state = state_for(&mut states, run);
            (
                state.calibration,
                state.retry_after_step.is_some_and(|step| run.step < step),
            )
        };

        let mut entries = run.tape.entries().await?;
        let mut projected = project_context_tokens(&entries, calibration, "");
        let reclaimed = match try_micro_compact(
            run,
            &entries,
            projected,
            self.context_tokens,
            self.min_prune_bytes,
        )
        .await
        {
            Ok(reclaimed) => reclaimed,
            Err(error) => {
                tracing::warn!(%error, step = run.step, "Tool output pruning failed");
                None
            }
        };
        if reclaimed.is_some() {
            let mut states = self.states.lock().unwrap();
            state_for(&mut states, run).calibration.last_input_tokens = None;
        }
        projected.tokens = projected.tokens.saturating_sub(reclaimed.unwrap_or(0));
        if projected.tokens <= self.context_tokens || in_backoff {
            return Ok(());
        }
        if reclaimed.is_some() {
            entries = run.tape.entries().await?;
        }
        if !has_compactable_work(&entries, self.context_tokens) {
            return Ok(());
        }

        let result = write_checkpoint(
            run,
            &entries,
            &*self.summarizer,
            self.context_tokens,
            self.timeout,
            projected,
            CompactMode::InRun,
        )
        .await;
        let mut states = self.states.lock().unwrap();
        let state = state_for(&mut states, run);
        match result {
            Ok(()) => {
                state.calibration.last_input_tokens = None;
                state.consecutive_failures = 0;
                state.retry_after_step = None;
            }
            Err(error) => {
                state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                let delay = 4usize << (state.consecutive_failures - 1).min(2);
                state.retry_after_step = Some(run.step.saturating_add(delay));
                tracing::warn!(%error, step = run.step, retry_in_steps = delay, "Run context compaction failed");
            }
        }
        Ok(())
    }

    async fn before_llm_call(
        &self,
        run: &RunContext,
        request: &mut LlmRequest,
    ) -> Result<Option<String>, BoxError> {
        ensure_compact_messages(run, request).await?;
        Ok(None)
    }

    async fn after_llm_call(
        &self,
        run: &RunContext,
        request: &LlmRequest,
        response: &LlmResponse,
    ) -> Result<(), BoxError> {
        if response.usage.input_tokens > 0 {
            let last_observed_entry_id = run
                .tape
                .entries()
                .await
                .ok()
                .and_then(|entries| entries.last().map(|entry| entry.id));
            let input_tokens = as_token_count(response.usage.input_tokens);
            let sent_messages_est = estimate_messages_tokens(&request.messages);
            let mut states = self.states.lock().unwrap();
            state_for(&mut states, run).calibration = Calibration {
                last_input_tokens: Some(input_tokens),
                last_observed_entry_id,
                overhead_tokens: Some(input_tokens.saturating_sub(sent_messages_est)),
            };
        }
        Ok(())
    }

    async fn on_run_end(
        &self,
        run: &RunContext,
        _outcome: Result<&RunOutput, &Error>,
    ) -> Result<(), BoxError> {
        let mut states = self.states.lock().unwrap();
        let tape = run.tape.name();
        if states
            .get(tape)
            .is_some_and(|state| state.run_id == run.run_id)
        {
            states.remove(tape);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Calibration {
    last_input_tokens: Option<usize>,
    last_observed_entry_id: Option<u64>,
    overhead_tokens: Option<usize>,
}

#[derive(Clone, Copy)]
pub(super) struct Projection {
    pub(super) tokens: usize,
    pub(super) used_real_usage: bool,
}

pub(super) fn project_context_tokens(
    entries: &[TapeEntry],
    calibration: Calibration,
    incoming_text: &str,
) -> Projection {
    let observed = calibration
        .last_input_tokens
        .zip(calibration.last_observed_entry_id)
        .and_then(|(input, id)| {
            let delta = &entries[entries.partition_point(|entry| entry.id <= id)..];
            if delta.iter().any(|entry| {
                matches!(entry.kind, EntryKind::Anchor { .. }) || prune_event_data(entry).is_some()
            }) {
                return None;
            }
            Some(input.saturating_add(delta.iter().map(estimate_entry_tokens).sum()))
        });
    let from_usage = observed
        .or_else(|| {
            calibration
                .overhead_tokens
                .map(|overhead| overhead.saturating_add(estimate_context(entries)))
        })
        .or_else(|| recover_input_tokens(entries));
    Projection {
        tokens: from_usage
            .unwrap_or_else(|| estimate_context(entries))
            .saturating_add(estimate_text_tokens(incoming_text)),
        used_real_usage: from_usage.is_some(),
    }
}

fn recover_input_tokens(entries: &[TapeEntry]) -> Option<usize> {
    let current = context_window(entries).after_anchor(entries);
    let (run_index, data, input) =
        current
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, entry)| {
                let EntryKind::Event { name, data } = &entry.kind else {
                    return None;
                };
                let input = data["last_input_tokens"].as_u64()?;
                (name == "run" && input > 0).then_some((index, data, as_token_count(input)))
            })?;
    let run_id = data["run_id"].as_str()?;
    let assistant_index = current[..run_index].iter().rposition(|entry| {
        matches!(entry.kind, EntryKind::Message(Message::Assistant(_)))
            && entry.meta["run_id"].as_str() == Some(run_id)
    })?;
    if current[run_index + 1..]
        .iter()
        .any(|entry| prune_event_data(entry).is_some())
    {
        let before_assistant = entries.len() - current.len() + assistant_index;
        let overhead = input.saturating_sub(estimate_context(&entries[..before_assistant]));
        Some(overhead.saturating_add(estimate_context(entries)))
    } else {
        Some(
            input.saturating_add(
                current[assistant_index..]
                    .iter()
                    .map(estimate_entry_tokens)
                    .sum(),
            ),
        )
    }
}

fn as_token_count(input_tokens: u64) -> usize {
    input_tokens.min(usize::MAX as u64) as usize
}

fn estimate_context(entries: &[TapeEntry]) -> usize {
    estimate_messages_tokens(&CompactContext.messages(entries))
}

pub(super) async fn try_micro_compact(
    run: &RunContext,
    entries: &[TapeEntry],
    projected: Projection,
    context_tokens: usize,
    min_prune_bytes: usize,
) -> Result<Option<usize>, BoxError> {
    if projected.tokens <= percent(context_tokens, 75) {
        return Ok(None);
    }
    let window = context_window(entries);
    let current = &entries[window.replay_start..];
    let mut assistants = current
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, entry)| matches!(entry.kind, EntryKind::Message(Message::Assistant(_))));
    let Some((keep_from, _)) = assistants.nth(1) else {
        return Ok(None);
    };
    if assistants.next().is_none() {
        return Ok(None);
    }
    let cutoff_id = current[..keep_from]
        .iter()
        .rfind(|entry| !matches!(entry.kind, EntryKind::Anchor { .. }))
        .expect("an older assistant step precedes the retained steps")
        .id;
    let prev_through_id = window
        .after_anchor(entries)
        .iter()
        .filter_map(prune_event_data)
        .filter_map(|data| data["through_entry_id"].as_u64())
        .max()
        .unwrap_or(0);
    if cutoff_id <= prev_through_id {
        return Ok(None);
    }

    let tape = run.tape.name();
    let mut pruned_count = 0;
    let mut original_tokens = 0;
    let mut placeholder_tokens = 0;
    for entry in current[..keep_from]
        .iter()
        .filter(|entry| entry.id > prev_through_id)
    {
        if let EntryKind::Message(Message::Tool(result)) = &entry.kind
            && result.content.len() >= min_prune_bytes
            && let Some(preview) = pruned_content(entry.id, result, Some(tape))
        {
            pruned_count += 1;
            // Only the text changes, so the remaining result tokens cancel out.
            original_tokens += estimate_text_tokens(&result.content);
            placeholder_tokens += estimate_text_tokens(&preview);
        }
    }
    let reclaimed = original_tokens.saturating_sub(placeholder_tokens);
    let after = projected.tokens.saturating_sub(reclaimed);
    let meets_threshold = if projected.tokens <= context_tokens {
        reclaimed >= percent(context_tokens, 15).max(128)
    } else {
        reclaimed >= percent(context_tokens, 10).max(64) || after <= context_tokens
    };
    if pruned_count == 0 || !meets_threshold {
        return Ok(None);
    }
    run.tape
        .append(
            EntryKind::Event {
                name: PRUNE_EVENT.into(),
                data: json!({
                    "tape": tape,
                    "through_entry_id": cutoff_id,
                    "min_bytes": min_prune_bytes,
                    "pruned_count": pruned_count,
                    "reclaimed_est_tokens": reclaimed,
                    "before_tokens": projected.tokens,
                    "after_tokens": after,
                    "trigger": if projected.used_real_usage { "usage" } else { "estimate" },
                }),
            },
            json!({"run_id": run.run_id}),
        )
        .await?;
    Ok(Some(reclaimed))
}

fn has_compactable_work(entries: &[TapeEntry], context_tokens: usize) -> bool {
    let window = context_window(entries);
    if !window.after_anchor(entries).iter().any(|entry| {
        matches!(
            entry.kind,
            EntryKind::Message(Message::Assistant(_) | Message::Tool(_))
        )
    }) {
        return false;
    }
    let messages = CompactContext.messages(entries);
    estimate_messages_tokens(&messages[usize::from(window.has_handoff_message)..])
        >= percent(context_tokens, 15).max(1)
}

pub(super) async fn compact_before_run(
    run: &RunContext,
    mut entries: Vec<TapeEntry>,
    input: &str,
    summarizer: &dyn Model,
    context_tokens: usize,
    timeout: Duration,
) -> Result<(), BoxError> {
    let mut projected = project_context_tokens(&entries, Calibration::default(), input);
    let reclaimed = try_micro_compact(
        run,
        &entries,
        projected,
        context_tokens,
        DEFAULT_MIN_PRUNE_BYTES,
    )
    .await?;
    projected.tokens = projected.tokens.saturating_sub(reclaimed.unwrap_or(0));
    if projected.tokens <= context_tokens {
        return Ok(());
    }
    if reclaimed.is_some() {
        entries = run.tape.entries().await?;
    }
    if let Err(error) = write_checkpoint(
        run,
        &entries,
        summarizer,
        context_tokens,
        timeout,
        projected,
        CompactMode::PreRun,
    )
    .await
    {
        tracing::warn!(%error, "Topic compaction failed");
    }
    Ok(())
}
