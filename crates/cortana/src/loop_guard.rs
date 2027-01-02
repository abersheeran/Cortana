use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use cortana_core::{
    BoxError, Error, Hook, LlmRequest, LlmResponse, RunContext, RunOutput, ToolCall, ToolResult,
};

mod observations;
use observations::{Batch, Observations};

const REFOCUS: &str = "\n\nYou are revisiting prior observations. Check the owner's requested outcome against the latest evidence. Do not turn the task into debugging or keep recovering old outputs. Make one materially different, authorized check if needed, or report the blocker. Never repeat an uncertain write.";
const NUDGE: &str = "\n\nRecent tool calls are repeating without progress. Stop repeating the same operations. Try a different approach or verify your assumptions. If you are blocked, explain what is blocking you and finish.";
const WRAP_UP: &str = "\n\nTool calls are disabled because the work is still stuck. Reply directly in text with what you completed, what is blocked, and what information or decision you need to continue.";
const STUCK_FALLBACK_REPLY: &str =
    "我卡在重复的操作上，已经停下。剩下的工作需要换一种方法，或补充信息后再继续。";
const STUCK_DREAM: &str = "memory consolidation stopped after repeated tool steps without progress";

pub(super) enum OnStuck {
    WrapUp,
    Fail,
}

pub(super) struct LoopGuard {
    on_stuck: OnStuck,
    states: Mutex<HashMap<String, LoopState>>,
}

impl LoopGuard {
    pub(super) fn wrap_up() -> Self {
        Self::new(OnStuck::WrapUp)
    }

    pub(super) fn fail() -> Self {
        Self::new(OnStuck::Fail)
    }

    fn new(on_stuck: OnStuck) -> Self {
        Self {
            on_stuck,
            states: Mutex::default(),
        }
    }

    pub(super) fn hook(self) -> Arc<dyn Hook> {
        Arc::new(self)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StepFingerprint {
    calls_hash: u64,
    outcome_hash: u64,
    all_error: bool,
}

struct PendingStep {
    batch: Batch,
    calls_hash: u64,
    outcomes: Vec<(String, bool, u64)>,
}

#[derive(Default)]
struct LoopState {
    observations: Observations,
    refocusing: bool,
    run_id: String,
    pending: Option<PendingStep>,
    recent: VecDeque<StepFingerprint>,
    consecutive_error_steps: usize,
    healthy_since_nudge: usize,
    nudged: bool,
    nudge_pattern: Vec<StepFingerprint>,
    wrap_attempts: Option<usize>,
}

impl LoopState {
    fn for_run<'a>(states: &'a mut HashMap<String, Self>, run: &RunContext) -> &'a mut Self {
        let state = states.entry(run.tape.name().into()).or_default();
        if state.run_id != run.run_id {
            *state = Self {
                run_id: run.run_id.clone(),
                ..Default::default()
            };
        }
        state
    }

    fn finish_step(&mut self) {
        let Some(PendingStep {
            calls_hash,
            mut outcomes,
            batch,
        }) = self.pending.take().filter(|step| !step.outcomes.is_empty())
        else {
            return;
        };
        let reviewing = self.observations.finish(batch);
        outcomes.sort_unstable();
        let step = StepFingerprint {
            calls_hash,
            outcome_hash: hash_words(outcomes.iter().flat_map(|(name, error, content)| {
                [fnv1a(name.bytes()), u64::from(*error), *content]
            })),
            all_error: outcomes.iter().all(|(_, error, _)| *error),
        };
        if step.all_error {
            self.consecutive_error_steps += 1;
        } else {
            self.consecutive_error_steps = 0;
        }

        // Count recovery only on non-error steps with calls not already seen since the nudge
        // and outside the nudged pattern, so switching into a new two-step cycle cannot reset it.
        let repeated = self
            .recent
            .iter()
            .any(|seen| seen.calls_hash == step.calls_hash)
            || self.nudge_pattern.contains(&step)
            || (self.recent.is_empty()
                && self
                    .nudge_pattern
                    .first()
                    .is_some_and(|last| last.calls_hash == step.calls_hash));
        if self.refocusing && reviewing {
            self.healthy_since_nudge = 0;
        } else if self.nudged && !step.all_error && !repeated {
            self.healthy_since_nudge += 1;
            if self.healthy_since_nudge >= 3 {
                // Don't reissue a soft warning using evidence collected before recovery.
                self.observations = Observations::default();
                self.nudged = false;
                self.refocusing = false;
                self.nudge_pattern.clear();
            }
        }
        if self.recent.len() == 16 {
            self.recent.pop_front();
        }
        self.recent.push_back(step);
    }

