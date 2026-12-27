use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
};

use anyhow::{Context, Result, bail, ensure};
use helix_core::{Assoc, Rope, Transaction};
use helix_lsp_types::{
    DocumentChangeOperation, DocumentChanges, OneOf, TextEdit, Url, WorkspaceEdit,
};
use zess_platform::FileSystem;
use zess_plugin::BufferId;
use zess_text::TextBuffer;

use super::{Encoding, ServerInstance};
use crate::editor::{Buffer, Session, files::FileWatch, project_history::PendingTransaction};

#[cfg(test)]
mod tests;

#[derive(Clone)]
struct OpenDocument {
    buffer: BufferId,
    version: u64,
    servers: smallvec::SmallVec<[ServerInstance; 2]>,
}

#[derive(Clone, Copy)]
struct Revision {
    buffer: BufferId,
    version: u64,
    synchronized: bool,
}

#[derive(Clone)]
pub(super) struct WorkspaceSnapshot {
    documents: Arc<HashMap<PathBuf, OpenDocument>>,
}

impl WorkspaceSnapshot {
    pub(super) fn capture(session: &Session) -> Self {
        let documents = session
            .buffers
            .iter()
            .filter_map(|(&buffer, contents)| Self::document(session, buffer, contents))
            .collect();
        Self {
            documents: Arc::new(documents),
        }
    }

    pub(super) fn advance(&mut self, session: &Session, transaction: &PendingTransaction) {
        // A queued edit for another document still targets its original revision.
        let committed = transaction
            .edited_buffers()
            .filter_map(|buffer| Self::document(session, buffer, session.buffers.get(&buffer)?));
        Arc::make_mut(&mut self.documents).extend(committed);
    }

    fn document(
        session: &Session,
        buffer: BufferId,
        contents: &Buffer,
    ) -> Option<(PathBuf, OpenDocument)> {
        let Buffer::Text(text) = contents else {
            return None;
        };
        let path = text.path()?;
        session.is_switchable_buffer(buffer).then(|| {
            let version = text.document_version();
            let servers = session
                .language_servers
                .synchronized_servers(buffer, version)
                .collect();
            (
                path.to_owned(),
                OpenDocument {
                    buffer,
                    version,
                    servers,
                },
            )
        })
    }

    fn resolve_path(&self, uri: &Url, root: &Path, filesystem: &dyn FileSystem) -> Result<PathBuf> {
        ensure!(
            !uri.as_str().contains(['?', '#']),
            "workspace edit requires a file URI"
        );
        let path = uri
            .to_file_path()
            .ok()
            .context("workspace edit requires a file URI")?;
        let path = match filesystem.canonicalize(&path) {
            Ok(target) => {
                let metadata = filesystem.metadata(&target)?;
                ensure!(
                    metadata.is_file() && !metadata.permissions().readonly(),
                    "{} is not a writable file",
                    target.display()
                );
                target
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent = path.parent().context("missing workspace edit directory")?;
                let name = path
                    .file_name()
                    .context("missing workspace edit file name")?;
                let target = filesystem.canonicalize(parent)?.join(name);
                ensure!(
                    self.documents.contains_key(&target)
                        && filesystem
                            .symlink_metadata(&target)
                            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
                    "workspace edit cannot create {}",
                    target.display()
                );
                target
            }
            Err(error) => return Err(error.into()),
        };
        ensure!(
            path.starts_with(root),
            "workspace edit leaves the workspace: {}",
            path.display()
        );
        Ok(path)
    }
}

struct FileEdits {
    path: PathBuf,
    revision: Option<Revision>,
    edits: Vec<TextEdit>,
}

