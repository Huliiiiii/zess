use super::*;
use zess_protocol::workspace_view::LayerContent;

/// The layout keeps its own document bindings while a temporary editor has focus.
/// A file requested by a command also has to release the waiting command on close.
#[derive(Clone, Copy)]
pub(super) enum Fullscreen {
    Page(DocumentPane),
    File(DocumentPane),
}

impl Fullscreen {
    pub(super) const fn pane(self) -> DocumentPane {
        match self {
            Self::Page(pane) | Self::File(pane) => pane,
        }
    }
}

/// The visible owner of a pane. A pending file comparison still displays its document.
pub(super) enum PaneSurface {
    Hidden,
    Fullscreen(DocumentPane),
    Manager(u64),
    GitSidebar,
    Page,
    ProjectDiff,
    PendingComparison,
    Comparison,
    Document { buffer_id: u64 },
}

pub(super) enum WriteOrQuit<'a> {
    Write { path: Option<&'a str>, close: bool },
    Quit { force: bool },
}

impl<'a> WriteOrQuit<'a> {
    pub(super) fn parse(name: &str, arg: Option<&'a str>) -> Option<Self> {
        match name {
            "write" | "write-quit" => Some(Self::Write {
                path: arg.filter(|path| !path.is_empty()),
                close: name == "write-quit",
            }),
            "quit" | "quit!" => Some(Self::Quit {
                force: name == "quit!",
            }),
            _ => None,
        }
    }
}

impl Workbench {
    pub(super) fn active_surface(&self) -> PaneSurface {
        match self.active_pane() {
            Some(pane) => self.pane_surface(pane.view_id),
            None if self.pages.scope().is_some() => PaneSurface::Page,
            None => PaneSurface::Hidden,
        }
    }

    pub(super) fn pane_surface(&self, view: u64) -> PaneSurface {
        if let Some(fullscreen) = self.fullscreen {
            return if fullscreen.pane().view_id == view {
                PaneSurface::Fullscreen(fullscreen.pane())
            } else {
                PaneSurface::Hidden
            };
        }
        let Some(pane) = self.panes.as_ref().and_then(|panes| panes.get(view)) else {
            return PaneSurface::Hidden;
        };
        let top = self
            .stack
            .layers
            .get(&view)
            .and_then(|layers| layers.last());
        if let Some(layer) = top {
            match &layer.content {
                LayerContent::Manager(_) => return PaneSurface::Manager(layer.id),
                LayerContent::GitSidebar { .. } => return PaneSurface::GitSidebar,
                LayerContent::Page(_)
                | LayerContent::Document { .. }
                | LayerContent::ProjectDiff { .. } => {}
            }
        }
        if self
            .pane_pages(view)
            .is_some_and(|pages| pages.scope().is_some())
        {
            return PaneSurface::Page;
        }
        if let Some(surface) = self.comparison_surface(pane, top.map(|layer| layer.id)) {
            return surface;
        }
        PaneSurface::Document {
            buffer_id: pane.buffer_id,
        }
    }

    pub(super) fn active_pane(&self) -> Option<DocumentPane> {
        self.fullscreen
            .map(Fullscreen::pane)
            .or_else(|| self.panes.as_ref().map(DocumentPanes::active))
    }

    pub(crate) const fn file_layer(&self) -> Option<u64> {
        match self.fullscreen {
            Some(Fullscreen::File(pane)) => Some(pane.buffer_id),
            Some(Fullscreen::Page(_)) | None => None,
        }
    }

    pub(crate) const fn workspace_available(&self) -> bool {
        self.fullscreen.is_none() && self.draft.is_none()
    }

    pub(super) fn require_workspace(&self) -> Result<()> {
        ensure!(
            self.workspace_available(),
            "close the current layer before switching views"
        );
        Ok(())
    }

    pub(crate) fn open_file_layer(&mut self, buffer_id: u64, state: &SessionSnapshot) -> bool {
        if self.fullscreen.is_some() {
            return self.file_layer() == Some(buffer_id);
        }
        let Some(previous) = self.active_pane() else {
            return false;
        };
        if self.modal_input_active() || state.prompt.is_some() || !is_document(state, buffer_id) {
            return false;
        }
        self.show_fullscreen(Fullscreen::File(DocumentPane {
            buffer_id,
            ..previous
        }));
        true
    }

