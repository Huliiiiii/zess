use std::{borrow::Cow, collections::HashMap, sync::Arc};

use zess_git::{DiffSide, IndexSnapshot, StagedLines};
use zess_protocol::resource::{GitComparison, GitComparisonOutcome};

use super::*;
use crate::documents::{OptimisticIndex, workspace_relative_document_path};
use crate::pages::live_diff::{ComparisonLines, stage_worktree_changes};

#[derive(Clone, PartialEq, Eq)]
struct File {
    buffer: u64,
    path: String,
}

struct Reading {
    file: File,
    revision: u64,
}

struct Comparison {
    baseline: Arc<IndexSnapshot>,
    lines: ComparisonLines,
}

struct CachedComparison {
    path: String,
    revision: u64,
    comparison: Option<Comparison>,
}

pub(super) struct Gutter {
    pages: Pages,
    workspace: String,
    active: Option<File>,
    visible: Vec<File>,
    reading: Option<Reading>,
    revision: u64,
    cache: HashMap<u64, CachedComparison>,
}

pub(super) fn file_path(state: &SessionSnapshot, id: u64) -> Option<Cow<'_, str>> {
    let buffer = state.buffers.iter().find(|buffer| buffer.id == id)?;
    let BufferKind::Text { path: Some(path) } = &buffer.kind else {
        return None;
    };
    workspace_relative_document_path(&state.workspace_root, path)
}

impl Gutter {
    fn new(pages: &Pages, workspace: &str) -> Self {
        let mut pages = pages.sibling();
        pages.set_source_buffer(None);
        pages.set_focused(false);
        pages.open("git-gutter", json!({}));
        Self {
            pages,
            workspace: workspace.to_owned(),
            active: None,
            visible: Vec::new(),
            reading: None,
            revision: 0,
            cache: HashMap::new(),
        }
    }

    fn next_read(&self) -> Option<&File> {
        if let Some(file) = self.active.as_ref()
            && self
                .cache
                .get(&file.buffer)
                .is_none_or(|cached| cached.path != file.path || cached.revision != self.revision)
        {
            return (!self.reading.as_ref().is_some_and(|read| &read.file == file)).then_some(file);
        }
        if self.reading.is_some() {
            return None;
        }
        self.visible.iter().find(|file| {
            self.cache
                .get(&file.buffer)
                .is_some_and(|cached| cached.path == file.path && cached.revision != self.revision)
        })
    }

    fn read(&mut self, file: File) {
        let target = self.pages.git_worktree_target(&file.path);
        self.pages.open_git_comparison(DiffSide::Unstaged, target);
        self.reading = Some(Reading {
            file,
            revision: self.revision,
        });
    }

    fn publish(
        &mut self,
        file: File,
        baseline: IndexSnapshot,
        predicted: Option<ComparisonLines>,
    ) -> ComparisonLines {
        let previous = self.cache.remove(&file.buffer);
        let previous = previous
            .filter(|cached| cached.path == file.path)
            .and_then(|cached| cached.comparison);
        let lines = predicted.unwrap_or_else(|| match previous {
            Some(previous) if previous.baseline.text == baseline.text => previous.lines,
            Some(previous) => ComparisonLines::replacing(&previous.lines, previous.baseline),
            None => ComparisonLines::default(),
        });
        self.cache.insert(
            file.buffer,
            CachedComparison {
                path: file.path,
                revision: self.revision,
                comparison: Some(Comparison {
                    baseline: Arc::new(baseline),
                    lines: lines.clone(),
                }),
            },
        );
        if self
            .reading
            .as_ref()
            .is_some_and(|read| read.file.buffer == file.buffer)
        {
            self.reading = None;
        }
        lines
    }

    fn comparison(&self, buffer: u64, path: &str) -> Option<&Comparison> {
        let entry = self.cache.get(&buffer).filter(|entry| entry.path == path)?;
        entry.comparison.as_ref()
    }
}

