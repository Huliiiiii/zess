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
                if let Some(project) = git.projects.get(&Some(layer.id))
                    && project.has_files()
                {
                    buffer_ids
                        .retain(|&id| self.documents.text(id).is_none_or(|text| !text.readonly()));
                    buffer_ids.extend(self.git_save_targets());
                    buffer_ids.sort_unstable();
                    buffer_ids.dedup();
                    if visible == project.visible {
                        *position = project.position(&self.documents, buffer_ids);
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
        git.projects
            .get(&self.stack_top(view).filter(|_| git.diff_layer.is_some()))
            .is_some_and(|project| project.visible && project.view_id == view)
    }

    pub(super) fn git_diff_visible(&self) -> bool {
        self.git.as_ref().is_some_and(|git| {
            git.diff_layer.is_none_or(|id| {
                self.stack_layer_view(id)
                    .is_some_and(|view| self.stack_top(view) == Some(id))
            })
        })
    }

    pub(in crate::workbench) fn split_git_layer(&mut self, source: u64, target: u64) {
        let mut layer = self.stack.layers[&source]
            .last()
            .expect("a Git layer is visible in the source pane")
            .clone();
        self.capture_git_layer(&mut layer, true);
        if let LayerContent::GitSidebar { target, .. } = &mut layer.content {
            *target = None;
        }
        self.stack.push(target, layer.content);
        self.sync_git_stack();
    }

    fn push_stack_diff(&mut self, view: u64) -> u64 {
        self.push_layer(
            view,
            LayerContent::ProjectDiff {
                buffer_ids: Vec::new(),
                position: zess_protocol::workspace_view::ProjectPosition::default(),
            },
        )
    }

    pub(super) fn open_stack_git(
        &mut self,
        pane: DocumentPane,
        state: &SessionSnapshot,
    ) -> Result<()> {
        self.capture_stacks();
        let side = self.editor.git_options().sidebar_side;
        let target = self
            .git
            .as_ref()
            .and_then(|git| git.diff_layer)
            .unwrap_or_else(|| self.push_stack_diff(pane.view_id));
        self.reveal_stack_layer(target, None)?;
        let sidebar = self.split_stack(pane.view_id, side, sidebar_ratio(side));
        self.stack.push(
            sidebar,
            LayerContent::GitSidebar {
                target: Some(target),
                position: zess_protocol::workspace_view::SidebarPosition::default(),
            },
        );
        self.sync_git_stack();
        self.update_git_project(state);
        self.sync_git_project_sidebar();
        Ok(())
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
            .filter(|&id| {
                self.stack.layers.values().flatten().any(|layer| {
                    layer.id == id && matches!(layer.content, LayerContent::ProjectDiff { .. })
                })
            });
        let same_stack = target.is_some_and(|id| self.stack_layer_view(id) == Some(view));
        if same_stack && !focus {
            return Ok(false);
        }
        let options = self.editor.git_options();
        if let Some(target) = target {
            let side = options.split_direction;
            self.reveal_stack_layer(
                target,
                same_stack.then_some((side, sidebar_ratio(side.opposite()))),
            )?;
        } else {
            let destination = self.split_stack(
                view,
                options.sidebar_side.opposite(),
                sidebar_ratio(options.sidebar_side),
            );
            let id = self.push_stack_diff(destination);
            self.bind_git_target(sidebar, id);
            self.sync_git_stack();
            if !focus {
                self.focus_pane(view);
            }
            self.update_git_project(state);
        }
        Ok(true)
    }

    pub(in crate::workbench) fn sync_git_stack(&mut self) {
        self.sync_document_comparison();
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
                let git = self.git.as_mut().unwrap();
                if git.comparison_layer.is_some() {
                    git.sidebar_layer = None;
                    git.diff_layer = None;
                    git.projects.clear();
                    git.changes.borrow_mut().clear_comparisons();
                    git.visible = false;
                    git.project_requested = false;
                } else {
                    self.git.take().unwrap().pages.discard();
                }
            }
            return;
        }
        let sidebar_id = sidebar.map(|(_, id, _)| id);
        let focused = sidebar_id.is_some() && sidebar_id == active;
        let git = self
            .git
            .get_or_insert_with(|| GitWorkspace::new(self.pages.sibling(), focused));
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
        git.visible = sidebar.is_some_and(|((_, visible, _), _, _)| visible);
        if git.focused != focused {
            git.set_focused(focused);
            self.page_count.clear();
            self.clipboard = None;
        }
        let target = sidebar.and_then(|(_, _, id)| id);
        self.sync_git_projects(active, target, projects);
    }

    fn sync_git_projects(
        &mut self,
        active: Option<u64>,
        target: Option<u64>,
        projects: BTreeMap<u64, u64>,
    ) {
        let git = self
            .git
            .as_mut()
            .expect("the Git workspace is open while its layers are mounted");
        let next = active
            .filter(|id| projects.contains_key(id))
            .or_else(|| target.filter(|id| projects.contains_key(id)))
            .or_else(|| git.diff_layer.filter(|id| projects.contains_key(id)))
            .or_else(|| projects.keys().next().copied());
        git.projects
            .retain(|id, _| id.is_some_and(|id| projects.contains_key(&id)));
        let Some(id) = next else {
            git.changes.borrow_mut().clear_comparisons();
            git.diff_layer = None;
            git.project_requested = false;
            if git.comparison_layer.is_none() {
                git.comparison = None;
                git.previous = None;
                git.query = ComparisonQuery::Idle;
            }
            return;
        };
        if git.diff_layer.is_none() {
            git.project_requested = true;
        }
        git.diff_layer = Some(id);
        if !git.project_requested {
            if let Some(editor) = &mut git.comparison {
                editor.pane.view_id = projects[&id];
            }
            return;
        }
        // Vacate pane keys before another diff starts using the same documents there.
        for (&layer, &view) in &projects {
            if let Some(project) = git.projects.get_mut(&Some(layer))
                && project.visible
                && (project.view_id != view
                    || self.stack.layers[&view]
                        .last()
                        .is_none_or(|top| top.id != layer))
            {
                let hidden = self.panes.as_mut().unwrap().allocate_view();
                self.stack.hidden.insert(layer, hidden);
                project.move_to_view(hidden, &mut self.documents);
                project.visible = false;
            }
        }
        for (layer, view) in projects {
            let stack = &self.stack.layers[&view];
            let visible = stack.last().is_some_and(|top| top.id == layer);
            let Some(Layer {
                content: LayerContent::ProjectDiff { position, .. },
                ..
            }) = stack.iter().find(|entry| entry.id == layer)
            else {
                continue;
            };
            let view = if visible {
                self.stack.hidden.remove(&layer);
                view
            } else {
                *self
                    .stack
                    .hidden
                    .entry(layer)
                    .or_insert_with(|| self.panes.as_mut().unwrap().allocate_view())
            };
            let project = git.projects.entry(Some(layer)).or_insert_with(|| {
                let mut project =
                    ProjectDiff::new(None, view, &git.changes, git.pages.primary_item());
                project.restore_position(position, &mut self.documents);
                project
            });
            project.move_to_view(view, &mut self.documents);
            project.visible = visible;
        }
        self.activate_git_project();
    }
}