impl FileEdits {
    fn resolve(
        edit: WorkspaceEdit,
        snapshot: &WorkspaceSnapshot,
        server: ServerInstance,
        root: &Path,
        filesystem: &dyn FileSystem,
    ) -> Result<Vec<Self>> {
        // The untagged TextEdit variant can deserialize an annotated edit as plain text.
        ensure!(
            edit.change_annotations
                .as_ref()
                .is_none_or(|annotations| annotations
                    .values()
                    .all(|annotation| annotation.needs_confirmation != Some(true))),
            "workspace edits requiring confirmation are not supported"
        );

        let mut paths = HashSet::new();
        let mut resolve = |uri: Url, version: Option<i32>, edits: Vec<TextEdit>| -> Result<Self> {
            let path = snapshot.resolve_path(&uri, root, filesystem)?;
            ensure!(
                paths.insert(path.clone()),
                "multiple edits for document {}",
                path.display()
            );
            let revision = snapshot.documents.get(&path).map(|document| Revision {
                buffer: document.buffer,
                version: document.version,
                synchronized: document.servers.contains(&server),
            });
            if let Some(version) = version {
                ensure!(
                    revision
                        .is_some_and(|r| r.synchronized && u64::try_from(version) == Ok(r.version)),
                    "workspace edit has a stale version for {}",
                    path.display()
                );
            }
            Ok(Self {
                path,
                revision,
                edits,
            })
        };

        let changes = match edit.document_changes {
            None => {
                return edit
                    .changes
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(uri, edits)| resolve(uri, None, edits))
                    .collect();
            }
            Some(DocumentChanges::Edits(changes)) => changes,
            Some(DocumentChanges::Operations(operations)) => operations
                .into_iter()
                .map(|operation| match operation {
                    DocumentChangeOperation::Edit(change) => Ok(change),
                    DocumentChangeOperation::Op(_) => {
                        bail!("workspace file operations are unsupported")
                    }
                })
                .collect::<Result<Vec<_>>>()?,
        };
        changes
            .into_iter()
            .map(|change| {
                let edits = change
                    .edits
                    .into_iter()
                    .map(|edit| match edit {
                        OneOf::Left(edit) => edit,
                        OneOf::Right(annotated) => annotated.text_edit,
                    })
                    .collect();
                resolve(
                    change.text_document.uri,
                    change.text_document.version,
                    edits,
                )
            })
            .collect()
    }
}

fn current_document<'a>(
    session: &'a Session,
    path: &Path,
    revision: Option<Revision>,
) -> Result<Option<(Revision, &'a TextBuffer)>> {
    let current = session.workspace_document_at(path);
    ensure!(
        current == revision.map(|r| r.buffer),
        "workspace document changed: {}",
        path.display()
    );
    let Some(revision) = revision else {
        return Ok(None);
    };
    let text = session
        .document(revision.buffer)
        .expect("workspace documents should be text buffers");
    ensure!(!text.readonly(), "{} is read-only", path.display());
    ensure!(
        text.document_version() == revision.version,
        "{} changed during the workspace edit",
        path.display()
    );
    ensure!(
        revision.synchronized || (text.has_saved_file_snapshot() && !text.modified()),
        "language server has not received the unsaved contents of {}",
        path.display()
    );
    Ok(Some((revision, text)))
}

enum Source {
    Open(Revision, Rope),
    File(FileWatch),
}

struct PreparedEdit {
    path: PathBuf,
    target: Target,
    transaction: Transaction,
}

enum Target {
    Open(Revision),
    File(FileWatch, Rope),
}

impl PreparedEdit {
    fn prepare(
        path: PathBuf,
        source: Source,
        edits: Vec<TextEdit>,
        encoding: Encoding,
        filesystem: &dyn FileSystem,
    ) -> Result<Self> {
        let read_file = || -> Result<String> {
            let (target, text) = filesystem.read_text_file(&path)?;
            ensure!(
                target == path,
                "workspace edit target changed: {}",
                path.display()
            );
            Ok(text)
        };
        let (target, rope) = match source {
            Source::Open(revision, rope) => {
                if !revision.synchronized {
                    ensure!(
                        rope == read_file()?.as_str(),
                        "workspace document differs from disk: {}",
                        path.display()
                    );
                }
                (Target::Open(revision), rope)
            }
            Source::File(watch) => {
                let rope = Rope::from_str(&read_file()?);
                (Target::File(watch, rope.clone()), rope)
            }
        };
        let offset = |position| {
            encoding
                .strict_offset(&rope, position)
                .with_context(|| format!("invalid workspace edit position in {}", path.display()))
        };
        let mut changes = edits
            .into_iter()
            .map(|edit| {
                let start = offset(edit.range.start)?;
                let end = offset(edit.range.end)?;
                ensure!(
                    start <= end,
                    "reversed workspace edit range in {}",
                    path.display()
                );
                let replacement = if edit.new_text.is_empty() {
                    None
                } else {
                    Some(edit.new_text.into())
                };
                Ok((start, end, replacement))
            })
            .collect::<Result<Vec<_>>>()?;
        // Preserve the server's order for insertions at the same offset.
        changes.sort_by_key(|&(start, _, _)| start);
        ensure!(
            changes.windows(2).all(|pair| pair[0].1 <= pair[1].0),
            "overlapping workspace edits in {}",
            path.display()
        );
        let changes_text = |(start, end, insert): &helix_core::Change| {
            rope.slice(*start..*end) != insert.as_deref().unwrap_or_default()
        };
        let transaction = Transaction::change(&rope, changes.into_iter().filter(changes_text));
        // Helix combines adjacent changes. A replacement and a deletion can
        // restore the original span even when both edits change it in isolation.
        let mut transaction =
            Transaction::change(&rope, transaction.changes_iter().filter(changes_text));
        // Disjoint edits can also cancel by shifting repeated text.
        let length = rope.len_chars();
        if !transaction.changes().is_empty()
            && transaction.changes().map_pos(length, Assoc::After) == length
        {
            let mut edited = rope.clone();
            assert!(
                transaction.apply(&mut edited),
                "the transaction was built from this document"
            );
            if edited == rope {
                transaction = Transaction::new(&rope);
            }
        }
        Ok(Self {
            path,
            target,
            transaction,
        })
    }