    fn repeating(&self, period: usize, repeats: usize) -> bool {
        let len = self.recent.len();
        len.checked_sub(period * repeats).is_some_and(|start| {
            (start + period..len).all(|i| self.recent[i] == self.recent[i - period])
        })
    }

    fn stuck(&self) -> bool {
        self.consecutive_error_steps >= 8
            || self.repeating(1, 4)
            || self.repeating(2, 3)
            || self.repeating(3, 3)
            || (self.recent.len() >= 4
                && self.recent.back().is_some_and(|last| {
                    self.recent
                        .iter()
                        .rev()
                        .take(4)
                        .all(|step| step.all_error && step.calls_hash == last.calls_hash)
                }))
    }

    fn nudge(&mut self, refocusing: bool) {
        self.observations.nudge();
        self.refocusing = refocusing;
        self.nudged = true;
        self.healthy_since_nudge = 0;
        self.nudge_pattern = self.recent.iter().rev().take(3).copied().collect();
        self.recent.clear();
        self.consecutive_error_steps = 0;
    }
}

fn fnv1a(bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes.into_iter().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

fn hash_words(words: impl IntoIterator<Item = u64>) -> u64 {
    fnv1a(words.into_iter().flat_map(u64::to_le_bytes))
}

fn calls_hash(calls: &[ToolCall]) -> u64 {
    let mut hashes = calls
        .iter()
        .map(|call| {
            let mut arguments = call.arguments.clone();
            arguments.sort_all_objects();
            hash_words([
                fnv1a(call.name.bytes()),
                fnv1a(arguments.to_string().bytes()),
            ])
        })
        .collect::<Vec<_>>();
    hashes.sort_unstable();
    hash_words(hashes)
}

#[async_trait]
impl Hook for LoopGuard {
    async fn before_llm_call(
        &self,
        run: &RunContext,
        request: &mut LlmRequest,
    ) -> Result<Option<String>, BoxError> {
        let mut states = self.states.lock().unwrap();
        let state = LoopState::for_run(&mut states, run);
        state.finish_step();

        let refocus =
            matches!(self.on_stuck, OnStuck::WrapUp) && state.observations.stuck(state.nudged);
        if let Some(attempts) = &mut state.wrap_attempts {
            if *attempts >= 2 {
                return Ok(Some(STUCK_FALLBACK_REPLY.into()));
            }
            *attempts += 1;
        } else if !refocus && !state.stuck() {
            return Ok(None);
        } else if !state.nudged {
            state.nudge(refocus);
            request
                .system
                .push_str(if refocus { REFOCUS } else { NUDGE });
            return Ok(None);
        } else {
            match self.on_stuck {
                OnStuck::Fail => return Err(STUCK_DREAM.into()),
                OnStuck::WrapUp => state.wrap_attempts = Some(1),
            }
        }
        request.disable_tool_calls = true;
        request.system.push_str(WRAP_UP);
        Ok(None)
    }

    async fn after_llm_call(
        &self,
        run: &RunContext,
        _request: &LlmRequest,
        response: &LlmResponse,
    ) -> Result<(), BoxError> {
        let calls = &response.message.tool_calls;
        if !calls.is_empty() {
            let step = PendingStep {
                batch: Batch::default(),
                calls_hash: calls_hash(calls),
                outcomes: Vec::with_capacity(calls.len()),
            };
            let mut states = self.states.lock().unwrap();
            LoopState::for_run(&mut states, run).pending = Some(step);
        }
        Ok(())
    }

    async fn after_tool_call(
        &self,
        run: &RunContext,
        call: &ToolCall,
        result: &ToolResult,
    ) -> Result<(), BoxError> {
        let outcome = (
            result.name.clone(),
            result.is_error,
            fnv1a(result.content.bytes()),
        );
        let mut states = self.states.lock().unwrap();
        if let Some(step) = &mut LoopState::for_run(&mut states, run).pending {
            if !result.is_error && matches!(self.on_stuck, OnStuck::WrapUp) {
                step.batch.record(call);
            }
            step.outcomes.push(outcome);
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

#[cfg(test)]
#[path = "loop_guard_tests.rs"]
mod tests;
