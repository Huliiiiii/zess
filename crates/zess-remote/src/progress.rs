use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum RemoteStage {
    DetectingPlatform,
    CheckingInstalledServer,
    CheckingCache,
    Downloading,
    Uploading,
    Installing,
    Connecting,
    Ready,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum RemoteProgress {
    Stage(RemoteStage),
    Transfer {
        stage: RemoteStage,
        completed: u64,
        total: Option<u64>,
    },
    Diagnostic(String),
}

/// Receives connection events from I/O threads; implementations must return promptly.
pub trait ProgressReporter: Send + Sync {
    fn report(&self, event: RemoteProgress);
}
