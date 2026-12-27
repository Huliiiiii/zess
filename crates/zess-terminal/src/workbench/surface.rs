use std::collections::VecDeque;

use super::*;
use crate::{ReceivedInput, client_commands::DeferredInput};
use zess_protocol::workspace_view::LayerContent;

/// The layout keeps its own document bindings while a temporary editor has focus.
/// A file requested by a command also has to release the waiting command on close.
pub(super) enum Fullscreen {
    Page(DocumentPane),
    File(FileLayer),
}

impl Fullscreen {
    pub(super) const fn pane(&self) -> DocumentPane {
        match self {
            Self::Page(pane) => *pane,
            Self::File(layer) => layer.pane,
        }
    }
}

pub(super) struct FileLayer {
    pub(super) pane: DocumentPane,
    // Once an edit needs the document, later keys must wait for its mode change.
    pub(super) waiting_edit: Option<FileEdit>,
    events: VecDeque<ReceivedInput>,
}

/// The visible owner of a pane. A pending file comparison still displays its document.
pub(super) enum PaneSurface {
    Hidden,
    Fullscreen(DocumentPane),
    Manager(u64),
    GitSidebar,
    Page,
    ProjectDiff,
    ProjectEdits(u64),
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
        if let Some(fullscreen) = &self.fullscreen {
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
                LayerContent::ProjectEdits { .. } => return PaneSurface::ProjectEdits(layer.id),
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
            .as_ref()
            .map(Fullscreen::pane)
            .or_else(|| self.panes.as_ref().map(DocumentPanes::active))
    }

    pub(crate) const fn file_layer(&self) -> Option<DocumentPane> {
        match &self.fullscreen {
            Some(Fullscreen::File(layer)) => Some(layer.pane),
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

    pub(crate) fn open_file_layer(
        &mut self,
        buffer_id: u64,
        state: &SessionSnapshot,
        events: VecDeque<ReceivedInput>,
    ) -> bool {
        if self.fullscreen.is_some() {
            return self
                .file_layer()
                .is_some_and(|pane| pane.buffer_id == buffer_id);
        }
        let Some(previous) = self.active_pane() else {
            return false;
        };
        if self.modal_input_active() || state.prompt.is_some() || !is_document(state, buffer_id) {
            return false;
        }
        self.show_fullscreen(Fullscreen::File(FileLayer {
            pane: DocumentPane {
                buffer_id,
                ..previous
            },
            waiting_edit: None,
            events,
        }));
        true
    }

    pub(crate) fn queued_file_input(
        &mut self,
        synchronized: bool,
    ) -> Option<&mut VecDeque<ReceivedInput>> {
        let Fullscreen::File(layer) = self.fullscreen.as_mut()? else {
            return None;
        };
        // During resync, fresh input can arrive before the queued events resume.
        if layer.waiting_edit.is_none() && (synchronized || layer.events.is_empty()) {
            return None;
        }
        Some(&mut layer.events)
    }

    pub(crate) fn has_pending_file_input(&self) -> bool {
        matches!(&self.fullscreen, Some(Fullscreen::File(layer)) if layer.waiting_edit.is_some() || !layer.events.is_empty())
    }

    pub(crate) fn next_file_input(&mut self) -> Option<DeferredInput> {
        let Fullscreen::File(layer) = self.fullscreen.as_mut()? else {
            return None;
        };
        if layer.waiting_edit.is_some() && !self.documents.contains(layer.pane.buffer_id) {
            return None;
        }
        if let Some(edit) = layer.waiting_edit.take() {
            return Some(DeferredInput::Edit(layer.pane, edit));
        }
        layer.events.pop_front().map(DeferredInput::Event)
    }

    pub(crate) fn clear_file_input(&mut self) {
        if let Some(Fullscreen::File(layer)) = &mut self.fullscreen {
            layer.waiting_edit = None;
            layer.events.clear();
        }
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
        let Some(fullscreen) = self
            .fullscreen
            .as_ref()
            .filter(|layer| layer.pane().buffer_id == id)
        else {
            return;
        };
        if matches!(fullscreen, Fullscreen::File(_)) {
            self.editor.reset_input();
        }
        let view = fullscreen.pane().view_id;
        self.fullscreen = None;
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
        let fullscreen = match self.active_surface() {
            PaneSurface::Fullscreen(pane) => Some(pane),
            PaneSurface::Page
                if matches!(command, WriteOrQuit::Quit { .. }) && self.pages.quit_preview() =>
            {
                return Ok(true);
            }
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
            PaneSurface::Page
            | PaneSurface::Manager(_)
            | PaneSurface::GitSidebar
            | PaneSurface::ProjectEdits(_)
            | PaneSurface::ProjectDiff
            | PaneSurface::Document { .. } => None,
        };
        let Some(pane) = fullscreen else {
            let Some(pane) = self.active_pane() else {
                return Ok(false);
            };
            self.capture_stacks();
            return self.write_or_close_layer(pane.view_id, command, state, effects);
        };
        let target = CloseTarget::Fullscreen(pane.view_id);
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
            CloseTarget::Fullscreen(view_id) => {
                let pane = DocumentPane { buffer_id, view_id };
                if self.fullscreen.as_ref().map(Fullscreen::pane) != Some(pane) {
                    return Ok(());
                }
                if !force && self.file_layer() == Some(pane) && !self.documents.contains(buffer_id)
                {
                    effects.push(Effect::Notice(
                        "Wait for the file to load or cancel with :q!".into(),
                    ));
                    return Ok(());
                }
                self.clear_file_input();
                effects.push(Effect::Command(CommandAction::ClosePageDocument {
                    buffer_id,
                    force,
                }));
            }
        }
        Ok(())
    }
}