impl Workbench {
    pub(super) fn read_git_gutter(&mut self) {
        if let Some(file) = self.git_gutter.as_ref().and_then(Gutter::next_read)
            && !self.reading_git_worktree(&file.path)
        {
            let file = file.clone();
            self.git_gutter.as_mut().unwrap().read(file);
        }
    }

    fn git_gutter_for(&mut self, root: &str) -> &mut Gutter {
        if self
            .git_gutter
            .as_ref()
            .is_some_and(|gutter| gutter.workspace != root)
        {
            self.git_gutter.take().unwrap().pages.discard();
        }
        self.git_gutter
            .get_or_insert_with(|| Gutter::new(&self.pages, root))
    }

    pub(super) fn ensure_git_gutter(&mut self, state: &SessionSnapshot) {
        let file_for = |pane: DocumentPane| {
            if !self.git_gutter_enabled(pane)
                || self.git_comparison_pane(pane)
                || matches!(self.pane_surface(pane.view_id), PaneSurface::Excerpts(_))
            {
                return None;
            }
            Some(File {
                buffer: pane.buffer_id,
                path: file_path(state, pane.buffer_id)?.into_owned(),
            })
        };
        let file = self
            .active_pane()
            .filter(|_| self.pages.scope().is_none())
            .and_then(file_for);
        if file.is_none() && self.git_gutter.is_none() {
            return;
        }
        let panes = if let Some(pane) = self.maximized_pane() {
            vec![pane]
        } else {
            self.panes.as_ref().map_or_default(DocumentPanes::panes)
        };
        let visible = panes.into_iter().filter_map(file_for).collect();
        let gutter = self.git_gutter_for(&state.workspace_root);
        gutter.active = file;
        gutter.visible = visible;
        self.read_git_gutter();
    }

    pub(super) fn retain_git_gutter(&mut self, state: &SessionSnapshot, documents: &[u64]) {
        if let Some(gutter) = &mut self.git_gutter {
            gutter.cache.retain(|buffer, _| documents.contains(buffer));
        }
        if self
            .git_gutter
            .as_ref()
            .is_some_and(|gutter| gutter.workspace != state.workspace_root)
        {
            self.git_gutter.take().unwrap().pages.discard();
        }
    }

    pub(super) fn cache_git_worktree(
        &mut self,
        root: &str,
        buffer: u64,
        path: &str,
        baseline: &IndexSnapshot,
        predicted: Option<ComparisonLines>,
    ) -> ComparisonLines {
        if root.is_empty() {
            return predicted.unwrap_or_default();
        }
        self.git_gutter_for(root).publish(
            File {
                buffer,
                path: path.into(),
            },
            baseline.clone(),
            predicted,
        )
    }

    pub(super) fn refresh_git_gutter(&mut self) {
        self.invalidate_git_gutter(None);
        self.read_git_gutter();
    }

    pub(super) fn invalidate_git_gutter(&mut self, paths: Option<&[String]>) {
        if let Some(gutter) = &mut self.git_gutter {
            let previous = gutter.revision;
            gutter.revision += 1;
            if let Some(paths) = paths {
                for cached in gutter.cache.values_mut() {
                    if cached.revision == previous && !paths.contains(&cached.path) {
                        cached.revision = gutter.revision;
                    }
                }
                if let Some(reading) = &mut gutter.reading
                    && reading.revision == previous
                    && !paths.contains(&reading.file.path)
                {
                    reading.revision = gutter.revision;
                }
            }
        }
    }

    pub(super) fn reconnect_git_gutter(&mut self) {
        if let Some(gutter) = &mut self.git_gutter {
            gutter.pages.reconnect();
            gutter.reading = None;
            self.refresh_git_gutter();
        }
    }

    pub(super) fn git_gutter_subscription(&self, id: u64) -> bool {
        self.git_gutter_subscription_id() == Some(id)
    }

    pub(super) fn git_gutter_subscription_id(&self) -> Option<u64> {
        self.git_gutter.as_ref()?.pages.subscription()
    }

