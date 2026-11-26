//! Fatal run errors preserve the source failure for callers.

/// An owned error that can be sent and shared across threads.
pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// A failure that stops the run.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The model could not complete a call.
    #[error("model call failed ({0})")]
    Model(#[source] BoxError),
    /// Reading or appending a tape entry failed.
    #[error("tape store failed ({0})")]
    Store(#[source] BoxError),
    /// A lifecycle hook failed.
    #[error("hook {stage} failed ({source})")]
    Hook {
        /// Method being dispatched when the hook failed.
        stage: &'static str,
        /// Error returned by the hook.
        #[source]
        source: BoxError,
    },
    /// A tool source could not supply the tools of a step.
    #[error("tool source failed ({0})")]
    ToolSource(#[source] BoxError),
    /// The model still requested tools on the last step, or the limit was zero.
    #[error("maximum steps exceeded (limit {limit})")]
    MaxSteps {
        /// Configured maximum number of steps.
        limit: usize,
    },
}
