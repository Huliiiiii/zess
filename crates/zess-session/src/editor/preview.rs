use super::ScrollMode;
use super::commands::PreviewCommand;
use super::pages::{
    PreviewPublication, PreviewSlots, PreviewSurface, RenderTarget, Slot, SlotContent,
};
use super::*;
use zess_services::{QueryRequest, QueryResult};

enum SourceLine {
    ExplicitPath {
        path: String,
        line: usize,
    },
    Worktree {
        path: String,
        line: usize,
    },
    Commit {
        commit: String,
        path: String,
        line: usize,
    },
}

pub(super) struct PendingDiffSource {
    operation_id: Option<String>,
    origin: ViewId,
    buffer: BufferId,
    handle: u64,
    presentation: SnapshotPresentation,
    line: usize,
}

impl Session {
    pub(super) fn focus_diff(&mut self, id: ViewId) {
        let view = self.client_state.views.get_mut(&id).unwrap();
        if view.location.diff_presentation != diff::Presentation::Rendered {
            return;
        }
        let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] else {
            return;
        };
        if diff.mapped_rendering() {
            if view.location.scroll_mode == ScrollMode::UserControlled {
                let visible = view.location.scroll
                    ..view
                        .location
                        .scroll
                        .saturating_add(view.viewport_height.max(1));
                view.location
                    .diff_selection
                    .focus_visible(diff.index(diff::Presentation::Rendered), visible);
                view.location.scroll_mode = ScrollMode::FollowSelection;
            }
            return;
        }
        if view.location.scroll_mode == ScrollMode::UserControlled {
            let selection = diff.raw_selection_at_rendered(view.location.scroll);
            let current = view.location.diff_selection.row();
            let same_file = current
                .and_then(|row| diff.file_at(row))
                .map(|file| &file.target)
                == selection
                    .row()
                    .and_then(|row| diff.file_at(row))
                    .map(|file| &file.target);
            if !same_file {
                view.location.diff_selection = selection;
            }
        }
        view.location.diff_presentation = diff::Presentation::Raw;
        view.location.scroll = view.location.diff_selection.row().unwrap_or(0);
        view.location.horizontal_scroll = 0;
        view.location.scroll_mode = ScrollMode::FollowSelection;
    }

    pub(super) fn blur_diff(&mut self, id: ViewId) {
        let Some(view) = self.client_state.views.get_mut(&id) else {
            return;
        };
        let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] else {
            return;
        };
        if diff.rendered.is_some() {
            if view.location.diff_presentation == diff::Presentation::Raw {
                if diff.mapped_rendering() {
                    view.location.diff_selection.reconcile(
                        diff,
                        diff,
                        diff::Presentation::Raw,
                        diff::Presentation::Rendered,
                    );
                    view.location.scroll = view.location.diff_selection.row().unwrap_or(0);
                } else {
                    view.location.scroll = diff.rendered_row_at_raw(
                        view.location
                            .diff_selection
                            .row()
                            .unwrap_or(view.location.scroll),
                    );
                }
                view.location.horizontal_scroll = 0;
            }
            view.location.diff_presentation = diff::Presentation::Rendered;
            view.location.scroll_mode = ScrollMode::UserControlled;
        }
    }

    pub(super) fn preview_source(&self, target: ViewId) -> Option<ViewId> {
        let page = self.client_state.views.page(target);
        (page.main.id != target).then_some(page.main.id)
    }

    pub(super) fn preview_target(&self, source: ViewId) -> Option<ViewId> {
        self.client_state
            .views
            .previews(self.client_state.views.page_id(source))
            .and_then(|previews| {
                previews
                    .members
                    .iter()
                    .find(|slot| slot.id == previews.active)
                    .and_then(Slot::view)
                    .or_else(|| previews.members.iter().find_map(Slot::view))
                    .map(|view| view.id)
            })
    }

    pub(super) fn active_preview(&self, source: ViewId) -> Option<RenderTarget> {
        let page = self.client_state.views.page_id(source);
        let previews = self.client_state.views.previews(page)?;
        Some(
            previews
                .members
                .iter()
                .find(|slot| slot.id == previews.active)?
                .target(page),
        )
    }

    pub(super) fn load_plugin_file(&mut self, path: &str) -> Result<BufferId> {
        let path = self.plugin_file_path(path)?;
        self.load_file(&path)
    }

    pub(super) fn plugin_file_path(&self, path: &str) -> Result<PathBuf> {
        let absolute = self.absolute(Path::new(path));
        let absolute = self
            .services
            .borrow()
            .file_system()
            .canonicalize(&absolute)
            .unwrap_or(absolute);
        let authorized = self.buffers.values().any(|buffer| {
            matches!(buffer, Buffer::Text(text) if text.path() == Some(absolute.as_path()))
        });
        if !absolute.starts_with(&self.workspace) && !authorized {
            bail!("plugin file request is outside the workspace");
        }
        Ok(absolute)
    }

    pub(super) fn open_file_layer(
        &mut self,
        parent: ViewId,
        path: &str,
        line: usize,
    ) -> Result<()> {
        if self.client_state.views.child(parent).is_some() {
            bail!("view already has a layer");
        }
        self.focus_view(parent)?;
        let path = self.plugin_file_path(path)?;
        self.cancel_input_context()?;
        let parent = self.client_state.focus;
        anyhow::ensure!(
            self.client_state.views.child(parent).is_none(),
            "view already has a layer"
        );
        let buffer = self.open_file_buffer(&path)?;
        let child = self.create_page(buffer);
        self.client_state.views.attach_layer(
            child,
            super::LayerAttachment {
                parent,
                content: LayerContent::File,
                presentation: LayerPresentation::Fullscreen,
            },
        );
        self.focus_view(child)?;
        self.buffers
            .get_mut(&buffer)
            .and_then(Buffer::text)
            .unwrap()
            .goto_line(child, line);
        self.remember_text();
        Ok(())
    }

    fn retire_preview(&mut self, source: ViewId, id: ViewId, view: View) {
        if let Some(child) = self.client_state.views.child(id) {
            self.reparent_layer_to_source(child, source);
        }
        self.retire_view(id, view);
    }

    fn retire_preview_slot(&mut self, source: ViewId, slot: Slot) {
        match slot.content {
            SlotContent::Surface(surface) => self.remove_unused_preview_buffer(surface.buffer),
            SlotContent::View { view, .. } => self.retire_preview(source, view.id, view),
        }
    }

    pub(super) fn remove_unused_preview_buffer(&mut self, buffer: BufferId) {
        if self.buffers.get(&buffer).is_some_and(Buffer::is_preview)
            && !self.client_state.views.references_buffer(buffer)
        {
            self.buffers.remove(&buffer);
        }
    }

    pub(super) fn close_preview(&mut self, page: PageId) -> Result<()> {
        let source = self.client_state.views.main(page);
        let focused = self
            .client_state
            .views
            .previews(page)
            .is_some_and(|previews| previews.contains(self.client_state.focus));
        if focused {
            self.cancel_input_context()?;
        }
        let prompt_targets = self
            .prompts()
            .map(|prompt| prompt.target.view)
            .filter(|view| {
                self.client_state
                    .views
                    .previews(page)
                    .is_some_and(|previews| previews.contains(*view))
            })
            .collect::<Vec<_>>();
        for view in prompt_targets {
            self.cancel_prompt_for_view(view)?;
        }
        for slot in self.client_state.views.take_previews(page) {
            self.retire_preview_slot(source, slot);
        }
        if focused {
            self.activate_view(source);
        }
        Ok(())
    }

    pub(super) fn show_preview(
        &mut self,
        page: PageId,
        path: String,
        content: PreviewContent,
        focus: bool,
    ) -> Result<()> {
        self.show_preview_group(
            page,
            vec![PreviewPane::View {
                id: "main".into(),
                path,
                content,
                header: String::new(),
                key_scope: None,
                loading: false,
            }],
            PreviewLayout::Rows,
            focus,
        )
    }

    pub(super) fn show_preview_group(
        &mut self,
        page: PageId,
        panes: Vec<PreviewPane>,
        layout: PreviewLayout,
        focus: bool,
    ) -> Result<()> {
        let source = self.client_state.views.main(page);
        if panes.is_empty() {
            return self.close_preview(page);
        }
        let mut ids = HashSet::new();
        if panes.iter().any(|pane| !ids.insert(pane.id().to_owned())) {
            bail!("preview pane ids must be unique");
        }
        let active = self
            .client_state
            .views
            .previews(page)
            .map(|previews| previews.active.clone());
        let mut previous = self
            .client_state
            .views
            .previews(page)
            .map(|previews| {
                previews
                    .members
                    .iter()
                    .map(|slot| (slot.id.clone(), slot.view().map(|view| view.id)))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut members = Vec::new();
        let mut retained_views = Vec::new();
        for pane in panes {
            let is_view = matches!(pane, PreviewPane::View { .. });
            let matching = previous
                .iter()
                .position(|(id, view)| id == pane.id() && view.is_some() == is_view);
            let reusable = matching.or_else(|| {
                previous
                    .iter()
                    .position(|(id, view)| !ids.contains(id) && view.is_some() == is_view)
            });
            let previous = reusable.map(|index| previous.remove(index));
            match pane {
                PreviewPane::Surface {
                    id,
                    path,
                    header,
                    loading,
                    content,
                } => {
                    let old = previous
                        .as_ref()
                        .and_then(|(slot, _)| self.client_state.views.surface(page, slot))
                        .map(|surface| surface.buffer);
                    let buffer = self.update_surface_content(old, path, content)?;
                    let viewport = previous
                        .and_then(|(slot, _)| self.client_state.views.surface_mut(page, &slot))
                        .map(|surface| std::mem::take(&mut surface.viewport))
                        .unwrap_or_default();
                    members.push((
                        id,
                        Some(SlotContent::Surface(PreviewSurface {
                            buffer,
                            header,
                            loading,
                            viewport,
                        })),
                    ));
                }
                PreviewPane::View {
                    id,
                    path,
                    header,
                    loading,
                    content,
                    key_scope,
                } => {
                    let target = self.update_preview_content(
                        page,
                        &id,
                        previous.and_then(|(_, view)| view),
                        path,
                        content,
                    )?;
                    let view = self.client_state.views.get_mut(&target).unwrap();
                    view.location.display.header = header;
                    view.location.display.loading = loading;
                    view.location.options["key-scope"] = json!(key_scope);
                    retained_views.push((members.len(), target));
                    members.push((id, None));
                }
            }
        }
        let removed_focus = self
            .client_state
            .views
            .previews(page)
            .is_some_and(|previews| previews.contains(self.client_state.focus))
            && !retained_views
                .iter()
                .any(|(_, target)| *target == self.client_state.focus);
        if removed_focus {
            self.cancel_input_context()?;
            self.activate_view(source);
        }
        let prompt_targets = self
            .prompts()
            .map(|prompt| prompt.target.view)
            .filter(|view| {
                self.client_state
                    .views
                    .previews(page)
                    .is_some_and(|previews| previews.contains(*view))
                    && !retained_views.iter().any(|(_, target)| target == view)
            })
            .collect::<Vec<_>>();
        for view in prompt_targets {
            self.cancel_prompt_for_view(view)?;
        }
        let mut retired = self.client_state.views.take_previews(page);
        for (index, target) in retained_views {
            let position = retired
                .iter()
                .position(|slot| slot.view().is_some_and(|view| view.id == target))
                .unwrap();
            let slot = retired.remove(position);
            let SlotContent::View { view, .. } = slot.content else {
                unreachable!()
            };
            members[index].1 = Some(SlotContent::View { view });
        }
        let members = members
            .into_iter()
            .map(|(id, content)| Slot {
                id,
                content: content.unwrap(),
            })
            .collect::<Vec<_>>();
        let active = active
            .filter(|active| members.iter().any(|slot| &slot.id == active))
            .unwrap_or_else(|| members[0].id.clone());
        self.client_state.views.set_previews(
            page,
            PreviewSlots {
                publication: PreviewPublication::Ready,
                members,
                active,
                layout,
            },
        );
        for slot in retired {
            self.retire_preview_slot(source, slot);
        }
        if focus && self.client_state.focus == source {
            if let Some(target) = self.preview_target(source) {
                self.focus_view(target)?;
            }
        }
        self.invalidate_prompt()?;
        Ok(())
    }

    fn preview_buffer(&self, path: &str, content: PreviewContent) -> Result<Buffer> {
        Ok(match content {
            PreviewContent::Text { text } => {
                let mut text = TextBuffer::new_preview_with_capabilities(
                    &text,
                    &self.absolute(Path::new(&path)),
                    self.services.borrow().file_system(),
                    self.syntax_provider.clone(),
                );
                text.set_readonly(true);
                Buffer::PreviewText {
                    path: path.to_owned(),
                    snapshot: None,
                    text,
                }
            }
            PreviewContent::Diff { text } => Buffer::PreviewDiff {
                path: path.to_owned(),
                diff: diff::Diff::new(text),
            },
            PreviewContent::GitDiff { diff } => Buffer::PreviewDiff {
                path: path.to_owned(),
                diff: diff::Diff::from_git(diff, &self.workspace),
            },
            PreviewContent::Snapshot { snapshot } => {
                let mut text = TextBuffer::new_preview_with_capabilities(
                    &snapshot.text,
                    &self.absolute(Path::new(&snapshot.id.path)),
                    self.services.borrow().file_system(),
                    self.syntax_provider.clone(),
                );
                text.set_readonly(true);
                Buffer::PreviewText {
                    path: snapshot.id.path.clone(),
                    snapshot: Some(snapshot.id),
                    text,
                }
            }
            PreviewContent::Directory {
                rows,
                column_alignment,
            } => Buffer::PreviewRows {
                kind: PreviewRowKind::Directory,
                path: path.to_owned(),
                display: Display {
                    title: path.to_owned(),
                    rows,
                    column_alignment,
                    ..Display::default()
                },
            },
            PreviewContent::Rows {
                rows,
                column_alignment,
            } => Buffer::PreviewRows {
                kind: PreviewRowKind::Content,
                path: path.to_owned(),
                display: Display {
                    title: path.to_owned(),
                    rows,
                    column_alignment,
                    ..Display::default()
                },
            },
            PreviewContent::Items {
                rows,
                column_alignment,
            } => Buffer::Items {
                role: ItemsRole::Preview,
                kind: "preview".into(),
                path: path.to_owned(),
                display: Display {
                    title: path.to_owned(),
                    rows,
                    column_alignment,
                    ..Display::default()
                },
                help_context: None,
            },
            PreviewContent::Unsupported { message } => Buffer::PreviewRows {
                kind: PreviewRowKind::Unsupported,
                path: path.to_owned(),
                display: Display {
                    title: path.to_owned(),
                    rows: vec![DisplayRow {
                        text: message,
                        ..DisplayRow::default()
                    }],
                    ..Display::default()
                },
            },
        })
    }

    fn update_surface_content(
        &mut self,
        old: Option<BufferId>,
        path: String,
        content: PreviewContent,
    ) -> Result<BufferId> {
        if matches!(content, PreviewContent::Items { .. }) {
            bail!("item previews require a view");
        }
        if let Some(buffer) = old {
            let replacement = match (&self.buffers[&buffer], &content) {
                (
                    Buffer::PreviewText {
                        path: previous,
                        snapshot: None,
                        ..
                    },
                    PreviewContent::Text { text },
                ) if previous == &path => Some(text.as_str()),
                (
                    Buffer::PreviewText {
                        snapshot: Some(previous),
                        ..
                    },
                    PreviewContent::Snapshot { snapshot },
                ) if previous == &snapshot.id => Some(snapshot.text.as_str()),
                _ => None,
            };
            if let Some(contents) = replacement {
                self.buffers
                    .get_mut(&buffer)
                    .unwrap()
                    .text()
                    .unwrap()
                    .replace_readonly(contents)?;
            } else {
                let model = self.preview_buffer(&path, content)?;
                self.cancel_diff_source_for_buffer(buffer);
                self.buffers.insert(buffer, model);
            }
            Ok(buffer)
        } else {
            let model = self.preview_buffer(&path, content)?;
            Ok(self.add_buffer(model))
        }
    }

    fn update_preview_content(
        &mut self,
        page: PageId,
        slot: &str,
        target: Option<ViewId>,
        path: String,
        content: PreviewContent,
    ) -> Result<ViewId> {
        if matches!(
            content,
            PreviewContent::Diff { .. } | PreviewContent::GitDiff { .. }
        ) {
            if let Some(target) = target {
                let buffer = self.client_state.views[&target].location.buffer;
                if matches!(&self.buffers[&buffer], Buffer::PreviewDiff { path: old, diff } if old == &path && match &content {
                    PreviewContent::Diff { text } => diff.source.is_none() && diff.raw == *text,
                    PreviewContent::GitDiff { diff: incoming } => diff.matches_git(incoming),
                    _ => false,
                }) {
                    return Ok(target);
                }
                let targets = self
                    .prompts()
                    .filter(|prompt| prompt.target.buffer == buffer)
                    .map(|prompt| prompt.target.view)
                    .collect::<Vec<_>>();
                for view in targets {
                    self.cancel_prompt_for_view(view)?;
                }
            }
            if let Some(target) = target {
                self.cancel_diff_source_for_buffer(
                    self.client_state.views[&target].location.buffer,
                );
            }
            let diff = match content {
                PreviewContent::Diff { text } => diff::Diff::new(text),
                PreviewContent::GitDiff { diff } => diff::Diff::from_git(diff, &self.workspace),
                _ => unreachable!(),
            };
            let reused = target.filter(|id| matches!(&self.buffers[&self.client_state.views[id].location.buffer], Buffer::PreviewDiff { path: old, diff: previous } if old == &path && previous.source == diff.source)).map(|id| self.client_state.views[&id].location.buffer);
            let mut reselect = false;
            if let Some(buffer) = reused {
                let Buffer::PreviewDiff { diff: old, .. } = &self.buffers[&buffer] else {
                    unreachable!()
                };
                for view in self
                    .client_state
                    .views
                    .values_mut()
                    .filter(|view| view.location.buffer == buffer)
                {
                    let presentation = if diff.rendered.is_some()
                        && (view.id != self.client_state.focus || diff.mapped_rendering())
                    {
                        diff::Presentation::Rendered
                    } else {
                        diff::Presentation::Raw
                    };
                    reselect |= view.location.diff_selection.reconcile(
                        old,
                        &diff,
                        view.location.diff_presentation,
                        presentation,
                    );
                    if view.location.diff_presentation != presentation {
                        view.location.scroll = view.location.diff_selection.row().unwrap_or(0);
                        view.location.horizontal_scroll = 0;
                    } else if presentation == diff::Presentation::Rendered {
                        view.location.scroll =
                            diff.reconcile_rendered_scroll(old, view.location.scroll);
                    }
                    view.location.diff_presentation = presentation;
                }
            }
            if reselect {
                self.client_state.message =
                    "Diff layout changed; reselect changes before staging".into();
            }
            let selection = diff
                .index(if diff.mapped_rendering() {
                    diff::Presentation::Rendered
                } else {
                    diff::Presentation::Raw
                })
                .initial_selection();
            let external = diff.rendered.is_some();
            let mapped = diff.mapped_rendering();
            let first = diff
                .index
                .rows
                .iter()
                .position(|row| row.hunk.is_some())
                .unwrap_or(0);
            let buffer = if let Some(target) = target {
                let buffer = self.client_state.views[&target].location.buffer;
                if let Some(text) = self.buffers.get_mut(&buffer).and_then(Buffer::text) {
                    text.remove_view(target);
                }
                self.buffers
                    .insert(buffer, Buffer::PreviewDiff { path, diff });
                buffer
            } else {
                self.add_buffer(Buffer::PreviewDiff { path, diff })
            };
            let target = target.unwrap_or_else(|| self.create_preview(page, slot, buffer));
            for view in self
                .client_state
                .views
                .values_mut()
                .filter(|view| view.location.buffer == buffer)
            {
                if reused.is_none() {
                    view.location.diff_selection = selection.clone();
                    view.location.diff_presentation =
                        if external && (view.id != self.client_state.focus || mapped) {
                            diff::Presentation::Rendered
                        } else {
                            diff::Presentation::Raw
                        };
                    view.location.scroll =
                        if view.location.diff_presentation == diff::Presentation::Rendered {
                            0
                        } else {
                            first
                        };
                    view.location.horizontal_scroll = 0;
                }
                if !external {
                    view.location.diff_presentation = diff::Presentation::Raw;
                }
                view.location.selection = ItemSelection::default();
            }
            return Ok(target);
        }
        if let Some(target) = target {
            self.cancel_diff_source_for_buffer(self.client_state.views[&target].location.buffer);
        }
        let reused = if let Some(target) = target {
            let buffer = self.client_state.views[&target].location.buffer;
            let contents = match (&self.buffers[&buffer], &content) {
                (
                    Buffer::PreviewText {
                        path: old,
                        snapshot: None,
                        ..
                    },
                    PreviewContent::Text { text },
                ) if old == &path => Some(text.as_str()),
                (
                    Buffer::PreviewText {
                        path: old,
                        snapshot: Some(id),
                        ..
                    },
                    PreviewContent::Snapshot { snapshot },
                ) if old == &snapshot.id.path && id == &snapshot.id => Some(snapshot.text.as_str()),
                _ => None,
            };
            if let Some(contents) = contents {
                let text = self.buffers.get_mut(&buffer).unwrap().text().unwrap();
                text.replace_readonly(contents)?;
                Some(target)
            } else {
                None
            }
        } else {
            None
        };
        let target = if let Some(target) = reused {
            target
        } else {
            let mut model = self.preview_buffer(&path, content)?;
            if let Some(target) = target {
                self.cancel_prompt_for_view(target)?;
                let buffer = self.client_state.views[&target].location.buffer;
                if let Some(text) = model.text() {
                    text.set_registers(self.client_state.registers.clone());
                    for (id, view) in self.client_state.views.iter() {
                        if view.location.buffer == buffer {
                            text.ensure_view(*id);
                        }
                    }
                }
                let same_rows = match (&self.buffers[&buffer], &model) {
                    (
                        Buffer::PreviewRows {
                            kind: old_kind,
                            path: old_path,
                            ..
                        },
                        Buffer::PreviewRows { kind, path, .. },
                    ) => old_kind == kind && old_path == path,
                    (
                        Buffer::Items {
                            role: ItemsRole::Preview,
                            path: old_path,
                            ..
                        },
                        Buffer::Items {
                            role: ItemsRole::Preview,
                            path,
                            ..
                        },
                    ) => old_path == path,
                    _ => false,
                };
                self.buffers.insert(buffer, model);
                if !same_rows {
                    for view in self
                        .client_state
                        .views
                        .values_mut()
                        .filter(|view| view.location.buffer == buffer)
                    {
                        view.location.selection = ItemSelection::default();
                        view.location.scroll = 0;
                        view.location.horizontal_scroll = 0;
                        view.location.scroll_mode = ScrollMode::FollowSelection;
                    }
                }
                target
            } else {
                let buffer = self.add_buffer(model);
                self.create_preview(page, slot, buffer)
            }
        };
        let buffer = self.client_state.views[&target].location.buffer;
        let display = match &self.buffers[&buffer] {
            Buffer::PreviewRows { display, .. } => display.clone(),
            Buffer::Items { display, .. } => display.clone(),
            _ => Display {
                title: path,
                ..Display::default()
            },
        };
        for view in self
            .client_state
            .views
            .values_mut()
            .filter(|view| view.location.buffer == buffer)
        {
            let header = std::mem::take(&mut view.location.display.header);
            let loading = view.location.display.loading;
            if matches!(&self.buffers[&buffer], Buffer::Items { .. }) {
                view.project_items(&display, None);
            } else {
                view.location.set_display(display.clone());
                view.location.selection = ItemSelection::default();
            }
            view.location.display.header = header;
            view.location.display.loading = loading;
        }
        Ok(target)
    }

    pub(super) fn open_browser_source(&mut self, source: ViewId, argument: Value) -> Result<()> {
        self.focus_view(source)?;
        if !matches!(
            &self.buffers[&self.client_state.views[&source].location.buffer],
            Buffer::Data { .. } | Buffer::Items { .. }
        ) {
            bail!("command requires an item browser");
        }
        let path = argument
            .get("path")
            .and_then(Value::as_str)
            .context("browser.open-source requires a path")?;
        let line = argument.get("line").and_then(Value::as_u64).unwrap_or(0) as usize;
        let buffer = self.load_plugin_file(path)?;
        self.switch_buffer(buffer)?;
        self.buffers
            .get_mut(&buffer)
            .and_then(Buffer::text)
            .unwrap()
            .goto_line(source, line);
        self.remember_text();
        Ok(())
    }

    pub(super) fn move_preview(&mut self, origin: ViewId, direction: ViewDirection) -> Result<()> {
        if let Some(RenderTarget::Surface { page, slot }) = self.active_preview(origin) {
            let (horizontal, vertical) = match direction {
                ViewDirection::Left => (-1, 0),
                ViewDirection::Right => (1, 0),
                ViewDirection::Up => (0, -1),
                ViewDirection::Down => (0, 1),
            };
            self.scroll_surface(page, &slot, horizontal, vertical);
            return Ok(());
        }
        let target = if self.buffers[&self.client_state.views[&origin].location.buffer].is_preview()
        {
            origin
        } else {
            let Some(target) = self.preview_target(origin) else {
                return Ok(());
            };
            if !self.client_state.views.contains_key(&target) {
                return Ok(());
            }
            target
        };
        // Input may arrive after an asynchronous preview replacement or resize,
        // before the new viewport has been published.
        self.layout_preview_view(target);
        let (horizontal, vertical) = match direction {
            ViewDirection::Left => (-1, 0),
            ViewDirection::Right => (1, 0),
            ViewDirection::Up => (0, -1),
            ViewDirection::Down => (0, 1),
        };
        let buffer = self.client_state.views[&target].location.buffer;
        match self.buffers.get_mut(&buffer).unwrap() {
            Buffer::PreviewText { text, .. } => text.scroll_view(target, horizontal, vertical),
            Buffer::PreviewDiff { diff, .. } => {
                let view = self.client_state.views.get_mut(&target).unwrap();
                view.location.scroll = view.location.scroll.saturating_add_signed(vertical).min(
                    diff.display_rows(view.location.diff_presentation)
                        .saturating_sub(view.viewport_height.max(1)),
                );
                view.location.horizontal_scroll = view
                    .location
                    .horizontal_scroll
                    .saturating_add_signed(horizontal);
                if view.location.diff_presentation == diff::Presentation::Rendered {
                    view.location.horizontal_scroll = view.location.horizontal_scroll.min(
                        diff.display_width(view.location.diff_presentation)
                            .saturating_sub(zess_ui::diff_width_inside_gutters(
                                view.viewport_width,
                            )),
                    );
                }
                view.location.scroll_mode = ScrollMode::UserControlled;
            }
            Buffer::PreviewRows { .. } => {
                let view = self.client_state.views.get_mut(&target).unwrap();
                view.location.scroll = view.location.scroll.saturating_add_signed(vertical).min(
                    view.location
                        .display
                        .rows
                        .len()
                        .saturating_sub(view.viewport_height.max(1)),
                );
                if horizontal != 0 {
                    view.location.horizontal_scroll = view
                        .location
                        .horizontal_scroll
                        .saturating_add_signed(horizontal)
                        .min(view.horizontal_scroll_limit());
                }
                view.location.scroll_mode = ScrollMode::UserControlled;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn scroll_surface(
        &mut self,
        page: PageId,
        slot: &str,
        horizontal: isize,
        vertical: isize,
    ) {
        if let Some(surface) = self.client_state.views.surface_mut(page, slot) {
            surface.viewport.scroll = surface.viewport.scroll.saturating_add_signed(vertical);
            surface.viewport.horizontal_scroll = surface
                .viewport
                .horizontal_scroll
                .saturating_add_signed(horizontal);
        }
        if let Some((_, rect)) = self.visible_rectangles().into_iter().find(|(target, _)| {
            *target
                == (RenderTarget::Surface {
                    page,
                    slot: slot.into(),
                })
        }) {
            self.layout_preview_surface(page, slot, rect);
        }
    }

    pub(super) fn focus_preview(&mut self, origin: ViewId) -> Result<()> {
        let Some(target) = self.preview_target(origin) else {
            return Ok(());
        };
        let Some(view) = self.client_state.views.get(&target) else {
            return Ok(());
        };
        if let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] {
            let view = self.client_state.views.get_mut(&target).unwrap();
            let visible = view.location.scroll
                ..view
                    .location
                    .scroll
                    .saturating_add(view.viewport_height.max(1));
            if view.location.scroll_mode == ScrollMode::UserControlled
                && view.location.diff_presentation == diff::Presentation::Raw
            {
                view.location
                    .diff_selection
                    .focus_visible(diff.index(view.location.diff_presentation), visible);
                view.location.scroll_mode = ScrollMode::FollowSelection;
            }
        }
        let view = &self.client_state.views[&target];
        match &self.buffers[&view.location.buffer] {
            Buffer::PreviewText { .. }
            | Buffer::PreviewRows { .. }
            | Buffer::PreviewDiff { .. } => self.focus_view(target)?,
            _ => {}
        }
        Ok(())
    }

    pub(super) fn begin_diff_search(&mut self, forward: bool) -> Result<()> {
        let view = &self.client_state.views[&self.client_state.focus];
        if !matches!(
            self.buffers[&view.location.buffer],
            Buffer::PreviewDiff { .. }
        ) {
            return Ok(());
        }
        self.client_state.prompt = Some(Prompt {
            kind: PromptKind::DiffSearch(diff::Search {
                forward,
                selection: view.location.diff_selection.clone(),
                scroll: view.location.scroll,
                horizontal_scroll: view.location.horizontal_scroll,
                scroll_mode: view.location.scroll_mode,
            }),
            text: String::new(),
            target: super::PromptTarget {
                view: self.client_state.focus,
                buffer: view.location.buffer,
            },
            completion: None,
            cursor: 0,
            error: None,
        });
        Ok(())
    }

    pub(super) fn search_diff(&mut self, origin: ViewId, forward: bool) -> Result<()> {
        let view = self.client_state.views.get_mut(&origin).unwrap();
        let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] else {
            return Ok(());
        };
        if let Some(pattern) = self
            .client_state
            .registers
            .search_pattern()
            .filter(|pattern| !pattern.is_empty())
        {
            if let Some(row) = diff.search(
                view.location.diff_presentation,
                &pattern,
                view.location.diff_selection.row(),
                forward,
            )? {
                view.location.diff_selection.set_head(Some(row));
                view.location.scroll_mode = ScrollMode::FollowSelection;
            }
        }
        Ok(())
    }

    pub(super) fn move_diff(&mut self, origin: ViewId, forward: bool, block: bool) -> Result<()> {
        let view = self.client_state.views.get_mut(&origin).unwrap();
        if let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] {
            view.location.diff_selection.move_by(
                diff.index(view.location.diff_presentation),
                forward,
                block,
            );
            view.location.scroll_mode = ScrollMode::FollowSelection;
        }
        Ok(())
    }

    pub(super) fn navigate_diff(&mut self, origin: ViewId, command: PreviewCommand) -> Result<()> {
        let view = self.client_state.views.get_mut(&origin).unwrap();
        let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] else {
            return Ok(());
        };
        let count = std::mem::take(&mut view.count).value();
        match command {
            PreviewCommand::DiffGotoFirst | PreviewCommand::DiffGotoLast => {
                view.location.diff_selection.move_to_edge(
                    diff.index(view.location.diff_presentation),
                    command == PreviewCommand::DiffGotoLast,
                    count,
                );
            }
            PreviewCommand::DiffPageHalfDown | PreviewCommand::DiffPageHalfUp => {
                let forward = command == PreviewCommand::DiffPageHalfDown;
                let page = zess_ui::HalfPageScroll::new(
                    view.viewport_height,
                    count.unwrap_or(1),
                    if forward {
                        zess_ui::ScrollDirection::Down
                    } else {
                        zess_ui::ScrollDirection::Up
                    },
                );
                let row = view
                    .location
                    .diff_selection
                    .row()
                    .unwrap_or(view.location.scroll);
                let target = if forward {
                    row.saturating_add(page.distance())
                } else {
                    row.saturating_sub(page.distance())
                };
                view.location
                    .diff_selection
                    .move_to(diff.index(view.location.diff_presentation), target);
                if let Some(row) = view.location.diff_selection.row() {
                    view.location.scroll = page.viewport_start(view.location.scroll, row, 5);
                }
            }
            _ => unreachable!("only diff navigation commands are dispatched here"),
        }
        view.location.scroll_mode = ScrollMode::FollowSelection;
        Ok(())
    }

    pub(super) fn select_diff_hunk(&mut self, origin: ViewId) -> Result<()> {
        let view = self.client_state.views.get_mut(&origin).unwrap();
        if let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] {
            view.location
                .diff_selection
                .select_block(diff.index(view.location.diff_presentation));
        }
        Ok(())
    }

    pub(super) fn toggle_diff_selection(&mut self, origin: ViewId) -> Result<()> {
        let view = self.client_state.views.get_mut(&origin).unwrap();
        if let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] {
            view.location
                .diff_selection
                .toggle(diff.index(view.location.diff_presentation));
        }
        Ok(())
    }

    pub(super) fn range_diff_selection(&mut self, origin: ViewId) -> Result<()> {
        let view = self.client_state.views.get_mut(&origin).unwrap();
        if matches!(
            self.buffers[&view.location.buffer],
            Buffer::PreviewDiff { .. }
        ) {
            view.location.diff_selection.toggle_range();
        }
        Ok(())
    }

    pub(super) fn cancel_diff_range_selection(&mut self, origin: ViewId) -> bool {
        let view = self.client_state.views.get_mut(&origin).unwrap();
        if matches!(
            self.buffers[&view.location.buffer],
            Buffer::PreviewDiff { .. }
        ) {
            view.location.diff_selection.cancel_range()
        } else {
            false
        }
    }

    pub(super) fn return_from_preview(&mut self, origin: ViewId) -> Result<()> {
        if self.cancel_diff_range_selection(origin) {
            return Ok(());
        }
        if let Some(source) = self.preview_source(origin) {
            self.focus_view(source)?;
        }
        Ok(())
    }

    fn ensure_diff_ready(&self, id: ViewId) -> Result<()> {
        anyhow::ensure!(
            !self.client_state.views[&id].location.display.loading,
            "wait for the current diff to finish loading"
        );
        if let Some(previews) = self
            .client_state
            .views
            .previews(self.client_state.views.page_id(id))
            && previews.contains(id)
        {
            anyhow::ensure!(
                previews.publication == PreviewPublication::Ready,
                "wait for Git previews to finish loading"
            );
        }
        Ok(())
    }

    pub(super) fn start_git_index_update(
        &mut self,
        target: PatchTarget,
        start: impl FnOnce(&NativeServices) -> Result<zess_services::PatchTask>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.client_state.git_patch.is_none(),
            "a Git index update is already running"
        );
        let task = start(&self.services.borrow())?;
        self.client_state.git_patch = Some(PendingPatch {
            operation_id: self.client_state.current_operation.clone(),
            target,
            command: task.command(),
            task,
        });
        if let Some(operation_id) = &self.client_state.current_operation {
            self.client_state
                .pending_operations
                .insert(operation_id.clone());
        }
        Ok(())
    }

    pub(super) fn apply_diff_selection(&mut self, origin: ViewId) -> Result<()> {
        let source = self
            .preview_source(origin)
            .context("staging requires a Git changes preview")?;
        self.ensure_diff_ready(origin)?;
        let view = &self.client_state.views[&origin];
        let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] else {
            bail!("staging requires a Git diff");
        };
        let zess_git::DiffSource::Changes { side } =
            diff.source.as_ref().context("this diff cannot be staged")?
        else {
            bail!("historical diffs cannot be staged");
        };
        let side = *side;
        let (file, rows) = diff.selected_patch_rows(
            view.location.diff_presentation,
            &view.location.diff_selection,
        )?;
        self.start_git_patch(
            git_patch::PatchTarget::View {
                source,
                buffer: self.client_state.views[&source].location.buffer,
            },
            zess_git::PatchRequest {
                path: file.target.path.clone(),
                original_path: file.target.original_path.clone(),
                side,
                raw: file.raw.clone(),
                rows,
            },
        )
    }

    fn diff_source(&self, id: ViewId) -> Result<SourceLine> {
        self.ensure_diff_ready(id)?;
        let view = &self.client_state.views[&id];
        let Buffer::PreviewDiff { path, diff } = &self.buffers[&view.location.buffer] else {
            bail!("source requires a diff")
        };
        let row = view
            .location
            .diff_selection
            .row()
            .context("this diff has no selected source line")?;
        let row = diff
            .raw_row(view.location.diff_presentation, row)
            .context("this diff has no selected source line")?;
        let mut line = diff.index.rows[row]
            .source_line
            .context("this diff has no selected source line")?;
        let Some(source) = &diff.source else {
            anyhow::ensure!(!path.is_empty(), "preview has no source path");
            return Ok(SourceLine::ExplicitPath {
                path: path.clone(),
                line,
            });
        };
        let file = diff.file_at(row).context("this diff has no Git source")?;
        if let Some(origin) = self.preview_source(id) {
            if *source
                == (zess_git::DiffSource::Changes {
                    side: zess_git::DiffSide::Staged,
                })
            {
                let group = self
                    .client_state
                    .views
                    .previews(self.client_state.views.page_id(origin))
                    .unwrap();
                anyhow::ensure!(
                    !group.members.iter().any(|member| member
                        .view()
                        .is_some_and(|view| view.location.display.loading)),
                    "wait for Git previews to finish loading"
                );
                for member in &group.members {
                    let Some(view) = member.view() else {
                        continue;
                    };
                    if let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer]
                        && diff.source
                            == Some(zess_git::DiffSource::Changes {
                                side: zess_git::DiffSide::Unstaged,
                            })
                    {
                        line = diff.map_old_line(Some(&file.target), line);
                    }
                }
            }
        }
        Ok(match source {
            zess_git::DiffSource::Changes { .. } => SourceLine::Worktree {
                path: file.target.path.clone(),
                line,
            },
            zess_git::DiffSource::Commit { commit } => SourceLine::Commit {
                commit: commit.clone(),
                path: file.target.path.clone(),
                line,
            },
        })
    }

    pub(super) fn edit_diff_source(&mut self, origin: ViewId) -> Result<()> {
        if !matches!(
            self.buffers[&self.client_state.views[&origin].location.buffer],
            Buffer::PreviewDiff { .. }
        ) {
            return Ok(());
        }
        self.open_diff_source(origin, SnapshotPresentation::Fullscreen)
    }

    pub(super) fn open_worktree_source(
        &mut self,
        view: ViewId,
        path: String,
        line: usize,
        presentation: SnapshotPresentation,
    ) -> Result<()> {
        let absolute = self.plugin_file_path(&path)?;
        anyhow::ensure!(
            self.services.borrow().file_system().try_exists(&absolute)?,
            "Git source file no longer exists"
        );
        self.focus_view(view)?;
        match presentation {
            SnapshotPresentation::Fullscreen => self.open_file_layer(view, &path, line),
            SnapshotPresentation::Editor => self.open_preview_path(view, path, line),
        }
    }

    fn open_diff_source(
        &mut self,
        origin: ViewId,
        presentation: SnapshotPresentation,
    ) -> Result<()> {
        match self.diff_source(origin)? {
            SourceLine::Worktree { path, line } => {
                self.open_worktree_source(origin, path, line, presentation)
            }
            SourceLine::ExplicitPath { path, line } => match presentation {
                SnapshotPresentation::Fullscreen => self.open_file_layer(origin, &path, line),
                SnapshotPresentation::Editor => self.open_preview_path(origin, path, line),
            },
            SourceLine::Commit { commit, path, line } => {
                self.cancel_diff_source(None);
                let handle = self
                    .services
                    .borrow_mut()
                    .start_query(QueryRequest::Blob { commit, path })?;
                self.client_state.pending_diff_source = Some(PendingDiffSource {
                    operation_id: self.client_state.current_operation.clone(),
                    origin: origin,
                    buffer: self.client_state.views[&origin].location.buffer,
                    handle,
                    presentation,
                    line,
                });
                if let Some(operation_id) = &self.client_state.current_operation {
                    self.client_state
                        .pending_operations
                        .insert(operation_id.clone());
                }
                Ok(())
            }
        }
    }

    fn cancel_diff_source_for_buffer(&mut self, buffer: BufferId) {
        if self
            .client_state
            .pending_diff_source
            .as_ref()
            .is_some_and(|pending| pending.buffer == buffer)
        {
            self.cancel_diff_source(None);
        }
    }

    pub(super) fn cancel_diff_source(&mut self, origin: Option<ViewId>) {
        if self
            .client_state
            .pending_diff_source
            .as_ref()
            .is_some_and(|pending| origin.is_none_or(|origin| pending.origin == origin))
            && let Some(pending) = self.client_state.pending_diff_source.take()
        {
            self.services.borrow_mut().cancel_query(pending.handle);
            if let Some(operation_id) = pending.operation_id {
                self.finish_operation(
                    operation_id,
                    zess_protocol::CommandOutcome::Failed {
                        message: "operation cancelled".into(),
                    },
                );
            }
        }
    }

    pub(super) fn poll_diff_source(&mut self) -> bool {
        let Some(pending) = &self.client_state.pending_diff_source else {
            return false;
        };
        if self.client_state.focus != pending.origin
            || !self
                .client_state
                .views
                .get(&pending.origin)
                .is_some_and(|view| view.location.buffer == pending.buffer)
        {
            self.cancel_diff_source(None);
            return false;
        }
        let result = self.services.borrow_mut().poll_query(pending.handle);
        let result = match result {
            Ok(zess_services::QueryPoll::Pending) => return false,
            Ok(zess_services::QueryPoll::Ready(result)) => result.map_err(anyhow::Error::msg),
            Err(error) => Err(error),
        };
        let pending = self.client_state.pending_diff_source.take().unwrap();
        let opened = match result {
            Ok(QueryResult::Snapshot { snapshot }) => {
                let source = match pending.presentation {
                    SnapshotPresentation::Fullscreen => pending.origin,
                    SnapshotPresentation::Editor => self
                        .preview_source(pending.origin)
                        .unwrap_or(pending.origin),
                };
                self.open_snapshot(source, snapshot, pending.presentation)
                    .map(|()| {
                        let id = self.client_state.focus;
                        let buffer = self.client_state.views[&id].location.buffer;
                        if let Some(text) = self.buffers.get_mut(&buffer).and_then(Buffer::text) {
                            text.goto_line(id, pending.line);
                        }
                    })
            }
            Ok(QueryResult::Unsupported { message }) => Err(anyhow::anyhow!(message)),
            Ok(_) => Err(anyhow::anyhow!(
                "historical file query returned another kind of result"
            )),
            Err(error) => Err(error),
        };
        if let Some(operation_id) = pending.operation_id {
            let outcome = match &opened {
                Ok(()) => zess_protocol::CommandOutcome::Applied,
                Err(error) => zess_protocol::CommandOutcome::Failed {
                    message: format!("{error:#}"),
                },
            };
            self.finish_operation(operation_id, outcome);
        }
        if let Err(error) = opened {
            self.client_state.message = format!("{error:#}");
        }
        true
    }

    pub(super) fn open_preview_source(&mut self, origin: ViewId) -> Result<()> {
        let view = &self.client_state.views[&origin];
        if let Buffer::PreviewText {
            snapshot: Some(id),
            text,
            ..
        } = &self.buffers[&view.location.buffer]
        {
            let snapshot = FileSnapshot {
                id: id.clone(),
                text: text.text(),
            };
            let source = self.preview_source(origin).unwrap_or(origin);
            return self.open_snapshot(source, snapshot, SnapshotPresentation::Editor);
        }
        let (path, line) = match &self.buffers[&view.location.buffer] {
            Buffer::PreviewDiff { .. } => {
                return self.open_diff_source(origin, SnapshotPresentation::Editor);
            }
            Buffer::PreviewText { path, text, .. } => (path.clone(), text.view(origin).cursor().0),
            Buffer::PreviewRows {
                kind: PreviewRowKind::Directory,
                path,
                ..
            } => {
                let path = path.clone();
                if self
                    .services
                    .borrow()
                    .file_system()
                    .metadata(&self.absolute(Path::new(&path)))
                    .is_ok_and(|entry| entry.is_dir())
                {
                    if let Some(source) = self.preview_source(origin) {
                        let view = &self.client_state.views[&source];
                        if let Buffer::Data { kind, .. } = &self.buffers[&view.location.buffer]
                            && kind == "files"
                        {
                            self.focus_view(source)?;
                            return self.dispatch(source, "navigate", json!({"path":path}));
                        }
                    }
                    return self.open_plugin(origin, "files", json!({"path":path}));
                }
                (path, 0)
            }
            _ => return Ok(()),
        };
        self.open_preview_path(origin, path, line)
    }

    fn open_preview_path(&mut self, origin: ViewId, path: String, line: usize) -> Result<()> {
        if path.is_empty() {
            bail!("preview has no source path");
        }
        let source = self
            .client_state
            .views
            .main(self.client_state.views.page_id(origin));
        if matches!(
            self.buffers[&self.client_state.views[&source].location.buffer],
            Buffer::Data { .. } | Buffer::Items { .. }
        ) {
            self.focus_view(source)?;
            return self.open_browser_source(source, json!({"path":path, "line":line}));
        }
        self.request(origin, HostRequest::OpenFile { path, line })
    }
}
