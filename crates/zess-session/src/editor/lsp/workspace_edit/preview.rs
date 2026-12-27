use std::{collections::HashSet, path::Path, sync::mpsc::Receiver};

use anyhow::{Result, ensure};
use helix_core::{Change, Transaction};
use zess_protocol::{
    CodeActionChange, CodeActionChangeId, CodeActionPreviewFile, CodeActionSelection,
};

use super::{PendingEdit, PreparedEdit, Session, Stage, Target, background, poll};

type Preview = (PreparedPreview, Vec<CodeActionPreviewFile>);

pub(in crate::editor::lsp) struct PendingPreview(PreviewStage);

enum PreviewStage {
    Preparing(PendingEdit),
    Comparing(Receiver<Result<Preview>>),
}

impl PendingPreview {
    pub(in crate::editor::lsp) const fn new(edit: PendingEdit) -> Self {
        Self(PreviewStage::Preparing(edit))
    }

    pub(in crate::editor::lsp) fn try_prepare(
        &mut self,
        session: &Session,
    ) -> Option<Result<Preview>> {
        self.advance(session).transpose()
    }

    fn advance(&mut self, session: &Session) -> Result<Option<Preview>> {
        match &mut self.0 {
            PreviewStage::Preparing(edit) => {
                let Some(edits) = edit.try_prepare(session)? else {
                    return Ok(None);
                };
                let root = session.workspace.clone();
                self.0 = PreviewStage::Comparing(background(move || {
                    Ok(PreparedPreview::compare(edits, &root))
                })?);
                Ok(None)
            }
            PreviewStage::Comparing(result_rx) => poll(result_rx),
        }
    }
}

pub(in crate::editor::lsp) struct PreparedPreview {
    files: Vec<PreviewFile>,
}

impl PreparedPreview {
    fn compare(mut edits: Vec<PreparedEdit>, root: &Path) -> Preview {
        edits.sort_unstable_by(|a, b| a.location.path.cmp(&b.location.path));
        let mut files = Vec::with_capacity(edits.len());
        let mut display = Vec::new();
        let mut next_id = 0;
        for edit in edits {
            // Applying the whole action must still validate unchanged targets.
            if edit.transaction.changes().is_empty() {
                files.push(PreviewFile {
                    edit,
                    changes: Vec::new(),
                });
                continue;
            }
            let (file, preview) = PreviewFile::compare(edit, root, next_id);
            next_id += file.changes.len();
            files.push(file);
            display.push(preview);
        }
        (Self { files }, display)
    }

    pub(in crate::editor::lsp) fn select(
        self,
        session: &Session,
        selection: CodeActionSelection,
    ) -> Result<PendingEdit> {
        let selected = match selection {
            CodeActionSelection::All => None,
            CodeActionSelection::Selected(ids) => {
                ensure!(!ids.is_empty(), "no code action changes selected");
                let total: usize = self.files.iter().map(|file| file.changes.len()).sum();
                let mut selected = HashSet::new();
                for id in ids {
                    ensure!(id.0 < total, "unknown code action change");
                    ensure!(selected.insert(id), "duplicate code action change");
                }
                Some(selected)
            }
        };

        let root = session.workspace.clone();
        let filesystem = session.services.borrow().file_system();
        let edits = background(move || {
            self.files
                .into_iter()
                .filter_map(|file| file.select(selected.as_ref()))
                .map(|mut edit| {
                    // The following read covers all notifications up to this point,
                    // including the initial refresh when the watch was registered.
                    edit.take_file_change();
                    edit.revalidate(&root, filesystem.as_ref())?;
                    Ok(edit)
                })
                .collect()
        })?;
        Ok(PendingEdit(Stage::Revalidating(edits)))
    }
}

struct PreviewFile {
    edit: PreparedEdit,
    changes: Vec<(CodeActionChangeId, Change)>,
}

impl PreviewFile {
    fn compare(edit: PreparedEdit, root: &Path, first_id: usize) -> (Self, CodeActionPreviewFile) {
        let mut after = edit.before.clone();
        assert!(
            edit.transaction.apply(&mut after),
            "the transaction was built from the preview baseline"
        );
        let before = edit.before.to_string();
        let after = after.to_string();
        let hunks = zess_git::compare_lines(&before, &after);
        let old = line_offsets(&before);
        let new = line_offsets(&after);
        let mut displayed_end = 0;
        let (changes, display) = hunks
            .iter()
            .enumerate()
            .map(|(index, hunk)| {
                let id = CodeActionChangeId(first_id + index);
                let start = hunk.original.start;
                let end = hunk.original.end;
                let previous = start.saturating_sub(1).max(displayed_end);
                let next = hunks
                    .get(index + 1)
                    .map_or(old.len() - 1, |h| h.original.start);
                displayed_end = (end + 1).min(next);
                let added = &after[new[hunk.modified.start]..new[hunk.modified.end]];
                let change = (
                    edit.before.byte_to_char(old[start]),
                    edit.before.byte_to_char(old[end]),
                    if added.is_empty() {
                        None
                    } else {
                        Some(added.into())
                    },
                );
                let display = CodeActionChange {
                    id,
                    original_line: start,
                    modified_line: hunk.modified.start,
                    context_before: before[old[previous]..old[start]].to_owned(),
                    removed: before[old[start]..old[end]].to_owned(),
                    added: added.to_owned(),
                    context_after: before[old[end]..old[displayed_end]].to_owned(),
                };
                ((id, change), display)
            })
            .unzip();

        let path = edit
            .location
            .path
            .strip_prefix(root)
            .expect("workspace edit paths were resolved inside the workspace");
        let display = CodeActionPreviewFile {
            path: path.to_string_lossy().into_owned(),
            modified_before_edit: matches!(edit.target, Target::Open { modified: true, .. }),
            changes: display,
        };
        (Self { edit, changes }, display)
    }

    fn select(mut self, selected: Option<&HashSet<CodeActionChangeId>>) -> Option<PreparedEdit> {
        if let Some(selected) = selected {
            let total = self.changes.len();
            self.changes.retain(|(id, _)| selected.contains(id));
            if self.changes.is_empty() {
                return None;
            }
            if self.changes.len() < total {
                self.edit.transaction = Transaction::change(
                    &self.edit.before,
                    self.changes.into_iter().map(|(_, change)| change),
                );
            }
        }
        Some(self.edit)
    }
}

// Match compare_lines even when the rope recognizes additional line endings.
fn line_offsets(text: &str) -> Vec<usize> {
    let mut offsets = vec![0];
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        offset += line.len();
        offsets.push(offset);
    }
    offsets
}
