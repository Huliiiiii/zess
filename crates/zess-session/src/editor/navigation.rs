use anyhow::ensure;
use zess_plugin::review::IndexRepresentation;

use super::*;

#[derive(Default)]
pub(super) struct History {
    pub(super) root_kind: Option<String>,
    stack: Vec<ViewLocation>,
    pages: BTreeMap<(String, String), Vec<ViewLocation>>,
    pub(super) plugin: Option<PluginNavigation>,
}

impl History {
    pub(super) fn locations(&self) -> impl Iterator<Item = &ViewLocation> {
        self.stack
            .iter()
            .chain(self.pages.values().flatten())
            .chain(self.plugin.iter().map(|plugin| &plugin.origin))
    }

    pub(super) fn replace_buffer(&mut self, buffer: BufferId, replacement: BufferId) {
        self.stack.retain(|location| location.buffer != buffer);
        for locations in self.pages.values_mut() {
            locations.retain(|location| location.buffer != buffer);
        }
        if let Some(plugin) = &mut self.plugin {
            if plugin.origin.buffer == buffer {
                plugin.origin = ViewLocation::new(replacement);
            }
            plugin.buffers.remove(&buffer);
        }
    }

    pub(super) fn references_buffer(&self, buffer: BufferId) -> bool {
        self.stack.iter().any(|view| view.buffer == buffer)
            || self
                .pages
                .values()
                .flatten()
                .any(|view| view.buffer == buffer)
            || self.plugin.as_ref().is_some_and(|plugin| {
                plugin.origin.buffer == buffer || plugin.buffers.contains(&buffer)
            })
    }
}

pub(super) struct PluginNavigation {
    pub origin: ViewLocation,
    origin_root_kind: Option<String>,
    pub buffers: HashSet<BufferId>,
}

impl Session {
    pub(super) fn open_plugin_navigation(
        &mut self,
        id: ViewId,
        kind: &str,
        argument: Value,
        text_source: Option<BufferId>,
    ) -> Result<()> {
        self.ensure_focus_allowed(id)?;
        if !matches!(
            self.client_state.views.layer_content(id),
            Some(LayerContent::File)
        ) {
            self.ensure_buffer_switch_allowed(id)?;
        }
        self.require_buffer_kind(kind)?;
        self.close_plugin_navigation(self.client_state.views.page_id(id), false)?;
        let origin_root_kind = self
            .client_state
            .views
            .page(id)
            .navigation
            .root_kind
            .clone();
        self.leave_page(self.client_state.views.page_id(id))?;
        let buffer = self.add_buffer(Buffer::Data {
            kind: kind.into(),
            argument: argument.clone(),
            modified: false,
            text_source,
        });
        let view = self.client_state.views.get_mut(&id).unwrap();
        let origin = view.replace_location(ViewLocation::new(buffer));
        *self.client_state.views.navigation_mut(id) = History {
            root_kind: Some(kind.into()),
            plugin: Some(PluginNavigation {
                origin,
                origin_root_kind,
                buffers: HashSet::from([buffer]),
            }),
            ..History::default()
        };
        self.dispatch(id, "init", argument)
    }

    pub(super) fn close_plugin_navigation(&mut self, page: PageId, force: bool) -> Result<bool> {
        let id = self.client_state.views.main(page);
        let Some(plugin) = self.client_state.views.page(id).navigation.plugin.as_ref() else {
            return Ok(false);
        };
        if !force
            && plugin.buffers.iter().any(|buffer| {
                matches!(
                    self.buffers.get(buffer),
                    Some(Buffer::Data { modified: true, .. })
                )
            })
        {
            bail!("unsaved browser buffers; :w or :q!");
        }
        self.leave_page(self.client_state.views.page_id(id))?;
        let history = std::mem::take(self.client_state.views.navigation_mut(id));
        let plugin = history.plugin.unwrap();
        self.client_state.views.navigation_mut(id).root_kind = plugin.origin_root_kind;
        self.client_state
            .views
            .get_mut(&id)
            .unwrap()
            .replace_location(plugin.origin);
        for buffer in plugin.buffers {
            if let Some(runtime) = &mut self.scripts {
                runtime.remove_buffer_view(buffer, id);
            }
            if self.client_state.views.references_buffer(buffer) {
                continue;
            }
            self.remove_file_watch(buffer);
            self.buffers.remove(&buffer);
            if let Some(runtime) = &mut self.scripts {
                runtime.remove_buffer(buffer);
            }
        }
        self.remember_text();
        self.enter_plugin_view(id, Value::Null)?;
        Ok(true)
    }