    fn apply_all(
        session: &mut Session,
        edits: Vec<Self>,
        transaction: &mut PendingTransaction,
    ) -> Result<()> {
        transaction.validate_continuation(session)?;
        for edit in &edits {
            let revision = match edit.target {
                Target::Open(revision) => Some(revision),
                Target::File(..) => None,
            };
            current_document(session, &edit.path, revision)?;
        }

        for edit in edits {
            if edit.transaction.changes().is_empty() {
                continue;
            }
            let buffer = match edit.target {
                Target::Open(revision) => revision.buffer,
                Target::File(watch, rope) => {
                    let text = TextBuffer::from_saved_file(
                        &edit.path,
                        edit.path.clone(),
                        rope,
                        session.services.borrow().file_system(),
                        session.syntax_provider.clone(),
                    );
                    session.register_file_buffer(text, watch)
                }
            };
            let text = session
                .buffers
                .get_mut(&buffer)
                .and_then(Buffer::text)
                .expect("each validated workspace edit should target a text buffer");
            transaction.commit(buffer, text, edit.transaction);
            session.register_workspace_buffer(buffer);
        }
        Ok(())
    }
}

fn background<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<Receiver<Result<T>>> {
    let (result_tx, result_rx) = mpsc::channel();
    thread::Builder::new()
        .name("zess-workspace-edit".into())
        .spawn(move || {
            let _ = result_tx.send(work());
        })?;
    Ok(result_rx)
}

fn poll<T>(result_rx: &Receiver<Result<T>>) -> Result<Option<T>> {
    match result_rx.try_recv() {
        Ok(result) => result.map(Some),
        Err(TryRecvError::Empty) => Ok(None),
        Err(TryRecvError::Disconnected) => bail!("workspace edit worker stopped"),
    }
}

pub(super) struct PendingEdit(Stage);

enum Stage {
    Resolving(Receiver<Result<Vec<FileEdits>>>, Encoding),
    Preparing(Receiver<Result<Vec<PreparedEdit>>>),
}

impl PendingEdit {
    pub(super) fn start(
        session: &Session,
        snapshot: &WorkspaceSnapshot,
        edit: WorkspaceEdit,
        encoding: Encoding,
        server: ServerInstance,
    ) -> Result<Self> {
        let root = session.workspace.clone();
        let filesystem = session.services.borrow().file_system();
        let snapshot = snapshot.clone();
        let resolved = background(move || {
            FileEdits::resolve(edit, &snapshot, server, &root, filesystem.as_ref())
        })?;
        Ok(Self(Stage::Resolving(resolved, encoding)))
    }

    pub(super) fn try_apply(
        &mut self,
        session: &mut Session,
        transaction: &mut PendingTransaction,
    ) -> Option<Result<()>> {
        self.advance(session, transaction).transpose()
    }

    fn advance(
        &mut self,
        session: &mut Session,
        transaction: &mut PendingTransaction,
    ) -> Result<Option<()>> {
        match &self.0 {
            Stage::Resolving(result_rx, encoding) => {
                let Some(files) = poll(result_rx)? else {
                    return Ok(None);
                };
                let mut services = session.services.borrow_mut();
                let filesystem = services.file_system();
                let inputs = files
                    .into_iter()
                    .map(|file| {
                        let source = match current_document(session, &file.path, file.revision)? {
                            Some((revision, text)) => Source::Open(revision, text.rope().clone()),
                            None => Source::File(FileWatch::new(&file.path, &mut services)?),
                        };
                        Ok((file.path, source, file.edits))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let encoding = *encoding;
                self.0 = Stage::Preparing(background(move || {
                    inputs
                        .into_iter()
                        .map(|(path, source, edits)| {
                            PreparedEdit::prepare(
                                path,
                                source,
                                edits,
                                encoding,
                                filesystem.as_ref(),
                            )
                        })
                        .collect()
                })?);
                Ok(None)
            }
            Stage::Preparing(result_rx) => poll(result_rx)?
                .map(|edits| PreparedEdit::apply_all(session, edits, transaction))
                .transpose(),
        }
    }
}
