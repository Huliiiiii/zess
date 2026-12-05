use std::{error::Error, fmt, sync::Arc};

use serde::{Deserialize, Serialize, Serializer};

/// Formats the error chain for a legacy field that exposes a string.
pub fn serialize_error_message<S: Serializer>(
    error: &anyhow::Error,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&format_args!("{error:#}"))
}

/// Formats an optional error chain for a legacy field that exposes a string.
pub fn serialize_optional_error_message<S: Serializer>(
    error: &Option<anyhow::Error>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match error {
        Some(error) => serialize_error_message(error, serializer),
        None => serializer.serialize_none(),
    }
}

/// The messages of an error and its sources for transport across a process boundary.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ErrorReport {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ErrorReport>>,
}

impl ErrorReport {
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: None,
        }
    }

    pub fn capture(error: &anyhow::Error) -> Self {
        Self::from_error(error.as_ref())
    }

    pub fn from_error(error: &dyn Error) -> Self {
        Self {
            message: error.to_string(),
            source: error
                .source()
                .map(|source| Box::new(Self::from_error(source))),
        }
    }
}

impl Error for ErrorReport {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.as_deref().map(|source| source as &dyn Error)
    }
}

impl fmt::Display for ErrorReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)?;
        if formatter.alternate() {
            let mut source = self.source.as_deref();
            while let Some(report) = source {
                write!(formatter, ": {}", report.message)?;
                source = report.source.as_deref();
            }
        }
        Ok(())
    }
}

/// One native error observed by multiple consumers of a shared result.
#[derive(Clone, Debug)]
pub struct SharedError(Arc<anyhow::Error>);

impl SharedError {
    pub fn as_error(&self) -> &anyhow::Error {
        &self.0
    }
}

impl From<anyhow::Error> for SharedError {
    fn from(error: anyhow::Error) -> Self {
        Self(Arc::new(error))
    }
}

impl Error for SharedError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.as_error().source()
    }
}

impl fmt::Display for SharedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_error(), formatter)
    }
}
