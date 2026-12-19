use super::*;
use zess_protocol::workspace_view::{Layer, LayerContent};

impl Workbench {
    pub(in crate::workbench) fn capture_git_layer(&self, layer: &mut Layer, visible: bool) {
        let Some(git) = &self.git else {
            return;
        };
        match &mut layer.content {
            LayerContent::ProjectDiff {
                buffer_ids,
                position,
            } => {
                if let Some(project) = &git.project
                    && project.loaded()
                {
                    buffer_ids.extend(self.git_save_targets());
                    buffer_ids.sort_unstable();
                    buffer_ids.dedup();
                    let current = if git.diff_layer == Some(layer.id) {
                        Some(project)
                    } else {
                        git.other_diffs.get(&layer.id)
                    };
                    if visible && let Some(diff) = current.filter(|diff| diff.loaded()) {
                        *position = diff.position(&self.documents, buffer_ids);
                    }
                }
            }
            LayerContent::GitSidebar { position, .. } if git.sidebar_layer == Some(layer.id) => {
                if let Some(current) = git.pages.git_sidebar_position() {
                    *position = current;
                }
            }
            _ => {}
        }
    }

    fn git_direction(&self, option: &str, default: &'static str) -> &'static str {
        match self
            .editor
            .catalog()
            .and_then(|catalog| catalog.status.view_options.get("git"))
            .and_then(|git| git.get(option))
            .and_then(Value::as_str)
        {
            Some("left") => "left",
            Some("right") => "right",
            Some("up") => "up",
            Some("down") => "down",
            _ => default,
        }
    }

    pub(in crate::workbench) fn git_sidebar_pane(&self, view: u64) -> bool {
        self.visible_git().is_some()
            && self
                .stack
                .layers
                .get(&view)
                .and_then(|layers| layers.last())
                .is_some_and(|layer| matches!(layer.content, LayerContent::GitSidebar { .. }))
    }

    pub(super) fn project_diff_pane(&self, view: u64) -> bool {
        let Some(git) = self.visible_git() else {
            return false;
        };
        if git.diff_layer.is_none() {
            return git
                .project
                .as_ref()
                .is_some_and(|project| project.view_id == view);
        }
        self.stack_top(view).is_some_and(|id| {
            git.project.is_some()
                && (git.diff_layer == Some(id) || git.other_diffs.contains_key(&id))
        })
    }

    pub(super) fn git_diff_visible(&self) -> bool {
        self.git.as_ref().is_some_and(|git| {
            git.diff_layer.is_none_or(|id| {
                self.stack_layer_view(id)
                    .is_some_and(|view| self.stack_top(view) == Some(id))
            })
        })
    }

    pub(super) fn open_stack_git(&mut self, pane: DocumentPane, state: &SessionSnapshot) {
        let side = self.git_direction("sidebar-side", "left");
        let target = self
            .git
            .as_ref()
            .and_then(|git| git.diff_layer)
            .unwrap_or_else(|| self.push_stack_diff(pane.view_id));
        let sidebar = self.push_stack_sidebar(side);
        self.bind_git_target(sidebar, target);
        self.sync_git_stack();
        self.update_git_project(state);
    }

    fn bind_git_target(&mut self, sidebar: u64, id: u64) {
        if let Some(Layer {
            content: LayerContent::GitSidebar { target, .. },
            ..
        }) = self
            .stack
            .layers
            .values_mut()
            .flatten()
            .find(|layer| layer.id == sidebar)
        {
            *target = Some(id);
        }
    }

    pub(super) fn reveal_git_target(
        &mut self,
        focus: bool,
        state: &SessionSnapshot,
    ) -> Result<bool> {
        let Some(sidebar) = self.git.as_ref().and_then(|git| git.sidebar_layer) else {
            return Ok(true);
        };
        let view = self
            .stack_layer_view(sidebar)
            .context("the Git sidebar was closed")?;
        let target = self.stack.layers[&view]
            .iter()
            .find_map(|layer| match layer.content {
                LayerContent::GitSidebar { target, .. } if layer.id == sidebar => target,
                _ => None,
            })
            .filter(|&id| self.stack_layer_view(id).is_some());
        let same_stack = target.is_some_and(|id| self.stack_layer_view(id) == Some(view));
        if same_stack && !focus {
            return Ok(false);
        }
        let split = self.git_direction("split-direction", "right");
        if let Some(target) = target {
            self.reveal_stack_layer(target, same_stack.then_some(split))?;
        } else {
            let id = self.push_stack_diff(view);
            self.bind_git_target(sidebar, id);
            self.reveal_stack_layer(id, Some(split))?;
            if !focus {
                self.focus_pane(view);
            }
            self.update_git_project(state);
        }
        Ok(true)
    }

    pub(in crate::workbench) fn sync_git_stack(&mut self) {
        let active = self
            .active_pane()
            .and_then(|pane| self.stack_top(pane.view_id));
        let mut sidebar = None;
        let mut projects = BTreeMap::new();
        for (&view, layers) in &self.stack.layers {
            for layer in layers {
                match &layer.content {
                    LayerContent::GitSidebar { target, .. } => {
                        let visible = self.stack_top(view) == Some(layer.id);
                        let rank = (
                            active == Some(layer.id),
                            visible,
                            target.is_some() && *target == active,
                        );
                        if sidebar.is_none_or(|(current, _, _)| rank > current) {
                            sidebar = Some((rank, layer.id, *target));
                        }
                    }
                    LayerContent::ProjectDiff { .. } => {
                        projects.insert(layer.id, view);
                    }
                    _ => {}
                }
            }
        }
        if sidebar.is_none() && projects.is_empty() {
            if self
                .git
                .as_ref()
                .is_some_and(|git| git.sidebar_layer.is_some() || git.diff_layer.is_some())
            {
                self.git.take().unwrap().pages.discard();
            }
            return;
        }
        let sidebar_id = sidebar.map(|(_, id, _)| id);
        let focused = sidebar_id.is_some() && sidebar_id == active;
        let git = self
            .git
            .get_or_insert_with(|| Sidebar::new(self.pages.sibling(), focused));
        if git.sidebar_layer != sidebar_id {
            for layer in self.stack.layers.values_mut().flatten() {
                if let LayerContent::GitSidebar { position, .. } = &mut layer.content
                    && git.sidebar_layer == Some(layer.id)
                    && let Some(saved) = git.pages.git_sidebar_position()
                {
                    *position = saved;
                }
            }
            git.sidebar_layer = sidebar_id;
            if let Some(Layer {
                content: LayerContent::GitSidebar { position, .. },
                ..
            }) = self
                .stack
                .layers
                .values()
                .flatten()
                .find(|layer| Some(layer.id) == sidebar_id)
                && position.selection.primary.is_some()
            {
                git.pages.restore_git_sidebar_position(position);
            }
        }
        git.visible = sidebar.is_some();
        if git.focused != focused {
            git.set_focused(focused);
            self.page_count.clear();
            self.clipboard = None;
        }
        let target = sidebar.and_then(|(_, _, id)| id);
        let next = active
            .filter(|id| projects.contains_key(id))
            .or_else(|| target.filter(|id| projects.contains_key(id)))
            .or_else(|| git.diff_layer.filter(|id| projects.contains_key(id)))
            .or_else(|| projects.keys().next().copied());
        let Some(id) = next else {
            git.diff_layer = None;
            git.project_requested = false;
            git.project = None;
            git.other_diffs.clear();
            git.query = ComparisonQuery::Idle;
            return;
        };
        if git.diff_layer.is_none() {
            git.project_requested = true;
            git.comparison = None;
            git.query = ComparisonQuery::Idle;
        }
        let view = projects[&id];
        if !git.project_requested {
            if let Some(editor) = &mut git.comparison {
                editor.pane.view_id = view;
            }
            return;
        }
        git.sync_project_views(id, &projects, &self.stack.layers, &mut self.documents);
        self.activate_git_project();
    }
}

impl Sidebar {
    pub(super) fn project_for_render(
        &mut self,
        id: Option<u64>,
        documents: &mut Documents,
    ) -> &mut ProjectDiff {
        let project = self
            .project
            .as_mut()
            .expect("the pane displays a live project diff");
        if let Some(id) = id
            && let Some(copy) = self.other_diffs.get_mut(&id)
        {
            copy.sync_comparisons(project, documents);
            return copy;
        }
        project
    }

