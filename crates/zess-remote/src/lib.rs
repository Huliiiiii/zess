mod artifact;
mod askpass;
mod bootstrap;
mod connection;
mod multiplexed_ssh;
mod mux;
mod progress;
mod ssh;

#[cfg(test)]
mod tests;

pub use artifact::{GithubReleaseArtifacts, ServerArtifact, ServerArtifacts, ServerTarget};
pub use askpass::{
    AskpassBroker, AskpassConfig, SshPrompt, SshPromptHandler, SshPromptKind, run_askpass,
};
#[doc(hidden)]
pub use bootstrap::{BootstrapCache, ProxyLaunch, ProxyMode};
pub use bootstrap::{InstalledSshBootstrap, ServerBootstrap, SshBootstrap};
pub use connection::SshConnection;
pub use multiplexed_ssh::{SshMux, open_server_mux, ssh_transport_profile};
pub use mux::{Mux, MuxReader, MuxRole, MuxStream, MuxWriter};
pub use progress::{ProgressReporter, RemoteProgress, RemoteStage};
pub use ssh::{Connector, ProxyReady, SshConnector, SshTarget, handshake_proxy};

use std::{
    fmt::Write as _,
    io::{BufRead, Write},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zess_error::ErrorReport;
use zess_protocol::{Retriable, ServerMessage, SessionId};

fn sha256_hex(digest: sha2::digest::Output<sha2::Sha256>) -> String {
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in &digest {
        write!(hex, "{byte:02x}").expect("formatting into a String should succeed");
    }
    hex
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProxyHello {
    #[serde(flatten)]
    pub message: ServerMessage,
    #[serde(default)]
    pub create_and_attach: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionReplacement {
    pub session_id: SessionId,
    pub name: Option<String>,
    pub workspace: String,
    pub protocol_version: u32,
    pub attached: bool,
    pub modified: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum SessionReplacementDecision {
    Replace { session_id: SessionId },
    Cancel,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyFailureRetry {
    #[default]
    Allowed,
    RequiresIntervention,
}

impl Retriable for ProxyFailureRetry {
    fn is_retriable(&self) -> bool {
        matches!(self, Self::Allowed)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProxyHandshake {
    Ready {
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaced_protocol: Option<u32>,
    },
    Failed {
        #[serde(flatten)]
        error: ErrorReport,
        #[serde(default)]
        retry: ProxyFailureRetry,
    },
    ConfirmReplacement {
        session: SessionReplacement,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProxyRequest {
    pub operation: ProxyOperation,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replacement_confirmation: bool,
}

impl ProxyRequest {
    pub const fn new(operation: ProxyOperation) -> Self {
        Self {
            operation,
            replacement_confirmation: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionOpening {
    BySelector,
    Selected {
        endpoint: String,
        config: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "kebab-case")]
pub enum ProxyOperation {
    AttachSession {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opening: Option<SessionOpening>,
    },
    Attach {
        workspace: String,
        files: Vec<String>,
        config: Option<String>,
    },
    CreateAndAttach {
        name: String,
        workspace: String,
        config: Option<String>,
    },
    List,
    WorkspaceSessions {
        workspace: String,
    },
    Start {
        name: Option<String>,
        workspace: String,
        config: Option<String>,
        files: Vec<String>,
    },
    Restart {
        session_id: Option<String>,
        workspace: Option<String>,
        config: Option<String>,
        force: bool,
    },
    Stop {
        target: StopTarget,
        force: bool,
    },
    StopInstance {
        endpoint: String,
        session_id: zess_protocol::SessionId,
    },
    RestartInstance {
        endpoint: String,
        session_id: zess_protocol::SessionId,
        config: Option<String>,
    },
    Status,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StopTarget {
    Session(String),
    Workspace(String),
}

/// Sends the initial workspace/management request before the protocol stream.
pub fn write_request(writer: &mut impl Write, request: &impl Serialize) -> anyhow::Result<()> {
    zess_ipc::framing::write(writer, request)?;
    writer.flush()?;
    Ok(())
}

/// Reads exactly the initial request, leaving the protocol bytes in the reader.
pub fn read_request<T: DeserializeOwned>(reader: &mut impl BufRead) -> anyhow::Result<T> {
    let bytes = zess_ipc::framing::read(reader, 1024 * 1024)?
        .ok_or_else(|| anyhow::anyhow!("remote proxy request missing"))?;
    Ok(zess_ipc::framing::decode(&bytes)?)
}