    pub(super) fn show_fullscreen(&mut self, fullscreen: Fullscreen) {
        let pane = fullscreen.pane();
        self.focus_pane(pane.view_id);
        self.capture_stacks();
        self.pages.suspend();
        self.fullscreen = Some(fullscreen);
        self.documents.open(pane.buffer_id);
    }

    pub(crate) fn page_document_closed(&mut self, id: u64) {
        let Some(fullscreen) = self.fullscreen.filter(|layer| layer.pane().buffer_id == id) else {
            return;
        };
        self.fullscreen = None;
        let view = fullscreen.pane().view_id;
        self.focus_pane(view);
        if self
            .stack
            .layers
            .get(&view)
            .and_then(|layers| layers.last())
            .is_none_or(|layer| matches!(layer.content, LayerContent::Page(_)))
        {
            self.pages.resume();
        }
    }

    pub(super) fn write_or_quit(
        &mut self,
        command: WriteOrQuit<'_>,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        if self.finish_draft(
            matches!(command, WriteOrQuit::Quit { force: true }),
            effects,
        ) {
            return Ok(true);
        }
        let document = match self.active_surface() {
            PaneSurface::Fullscreen(pane) => Some((pane, CloseTarget::Fullscreen(pane.view_id))),
            PaneSurface::Page
                if matches!(command, WriteOrQuit::Quit { .. }) && self.pages.quit_preview() =>
            {
                return Ok(true);
            }
            PaneSurface::Page => self
                .pages
                .live_document()
                .map(|pane| (pane, CloseTarget::Preview(pane.view_id))),
            PaneSurface::Comparison | PaneSurface::PendingComparison => {
                if matches!(command, WriteOrQuit::Quit { .. }) {
                    let pane = self
                        .active_pane()
                        .expect("a file comparison is displayed in a pane");
                    return Ok(self.close_git_comparison(pane));
                }
                ensure!(self.active_git_baseline().is_none(), "buffer is read-only");
                None
            }
            PaneSurface::Hidden => return Ok(false),
            PaneSurface::Manager(_)
            | PaneSurface::GitSidebar
            | PaneSurface::ProjectDiff
            | PaneSurface::Document { .. } => None,
        };
        let Some((pane, target)) = document else {
            let Some(pane) = self.active_pane() else {
                return Ok(false);
            };
            self.capture_stacks();
            return self.write_or_close_layer(pane.view_id, command, state, effects);
        };
        match command {
            WriteOrQuit::Quit { force } => {
                self.close_document(pane.buffer_id, target, force, state, effects)?;
            }
            WriteOrQuit::Write { path, close } => {
                if !self.documents.is_reloading(pane.buffer_id) {
                    self.documents.save(
                        pane.buffer_id,
                        path.map(str::to_owned),
                        close.then_some(target),
                    )?;
                }
            }
        }
        Ok(true)
    }

    pub(super) fn close_document(
        &mut self,
        buffer_id: u64,
        target: CloseTarget,
        force: bool,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        match target {
            CloseTarget::Layer(id) => self.close_saved_layer(buffer_id, id, state, effects)?,
            CloseTarget::Preview(view_id) => {
                if self.pages.live_document() == Some(DocumentPane { buffer_id, view_id }) {
                    self.pages.command("preview.return", 1);
                }
            }
            CloseTarget::Fullscreen(view_id) => {
                if self.fullscreen.map(Fullscreen::pane)
                    != Some(DocumentPane { buffer_id, view_id })
                {
                    return Ok(());
                }
                if !force
                    && self.file_layer() == Some(buffer_id)
                    && !self.documents.contains(buffer_id)
                {
                    effects.push(Effect::Notice(
                        "Wait for the file to load or cancel with :q!".into(),
                    ));
                    return Ok(());
                }
                effects.push(Effect::Command(CommandAction::ClosePageDocument {
                    buffer_id,
                    force,
                }));
            }
        }
        Ok(())
    }
}