    fn sync_project_views(
        &mut self,
        id: u64,
        projects: &BTreeMap<u64, u64>,
        layers: &BTreeMap<u64, Vec<Layer>>,
        documents: &mut Documents,
    ) {
        let project = self
            .project
            .get_or_insert_with(|| ProjectDiff::new(None, projects[&id]));
        let previous = self.diff_layer.replace(id);
        self.other_diffs
            .retain(|layer, _| projects.contains_key(layer));
        for (&layer, &view) in projects {
            let stack = &layers[&view];
            let visible = stack.last().is_some_and(|top| top.id == layer);
            let Some(Layer {
                content: LayerContent::ProjectDiff { position, .. },
                ..
            }) = stack.iter().find(|entry| entry.id == layer)
            else {
                continue;
            };
            if previous.unwrap_or(id) == layer {
                project.move_to_view(view, documents);
                project.set_visible(visible, position, documents);
                continue;
            }
            let copy = self
                .other_diffs
                .entry(layer)
                .or_insert_with(|| ProjectDiff::new(None, view));
            let restore = !copy.has_files() && project.has_files();
            copy.move_to_view(view, documents);
            copy.sync_comparisons(project, documents);
            copy.set_visible(visible, position, documents);
            if restore {
                copy.restore_position(position, documents);
            }
        }
        if let Some(mut next) = self.other_diffs.remove(&id) {
            next.swap_reads(project);
            std::mem::swap(project, &mut next);
            if let Some(previous) = previous
                && projects.contains_key(&previous)
            {
                self.other_diffs.insert(previous, next);
            }
        }
    }
}
