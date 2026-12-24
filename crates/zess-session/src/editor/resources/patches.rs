use std::collections::HashMap;

use super::*;
use zess_git::{DiffSide, DiffSource, DiffTarget, PatchRequest};
use zess_protocol::resource::{PagePatch, ProjectChange};

#[derive(Default)]
pub(super) struct PublishedPatches {
    files: Vec<(DiffSide, DiffTarget, String)>,
    staged: HashMap<DiffTarget, (u64, String)>,
    revision: u64,
    ready: bool,
}

impl PublishedPatches {
    pub(super) fn publish_staged_comparison(&mut self, target: DiffTarget, raw: String) -> u64 {
        if let Some((revision, previous)) = self.staged.get(&target)
            && raw == *previous
        {
            return *revision;
        }
        self.revision += 1;
        self.staged.insert(target, (self.revision, raw));
        self.revision
    }

    pub(super) fn update(&mut self, requests: &[HostRequest]) -> Option<u64> {
        for request in requests.iter().rev() {
            match request {
                HostRequest::PreviewGroup { panes, .. } => return self.publish(panes),
                HostRequest::Preview { .. } | HostRequest::PreviewPending => {
                    self.ready = false;
                    return None;
                }
                _ => {}
            }
        }
        None
    }

    fn publish(&mut self, panes: &[PreviewPane]) -> Option<u64> {
        if panes.iter().any(PreviewPane::loading) {
            self.ready = false;
            return None;
        }
        let files = panes
            .iter()
            .filter_map(|pane| {
                let PreviewPane::View {
                    content: PreviewContent::GitDiff { diff },
                    ..
                } = pane
                else {
                    return None;
                };
                let DiffSource::Changes { side } = diff.source else {
                    return None;
                };
                Some(
                    diff.files
                        .iter()
                        .map(move |file| (side, &file.target, &file.raw)),
                )
            })
            .flatten();
        if !files.clone().eq(self
            .files
            .iter()
            .map(|(side, target, raw)| (*side, target, raw)))
        {
            self.files = files
                .map(|(side, target, raw)| (side, target.clone(), raw.clone()))
                .collect();
            self.revision += 1;
        }
        self.ready = !self.files.is_empty();
        self.ready.then_some(self.revision)
    }

    fn resolve_project_change(&self, change: &ProjectChange) -> Result<zess_git::ProjectEdit> {
        use zess_git::ProjectEdit;

        Ok(match change {
            ProjectChange::Patch(selection) => ProjectEdit::Patch(self.resolve(selection)?),
            ProjectChange::Unstage {
                revision,
                target,
                ranges,
            } => {
                let (_, raw) = self
                    .staged
                    .get(target)
                    .filter(|(published, _)| published == revision)
                    .context("Git preview changed; select the changes again")?;
                ProjectEdit::Unstage {
                    target: target.clone(),
                    raw: raw.clone(),
                    ranges: ranges.clone(),
                }
            }
            ProjectChange::StageDeletion { path, index } => ProjectEdit::StageDeletion {
                path: path.clone(),
                index: index.clone(),
            },
        })
    }

    fn resolve(&self, selection: &PagePatch) -> Result<PatchRequest> {
        let target = &selection.target;
        let raw = if selection.side == DiffSide::Staged && !self.staged.is_empty() {
            self.staged
                .get(target)
                .filter(|(revision, _)| *revision == selection.revision)
                .map(|(_, raw)| raw)
        } else if self.ready && self.revision == selection.revision {
            self.files
                .iter()
                .find(|(side, file, _)| *side == selection.side && file == target)
                .map(|(_, _, raw)| raw)
        } else {
            None
        }
        .context("Git preview changed; select the changes again")?;
        Ok(PatchRequest {
            side: selection.side,
            path: target.path.clone(),
            original_path: target.original_path.clone(),
            raw: raw.clone(),
            rows: selection.rows.clone(),
        })
    }
}

impl Session {
    pub(in crate::editor) fn dispatch_patch_page(
        &mut self,
        buffer: BufferId,
        event: &str,
        argument: Value,
    ) -> Result<()> {
        if let Some((&id, _)) = self
            .client_state
            .resources
            .active
            .iter()
            .find(|(_, page)| page.buffer == buffer)
        {
            self.dispatch_page(id, event, argument)?;
        }
        Ok(())
    }

    pub(in crate::editor) fn apply_page_patch(
        &mut self,
        id: u64,
        selection: &PagePatch,
    ) -> Result<()> {
        let page = self
            .client_state
            .resources
            .active
            .get(&id)
            .context("page subscription is closed")?;
        let patch = page.patches.resolve(selection)?;
        self.start_git_patch(
            git_patch::PatchTarget::Subscription {
                buffer: page.buffer,
            },
            patch,
        )?;
        self.render_patch_progress(id);
        Ok(())
    }

    pub(in crate::editor) fn apply_project_changes(
        &mut self,
        id: u64,
        changes: &[ProjectChange],
    ) -> Result<()> {
        let page = self
            .client_state
            .resources
            .active
            .get(&id)
            .context("page subscription is closed")?;
        anyhow::ensure!(
            page.source.kind.as_str() == "git-sidebar",
            "project changes require a Git comparison"
        );
        let edits = changes
            .iter()
            .map(|change| page.patches.resolve_project_change(change))
            .collect::<Result<Vec<_>>>()?;
        let paths: Vec<_> = changes
            .iter()
            .map(|change| change.path().to_owned())
            .collect();
        self.start_git_patch_task(
            git_patch::PatchTarget::Subscription {
                buffer: page.buffer,
            },
            paths.clone(),
            "Git index updated",
            |services| services.start_project_changes(paths, edits),
        )?;
        self.render_patch_progress(id);
        Ok(())
    }

    pub(in crate::editor) fn stage_worktree_deletion(
        &mut self,
        id: u64,
        path: &str,
        index: zess_git::IndexIdentity,
    ) -> Result<()> {
        let page = self
            .client_state
            .resources
            .active
            .get(&id)
            .context("page subscription is closed")?;
        anyhow::ensure!(
            page.source.kind.as_str() == "git-sidebar",
            "staging a deleted file requires a Git comparison"
        );
        self.start_git_patch_task(
            git_patch::PatchTarget::Subscription {
                buffer: page.buffer,
            },
            vec![path.into()],
            "Git index updated",
            |services| services.start_worktree_deletion(path.into(), index),
        )?;
        self.render_patch_progress(id);
        Ok(())
    }

    pub(in crate::editor) fn restore_worktree_deletion(
        &mut self,
        id: u64,
        path: &str,
        index: zess_git::IndexIdentity,
    ) -> Result<()> {
        let page = self
            .client_state
            .resources
            .active
            .get(&id)
            .context("page subscription is closed")?;
        anyhow::ensure!(
            page.source.kind.as_str() == "git-sidebar",
            "restoring a deleted file requires a Git comparison"
        );
        self.start_git_patch_task(
            git_patch::PatchTarget::Subscription {
                buffer: page.buffer,
            },
            vec![path.into()],
            "Restored deleted file from the index",
            |services| services.start_restore_worktree_deletion(path.into(), index),
        )?;
        self.render_patch_progress(id);
        Ok(())
    }

    fn render_patch_progress(&mut self, id: u64) {
        if let Err(error) = self.dispatch_page(id, "render", Value::Null) {
            let generation = self.client_state.resources.active[&id].input.generation;
            self.client_state
                .resources
                .publish_error(id, generation, &error);
        }
    }
}