    pub(super) fn apply_git_gutter_update(
        &mut self,
        update: ResourceUpdate,
        state: &SessionSnapshot,
    ) -> GitWorktreeChanges {
        let gutter = self.git_gutter.as_mut().unwrap();
        let publication = gutter.pages.apply(update);
        if let Some(outcome) = publication.git_comparison {
            let Some(read) = gutter.reading.take() else {
                return publication.git_worktree_changes;
            };
            if read.revision == gutter.revision
                && file_path(state, read.file.buffer).as_deref() == Some(read.file.path.as_str())
            {
                if let GitComparisonOutcome::Document(document) = outcome
                    && document.buffer_id == read.file.buffer
                    && let GitComparison::Unstaged { target, baseline } = document.comparison
                    && target.path == read.file.path
                {
                    self.publish_git_worktree(
                        &state.workspace_root,
                        document.buffer_id,
                        &read.file.path,
                        &baseline,
                    );
                } else {
                    gutter.cache.insert(
                        read.file.buffer,
                        CachedComparison {
                            path: read.file.path,
                            revision: read.revision,
                            comparison: None,
                        },
                    );
                }
            }
            self.read_git_gutter();
        } else if publication
            .requests
            .contains(&HostRequest::RefreshGitGutter)
        {
            self.refresh_git_gutter();
        }
        publication.git_worktree_changes
    }

    pub(super) fn poll_git_gutter(&self) -> bool {
        let (Some(gutter), Some(panes)) = (&self.git_gutter, &self.panes) else {
            return false;
        };
        let mut changed = false;
        for pane in panes.panes() {
            if self.git_comparison_pane(pane) {
                continue;
            }
            if let Some(comparison) = gutter
                .cache
                .get(&pane.buffer_id)
                .and_then(|entry| entry.comparison.as_ref())
                && let Some(document) = self.documents.text(pane.buffer_id)
            {
                let baseline = comparison.baseline.clone();
                changed |= comparison
                    .lines
                    .poll(document, move || baseline.text.clone());
                if let Some(index) = self.documents.optimistic_index(pane.buffer_id)
                    && index.expected == comparison.baseline.index
                {
                    let text = index.text.clone();
                    changed |= index.lines.poll(document, move || (*text).clone());
                }
            }
        }
        changed
    }

    fn git_gutter_comparison(
        &self,
        pane: DocumentPane,
        state: &SessionSnapshot,
    ) -> Option<&Comparison> {
        let gutter = self
            .git_gutter
            .as_ref()
            .filter(|gutter| gutter.workspace == state.workspace_root)?;
        gutter.comparison(pane.buffer_id, &file_path(state, pane.buffer_id)?)
    }

    pub(super) fn git_gutter_is_ready(&self, pane: DocumentPane, state: &SessionSnapshot) -> bool {
        self.git_gutter_comparison(pane, state).is_some()
            && file_path(state, pane.buffer_id)
                .is_some_and(|path| !self.pages.git_path_pending(&path))
    }

    fn git_gutter_enabled(&self, pane: DocumentPane) -> bool {
        self.file_layer() != Some(pane)
            && self
                .editor
                .catalog()
                .is_some_and(|catalog| catalog.implementation("git.sidebar").is_some())
    }

    pub(super) fn git_gutter_reserved(&self, pane: DocumentPane, state: &SessionSnapshot) -> bool {
        self.git_gutter_enabled(pane) && file_path(state, pane.buffer_id).is_some()
    }

    pub(super) fn git_gutter_lines(
        &self,
        pane: DocumentPane,
        state: &SessionSnapshot,
    ) -> Option<&ComparisonLines> {
        let comparison = self.git_gutter_comparison(pane, state)?;
        Some(
            self.gutter_prediction(pane, comparison)
                .map_or(&comparison.lines, |index| &index.lines),
        )
    }

