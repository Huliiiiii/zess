use anyhow::{Context, Result, bail};
use serde_json::Value;
use zess_plugin::{HostRequest, MiniBufferMode};
use zess_services::{AppliedOperations, DirectoryEntryKind};

use super::{Entry, Model, Operation, Services};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FilePrompt {
    Create,
    Rename,
    Find,
}

impl FilePrompt {
    pub(super) fn from_purpose(purpose: &str) -> Option<Self> {
        match purpose {
            "create" => Some(Self::Create),
            "rename" => Some(Self::Rename),
            "find" => Some(Self::Find),
            _ => None,
        }
    }

    pub(super) fn request(self, text: String) -> HostRequest {
        let (purpose, key_scope, mode) = match self {
            Self::Create => ("create", None, MiniBufferMode::Text),
            Self::Rename => ("rename", None, MiniBufferMode::Text),
            Self::Find => ("find", Some("files.find".into()), MiniBufferMode::Query),
        };
        HostRequest::MiniBuffer {
            purpose: purpose.into(),
            text,
            mode,
            key_scope,
            confirmation: None,
        }
    }
}

pub(super) enum FilePromptResult<'a> {
    Create(&'a str),
    Rename(Option<&'a str>),
    FindAccepted,
    FindCancelled,
}

impl<'a> FilePromptResult<'a> {
    pub(super) fn parse(argument: &'a Value) -> Result<Option<Self>> {
        let purpose = argument["purpose"]
            .as_str()
            .context("Files prompt result requires a string purpose")?;
        let Some(prompt) = FilePrompt::from_purpose(purpose) else {
            return Ok(None);
        };
        let text = argument["text"]
            .as_str()
            .context("Files prompt result requires a string text value")?;
        let cancelled = argument["cancelled"]
            .as_bool()
            .context("Files prompt result requires a boolean cancelled value")?;
        let submitted = (!cancelled && !text.is_empty()).then_some(text);
        Ok(match prompt {
            FilePrompt::Create => submitted.map(Self::Create),
            FilePrompt::Rename => Some(Self::Rename(submitted)),
            FilePrompt::Find if cancelled => Some(Self::FindCancelled),
            FilePrompt::Find => Some(Self::FindAccepted),
        })
    }
}

enum TargetKind {
    PendingCreation { directory: bool },
    Existing(DirectoryEntryKind),
}

pub(super) struct EditTarget {
    path: String,
    kind: TargetKind,
}

impl EditTarget {
    fn rename(&self, creation: Option<bool>, to: &str) -> Result<Operation> {
        Ok(match self.kind {
            TargetKind::PendingCreation { directory } if creation == Some(directory) => {
                Operation::Create {
                    path: to.trim_end_matches('/').into(),
                    directory,
                }
            }
            TargetKind::Existing(kind) if creation.is_none() => Operation::Rename {
                path: self.path.clone(),
                to: to.into(),
                directory: Some(kind == DirectoryEntryKind::Directory),
            },
            _ => bail!("Selected path is unavailable: {}", self.path),
        })
    }
}

impl Model {
    fn pending_creation(&self, selected: &str) -> Option<bool> {
        self.pending.iter().find_map(|operation| match operation {
            Operation::Create { path, directory } if path == selected => Some(*directory),
            _ => None,
        })
    }

    pub(super) fn edit_targets<'a>(
        &self,
        selected: &[String],
        entry: impl Fn(&str) -> Option<&'a Entry>,
    ) -> Result<Vec<EditTarget>> {
        selected
            .iter()
            .map(|path| {
                let kind = if let Some(directory) = self.pending_creation(path) {
                    TargetKind::PendingCreation { directory }
                } else {
                    let entry = entry(path)
                        .with_context(|| format!("Selected path is unavailable: {path}"))?;
                    TargetKind::Existing(entry.kind)
                };
                Ok(EditTarget {
                    path: path.clone(),
                    kind,
                })
            })
            .collect()
    }

    fn replace_pending(&mut self, services: &Services, candidate: Vec<Operation>) -> Result<()> {
        services.borrow().validate_file_operations(&candidate)?;
        self.pending = candidate.into();
        Ok(())
    }

    pub(super) fn plan_create(&mut self, services: &Services, text: &str) -> Result<()> {
        let path = text.trim_end_matches('/');
        let mut candidate = self.pending.as_ref().clone();
        candidate.retain(|operation| operation.path() != path);
        candidate.push(Operation::Create {
            path: path.into(),
            directory: text.ends_with('/'),
        });
        self.replace_pending(services, candidate)
    }

    fn plan_rename<'a>(
        &mut self,
        services: &Services,
        destinations: impl Iterator<Item = (&'a EditTarget, &'a str)>,
    ) -> Result<()> {
        let mut candidate = self.pending.as_ref().clone();
        let mut renames = Vec::new();
        for (source, to) in destinations {
            candidate.retain(|operation| operation.path() != source.path);
            renames.push(source.rename(self.pending_creation(&source.path), to)?);
        }
        candidate.extend(renames);
        self.replace_pending(services, candidate)
    }

    pub(super) fn plan_delete(
        &mut self,
        services: &Services,
        targets: Vec<EditTarget>,
    ) -> Result<()> {
        let mut candidate = self.pending.as_ref().clone();
        for target in targets {
            candidate.retain(|operation| operation.path() != target.path);
            if let TargetKind::Existing(kind) = target.kind {
                candidate.push(Operation::Delete {
                    path: target.path,
                    directory: kind == DirectoryEntryKind::Directory,
                });
            }
        }
        self.replace_pending(services, candidate)
    }

    pub(super) fn undo_pending(&mut self, selected: &[String]) {
        std::rc::Rc::make_mut(&mut self.pending)
            .retain(|operation| !selected.iter().any(|path| path == operation.path()));
    }

    pub(super) fn save(&mut self, services: &Services) -> Result<Option<zess_error::SharedError>> {
        let AppliedOperations {
            remaining, error, ..
        } = services.borrow_mut().apply_file_operations(&self.pending)?;
        self.pending = remaining.into();
        Ok(error.map(Into::into))
    }
}

struct Rename {
    source: EditTarget,
    destination: String,
}

pub(super) struct RenameSession {
    current: EditTarget,
    remaining: std::vec::IntoIter<EditTarget>,
    destinations: Vec<Rename>,
}

impl RenameSession {
    pub(super) fn start(targets: Vec<EditTarget>) -> Option<Self> {
        let mut remaining = targets.into_iter();
        Some(Self {
            current: remaining.next()?,
            remaining,
            destinations: Vec::new(),
        })
    }

    pub(super) fn prompt(&self, model: &Model) -> HostRequest {
        let path = &self.current.path;
        let text = model
            .pending
            .iter()
            .find_map(|operation| match operation {
                Operation::Rename { path: from, to, .. } if from == path => Some(to),
                _ => None,
            })
            .unwrap_or(path);
        FilePrompt::Rename.request(text.clone())
    }

    pub(super) fn submit(
        &mut self,
        text: &str,
        model: &mut Model,
        services: &Services,
    ) -> Result<Option<HostRequest>> {
        if let Some(next) = self.remaining.next() {
            let source = std::mem::replace(&mut self.current, next);
            self.destinations.push(Rename {
                source,
                destination: text.into(),
            });
            return Ok(Some(self.prompt(model)));
        }

        let destinations = self
            .destinations
            .iter()
            .map(|rename| (&rename.source, rename.destination.as_str()))
            .chain(std::iter::once((&self.current, text)));
        model.plan_rename(services, destinations)?;
        Ok(None)
    }
}