    pub(super) fn close_workspace_search(&mut self, view: ViewId) -> Result<()> {
        anyhow::ensure!(
            self.buffers[&self.client_state.views[&view].location.buffer].plugin_kind()
                == Some("workspace-search"),
            "workspace search is not active"
        );
        let page = self.client_state.views.page_id(view);
        if self
            .client_state
            .views
            .page(view)
            .navigation
            .stack
            .is_empty()
        {
            self.close_plugin_navigation(page, false)?;
        } else {
            self.navigate(view, Navigation::Back)?;
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Push, back, and tab navigation share one history update so the outgoing location is retained in the stack for the correct destination."
    )]
    pub(super) fn navigate(&mut self, id: ViewId, navigation: Navigation) -> Result<()> {
        let id = if let Navigation::Page {
            current,
            page,
            source: Some(source),
            ..
        } = &navigation
        {
            let id = self.preview_source(id).unwrap_or(id);
            let buffer = self.client_state.views[&id].location.buffer;
            ensure!(
                matches!(&self.buffers[&buffer], Buffer::Data { kind, .. } if kind == &source.kind),
                "command requires a {} buffer",
                source.kind
            );
            if current == page {
                return Ok(());
            }
            id
        } else {
            id
        };
        self.ensure_focus_allowed(id)?;
        if !matches!(
            self.client_state.views.layer_content(id),
            Some(LayerContent::File)
        ) {
            self.ensure_buffer_switch_allowed(id)?;
        }
        let source = self.client_state.views[&id].location.buffer;
        let source = match &self.buffers[&source] {
            Buffer::Data {
                text_source: Some(source),
                ..
            } => *source,
            _ => source,
        };
        let text_source = match &navigation {
            Navigation::Push { kind, .. } | Navigation::Page { kind, .. } => {
                self.require_buffer_kind(kind)?;
                self.plugin_text_source(kind, Some(source))?
            }
            Navigation::Back => {
                if self.client_state.views.page(id).navigation.stack.is_empty() {
                    return Ok(());
                }
                None
            }
        };
        self.cancel_input_context()?;
        self.dispatch(id, "view_leaving", Value::Null)?;
        let push = matches!(&navigation, Navigation::Push { .. });
        let focus = matches!(&navigation, Navigation::Push { focus: true, .. });
        let mut history = std::mem::take(self.client_state.views.navigation_mut(id));
        let (replacement, argument) = match navigation {
            Navigation::Push { kind, argument, .. } => {
                let next = self.add_navigation_location(&mut history, kind, &argument, text_source);
                (Some(next), argument)
            }
            Navigation::Back => (history.stack.pop(), Value::Null),
            Navigation::Page {
                group,
                current,
                page,
                kind,
                argument,
                ..
            } => {
                let mut incoming = history
                    .pages
                    .remove(&(group.clone(), page))
                    .unwrap_or_default();
                let next = if let Some(next) = incoming.pop() {
                    next
                } else {
                    self.add_navigation_location(&mut history, kind, &argument, text_source)
                };
                let old = self
                    .client_state
                    .views
                    .get_mut(&id)
                    .unwrap()
                    .replace_location(next);
                history.stack.push(old);
                let outgoing = std::mem::replace(&mut history.stack, incoming);
                history.pages.insert((group, current), outgoing);
                *self.client_state.views.navigation_mut(id) = history;
                self.enter_plugin_view(id, argument)?;
                return Ok(());
            }
        };
        if let Some(next) = replacement {
            let old = self
                .client_state
                .views
                .get_mut(&id)
                .unwrap()
                .replace_location(next);
            // Push creates a new location. Back has already removed its destination.
            if push {
                history.stack.push(old);
            }
            *self.client_state.views.navigation_mut(id) = history;
            self.enter_plugin_view(id, argument)?;
            if focus {
                self.focus_view(id)?;
            }
        } else {
            *self.client_state.views.navigation_mut(id) = history;
        }
        Ok(())
    }

