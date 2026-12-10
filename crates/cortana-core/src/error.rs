//! Fatal run errors preserve the source failure for callers.

/// An owned error that can be sent and shared across threads.
pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// A model call failure with a retry classification and optional status code.
#[derive(Debug)]
pub struct ModelError {
    message: String,
    status: Option<u16>,
    retryable: bool,
    source: Option<BoxError>,
}

impl ModelError {
    /// Create a model failure without an HTTP status.
    pub fn new(message: impl Into<String>, retryable: bool) -> Self {
        Self {
            message: message.into(),
            status: None,
            retryable,
            source: None,
        }
    }

    /// Create a model failure with an HTTP status.
    pub fn http(status: u16, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            status: Some(status),
            ..Self::new(message, retryable)
        }
    }

    /// Preserve the cause of the model failure.
    pub fn with_source(mut self, source: BoxError) -> Self {
        self.source = Some(source);
        self
    }

    /// Return the HTTP status, if known.
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// Whether the failure is transient and the model call can be attempted again.
    pub fn is_retryable(&self) -> bool {
        self.retryable
    }
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ModelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_deref().map(|source| source as _)
    }
}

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

impl Error {
    /// Return the structured failure if the model supplied one.
    pub fn model_error(&self) -> Option<&ModelError> {
        match self {
            Self::Model(source) => source.downcast_ref(),
            _ => None,
        }
    }

    /// Whether the run stopped on a model failure that can be retried.
    pub fn is_retryable_model_error(&self) -> bool {
        self.model_error().is_some_and(ModelError::is_retryable)
    }
}
