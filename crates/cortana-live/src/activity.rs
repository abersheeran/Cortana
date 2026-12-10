use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use cortana_core::BoxError;
use tokio::{
    sync::{Notify, oneshot},
    time::{self, Instant},
};

use crate::Sleeper;

pub(super) struct Activity {
    state: Mutex<State>,
    changed: Notify,
}

struct State {
    tapes: HashSet<Arc<str>>,
    waiting_turns: usize,
    manual_requests: usize,
    sleep: Sleep,
    // None after a completed sleep, until a conversation turn finishes.
    last_activity: Option<Instant>,
}

enum Sleep {
    Awake,
    Automatic(Option<oneshot::Sender<()>>),
    Manual,
}

impl Sleep {
    fn interrupt(&mut self) {
        if let Self::Automatic(cancel) = self
            && let Some(cancel) = cancel.take()
        {
            let _ = cancel.send(());
        }
    }
}

impl Activity {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                tapes: HashSet::new(),
                waiting_turns: 0,
                manual_requests: 0,
                sleep: Sleep::Awake,
                last_activity: Some(Instant::now()),
            }),
            changed: Notify::new(),
        }
    }

    /// Wait for a tape. Only turns that `count` as owner activity restart the idle timer.
    pub(super) async fn turn(self: &Arc<Self>, tape: &str, counts: bool) -> Turn {
        let mut turn = Turn {
            activity: Arc::clone(self),
            tape: Arc::from(tape),
            held: false,
            counts,
        };
        {
            let mut state = self.state.lock().unwrap();
            state.waiting_turns += 1;
            state.sleep.interrupt();
        }
        loop {
            let changed = self.changed.notified();
            {
                let mut state = self.state.lock().unwrap();
                if state.manual_requests == 0
                    && matches!(state.sleep, Sleep::Awake)
                    && state.tapes.insert(turn.tape.clone())
                {
                    state.waiting_turns -= 1;
                    turn.held = true;
                    return turn;
                }
            }
            changed.await;
        }
    }

    pub(super) async fn sleep(&self, sleeper: &dyn Sleeper) -> Result<String, BoxError> {
        let _request = self.request_sleep();
        let sleep = loop {
            let changed = self.changed.notified();
            {
                let mut state = self.state.lock().unwrap();
                if state.tapes.is_empty() && matches!(state.sleep, Sleep::Awake) {
                    state.sleep = Sleep::Manual;
                    break Sleeping(self);
                }
            }
            changed.await;
        };
        let result = sleeper.sleep().await;
        sleep.complete();
        result
    }

    pub(super) fn sleeping(&self) -> bool {
        !matches!(self.state.lock().unwrap().sleep, Sleep::Awake)
    }

    pub(super) fn arm_sleep_if_idle(&self) {
        let mut state = self.state.lock().unwrap();
        if state.last_activity.is_none() && matches!(state.sleep, Sleep::Awake) {
            state.last_activity = Some(Instant::now());
            self.changed.notify_waiters();
        }
    }

    fn request_sleep(&self) -> ManualRequest<'_> {
        let mut state = self.state.lock().unwrap();
        state.manual_requests += 1;
        state.sleep.interrupt();
        ManualRequest(self)
    }

    pub(super) async fn sleep_when_idle(&self, idle: Duration, sleeper: &dyn Sleeper) {
        if idle.is_zero() {
            return;
        }
        loop {
            let changed = self.changed.notified();
            match self.idle_status(idle) {
                Idle::Inactive => changed.await,
                Idle::Waiting(duration) => tokio::select! {
                    _ = changed => (),
                    _ = time::sleep(duration) => (),
                },
                Idle::Due(sleep, interrupted) => {
                    let result = tokio::select! {
                        biased;
                        _ = interrupted => None,
                        result = sleeper.sleep() => Some(result),
                    };
                    // The select has dropped the sleeper future before the guard can admit a turn.
                    if let Some(result) = result {
                        sleep.complete();
                        if let Err(error) = result {
                            tracing::error!(%error, "Automatic sleep failed");
                        }
                    }
                }
            }
        }
    }

    fn idle_status(&self, idle: Duration) -> Idle<'_> {
        let mut state = self.state.lock().unwrap();
        if !state.tapes.is_empty()
            || state.waiting_turns > 0
            || state.manual_requests > 0
            || !matches!(state.sleep, Sleep::Awake)
        {
            return Idle::Inactive;
        }
        let Some(last) = state.last_activity else {
            return Idle::Inactive;
        };
        let remaining = idle.saturating_sub(last.elapsed());
        if !remaining.is_zero() {
            return Idle::Waiting(remaining);
        }
        let (cancel, interrupted) = oneshot::channel();
        state.sleep = Sleep::Automatic(Some(cancel));
        Idle::Due(Sleeping(self), interrupted)
    }
}

/// Exclusive access to one tape. Dropping a conversation turn records the end of activity.
#[must_use = "hold the turn while reading or writing the tape"]
pub struct Turn {
    activity: Arc<Activity>,
    tape: Arc<str>,
    held: bool,
    counts: bool,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut state = self.activity.state.lock().unwrap();
        if self.held {
            state.tapes.remove(&self.tape);
            if self.counts {
                state.last_activity = Some(Instant::now());
            }
        } else {
            state.waiting_turns -= 1;
        }
        self.activity.changed.notify_waiters();
    }
}

enum Idle<'a> {
    Inactive,
    Waiting(Duration),
    Due(Sleeping<'a>, oneshot::Receiver<()>),
}

struct Sleeping<'a>(&'a Activity);

impl Sleeping<'_> {
    fn complete(&self) {
        self.0.state.lock().unwrap().last_activity = None;
    }
}

impl Drop for Sleeping<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().sleep = Sleep::Awake;
        self.0.changed.notify_waiters();
    }
}

struct ManualRequest<'a>(&'a Activity);

impl Drop for ManualRequest<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().manual_requests -= 1;
        self.0.changed.notify_waiters();
    }
}
