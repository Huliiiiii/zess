use std::{error::Error, fmt};

/// Whether the same operation can be tried again automatically.
pub trait Retriable {
    fn is_retriable(&self) -> bool;
}

/// Carries the connection failure and its retry verdict across component boundaries.
#[derive(Debug)]
pub struct ConnectionError {
    cause: anyhow::Error,
    retriable: bool,
}

impl ConnectionError {
    pub fn new(cause: impl Error + Retriable + Send + Sync + 'static) -> Self {
        let retriable = cause.is_retriable();
        Self {
            cause: cause.into(),
            retriable,
        }
    }

    pub fn retryable(cause: impl Into<anyhow::Error>) -> Self {
        Self {
            cause: cause.into(),
            retriable: true,
        }
    }

    pub fn non_retryable(cause: impl Into<anyhow::Error>) -> Self {
        Self {
            cause: cause.into(),
            retriable: false,
        }
    }

    #[must_use]
    pub fn context(self, context: impl fmt::Display + Send + Sync + 'static) -> Self {
        Self {
            cause: self.cause.context(context),
            retriable: self.retriable,
        }
    }

    pub fn into_cause(self) -> anyhow::Error {
        self.cause
    }
}

impl fmt::Display for ConnectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.cause, formatter)
    }
}

impl Error for ConnectionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.cause.source()
    }
}

impl Retriable for ConnectionError {
    fn is_retriable(&self) -> bool {
        self.retriable
    }
}