    fn gutter_prediction(
        &self,
        pane: DocumentPane,
        comparison: &Comparison,
    ) -> Option<&OptimisticIndex> {
        let index = self.documents.optimistic_index(pane.buffer_id)?;
        let document = self.documents.text(pane.buffer_id)?;
        (index.expected == comparison.baseline.index && index.lines.ready(document))
            .then_some(index)
    }

    pub(super) fn file_gutter_lines(
        &self,
        pane: DocumentPane,
        state: &SessionSnapshot,
    ) -> Option<(&ComparisonLines, Option<&StagedLines>)> {
        let comparison = self.git_gutter_comparison(pane, state)?;
        let staged = comparison.baseline.staged.as_ref();
        // Without HEAD, the prediction only covers the latest edit to the Index.
        if let Some(index) = self.gutter_prediction(pane, comparison)
            && (index.head.is_some() || staged.is_some_and(|lines| lines.changes.is_empty()))
        {
            return Some((&index.lines, Some(&index.staged)));
        }
        Some((&comparison.lines, staged))
    }

    pub(super) fn git_gutter_has_hunk(&self, pane: DocumentPane, state: &SessionSnapshot) -> bool {
        self.git_gutter_is_ready(pane, state)
            && self
                .git_gutter_lines(pane, state)
                .is_some_and(|lines| lines.has_worktree_hunk(pane, &self.documents))
    }

    pub(super) fn git_gutter_command(
        &mut self,
        name: &str,
        pane: DocumentPane,
        state: &SessionSnapshot,
    ) -> Result<bool> {
        let (Some(path), Some(gutter)) = (
            file_path(state, pane.buffer_id),
            self.git_gutter
                .as_ref()
                .filter(|gutter| gutter.workspace == state.workspace_root),
        ) else {
            return Ok(false);
        };
        let Some(comparison) = gutter.comparison(pane.buffer_id, &path) else {
            return Ok(false);
        };
        if matches!(
            name,
            "diff.apply-selection" | "git.diff.stage-hunk" | "git.diff.restore-hunk"
        ) {
            ensure!(
                !self.pages.git_path_pending(&path),
                "wait for Git to finish updating this file"
            );
        }
        match name {
            "diff.apply-selection" | "git.diff.stage-hunk" | "git.diff.restore-hunk"
                if self
                    .documents
                    .text(pane.buffer_id)
                    .is_some_and(|text| text.view(pane.view_id).mode() == "select") =>
            {
                let changes = comparison.lines.selected_changes(
                    pane,
                    &comparison.baseline.text,
                    &self.documents,
                )?;
                if name == "git.diff.restore-hunk" {
                    ensure!(
                        gutter.cache[&pane.buffer_id].revision == gutter.revision,
                        "wait for the Git comparison to finish"
                    );
                    crate::pages::live_diff::restore_worktree_changes(
                        pane,
                        &mut self.documents,
                        &comparison.baseline.text,
                        &changes,
                    )?;
                    self.keep_edited_document(pane);
                } else {
                    stage_worktree_changes(
                        pane,
                        &path,
                        &comparison.baseline.index,
                        comparison.baseline.text.clone(),
                        &mut self.documents,
                        changes,
                    )?;
                }
            }
            "git.diff.stage-hunk" | "diff.apply-selection" => {
                comparison.lines.stage_hunk(
                    pane,
                    &path,
                    &comparison.baseline,
                    &mut self.documents,
                )?;
            }
            "git.diff.restore-hunk" => {
                ensure!(
                    gutter.cache[&pane.buffer_id].revision == gutter.revision,
                    "wait for the Git comparison to finish"
                );
                comparison.lines.restore_hunk(
                    pane,
                    &comparison.baseline.text,
                    &mut self.documents,
                )?;
                self.keep_edited_document(pane);
            }
            name if let Some(motion) = zess_plugin::HunkMotion::parse(name) => {
                let lines = self.git_gutter_lines(pane, state).unwrap().clone();
                self.jump(|workbench| {
                    lines.move_worktree_hunk(pane, motion, &mut workbench.documents)
                })?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
