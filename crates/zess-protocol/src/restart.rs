use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::{ClientWorkspace, workspace_view::WorkspaceView};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RestartWorkspace {
    pub workspace: ClientWorkspace,
    pub documents: BTreeMap<u64, RestartDocument>,
    pub view: Option<WorkspaceView>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RestartDocument {
    Clean(Option<PathBuf>),
    New { path: PathBuf },
    Modified(RestartDraft),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RestartDraft {
    pub text: String,
    pub source: DraftSource,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DraftSource {
    Scratch,
    New(PathBuf),
    Saved {
        path: PathBuf,
        target: PathBuf,
        contents: String,
    },
}