    fn add_navigation_location(
        &mut self,
        history: &mut History,
        kind: String,
        argument: &Value,
        text_source: Option<BufferId>,
    ) -> ViewLocation {
        let buffer = self.add_buffer(Buffer::Data {
            kind,
            argument: argument.clone(),
            modified: false,
            text_source,
        });
        if let Some(plugin) = &mut history.plugin {
            plugin.buffers.insert(buffer);
        }
        ViewLocation::new(buffer)
    }

    fn require_buffer_kind(&self, kind: &str) -> Result<()> {
        if !self
            .scripts
            .as_ref()
            .is_some_and(|runtime| runtime.has_buffer_kind(kind))
        {
            bail!("unknown buffer kind: {kind}");
        }
        Ok(())
    }

    pub(super) fn add_snapshot_buffer(&mut self, snapshot: FileSnapshot) -> BufferId {
        let mut text = TextBuffer::new_with_path_and_capabilities(
            &snapshot.text,
            &self.absolute(Path::new(&snapshot.id.path)),
            self.services.borrow().file_system(),
            self.syntax_provider.clone(),
        );
        text.set_readonly(true);
        self.add_buffer(Buffer::Snapshot {
            id: snapshot.id,
            text,
        })
    }

    pub(super) fn snapshot_buffer(
        &mut self,
        snapshot: FileSnapshot,
        presentation: SnapshotPresentation,
    ) -> BufferId {
        let buffer = if matches!(presentation, SnapshotPresentation::Editor) {
            self.buffers.iter().find_map(|(&id, buffer)| match buffer {
                Buffer::Snapshot { id: saved, text }
                    if saved == &snapshot.id && self.is_switchable_buffer(id) =>
                {
                    // Filters can change without changing the Index blob.
                    if saved.index_representation() == Some(IndexRepresentation::Worktree)
                        && text.rope().slice(..) != snapshot.text.as_str()
                    {
                        return None;
                    }
                    Some(id)
                }
                _ => None,
            })
        } else {
            None
        };
        buffer.unwrap_or_else(|| self.add_snapshot_buffer(snapshot))
    }

    pub(super) fn open_snapshot(
        &mut self,
        source: ViewId,
        snapshot: FileSnapshot,
        presentation: SnapshotPresentation,
    ) -> Result<()> {
        if matches!(presentation, SnapshotPresentation::Fullscreen)
            && self.client_state.views.child(source).is_some()
        {
            bail!("view already has a layer");
        }
        self.focus_view(source)?;
        if matches!(presentation, SnapshotPresentation::Editor) {
            self.ensure_buffer_switch_allowed(source)?;
        }
        self.cancel_input_context()?;
        let source = self.client_state.focus;
        if matches!(presentation, SnapshotPresentation::Fullscreen) {
            anyhow::ensure!(
                self.client_state.views.child(source).is_none(),
                "view already has a layer"
            );
        } else {
            self.ensure_buffer_switch_allowed(source)?;
        }
        let buffer = self.snapshot_buffer(snapshot, presentation);
        match presentation {
            SnapshotPresentation::Editor => self.switch_buffer(buffer)?,
            SnapshotPresentation::Fullscreen => {
                let child = self.create_page(buffer);
                self.client_state.views.attach_layer(
                    child,
                    super::LayerAttachment {
                        parent: source,
                        content: LayerContent::File,
                        presentation: LayerPresentation::Fullscreen,
                    },
                );
                self.focus_view(child)?;
            }
        }
        Ok(())
    }
}
