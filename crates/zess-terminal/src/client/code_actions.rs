use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use zess_error::ErrorReport;
use zess_protocol::{
    ClientMessage, CodeActionMenu, CodeActionMenuId, CodeActionPreview, CodeActionPreviewId,
    CodeActionRequest, CodeActionRequestId, SessionStatus,
};

use crate::{
    ClientUiState, Connection,
    statusline::LOADING_DELAY,
    workbench::{CodeActionQuery, Workbench},
};

const PREFETCH_DELAY: Duration = Duration::from_millis(250);

enum Phase {
    Scheduled(Instant),
    Running(CodeActionRequestId),
    Ready(Result<CodeActionMenu, ErrorReport>),
    // Cancellation and failure allow an explicit retry, never a timer retry.
    Stopped,
}

struct Lookup {
    target: CodeActionQuery,
    version: Option<u64>,
    phase: Phase,
}

impl Lookup {
    fn release(&mut self, active: &mut Connection) -> Result<()> {
        match std::mem::replace(&mut self.phase, Phase::Stopped) {
            Phase::Running(id) => active.send(&ClientMessage::CancelCodeActions { id })?,
            Phase::Ready(Ok(menu)) => {
                active.send(&ClientMessage::DismissCodeActions { menu: menu.menu })?;
            }
            Phase::Scheduled(_) | Phase::Ready(Err(_)) | Phase::Stopped => {}
        }
        Ok(())
    }
}

enum Feedback {
    QuietUntil(Instant),
    Visible,
}

#[derive(Default)]
pub(super) struct CodeActions {
    next_id: u64,
    lookup: Option<Lookup>,
    opening: Option<(CodeActionQuery, Feedback)>,
    sent_preview: Option<(CodeActionMenuId, CodeActionPreviewId)>,
}

impl CodeActions {
    pub(super) fn disconnect(&mut self) {
        self.lookup = None;
        self.opening = None;
        self.sent_preview = None;
    }

    pub(super) fn open(&mut self, query: CodeActionQuery, now: Instant) {
        self.opening = Some((query, Feedback::QuietUntil(now + LOADING_DELAY)));
    }

    pub(super) fn notice(&self) -> Option<SessionStatus> {
        matches!(self.opening, Some((_, Feedback::Visible))).then(|| {
            SessionStatus::from(format!(
                "Loading code actions…  {} to cancel",
                zess_ui::KeyLabel("Esc")
            ))
        })
    }

    pub(super) fn interrupt(&mut self, escape: bool, active: &mut Connection) -> Result<bool> {
        if self.opening.take().is_some() && escape {
            if let Some(lookup) = &mut self.lookup {
                lookup.release(active)?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn refresh(&mut self, buffer_id: u64, active: &mut Connection) -> Result<()> {
        if let Some(mut lookup) = self
            .lookup
            .take_if(|lookup| lookup.target.source.pane.buffer_id == buffer_id)
        {
            lookup.release(active)?;
        }
        Ok(())
    }

    pub(super) fn receive(
        &mut self,
        id: CodeActionRequestId,
        result: Result<CodeActionMenu, ErrorReport>,
        active: &mut Connection,
    ) -> Result<()> {
        if let Some(lookup) = &mut self.lookup
            && matches!(lookup.phase, Phase::Running(current) if current == id)
        {
            lookup.phase = Phase::Ready(result);
        } else if let Ok(menu) = result {
            active.send(&ClientMessage::DismissCodeActions { menu: menu.menu })?;
        }
        Ok(())
    }

    pub(super) fn receive_preview(
        &mut self,
        workbench: &mut Workbench,
        menu: CodeActionMenuId,
        preview: CodeActionPreviewId,
        result: Result<CodeActionPreview, ErrorReport>,
    ) -> bool {
        if self.sent_preview != Some((menu, preview)) || workbench.code_action_menu() != Some(menu)
        {
            return false;
        }
        let failed = result.is_err();
        let accepted = workbench.editor.receive_preview(preview, result);
        if accepted && failed {
            self.sent_preview = None;
        }
        accepted
    }

    fn synchronize_preview(
        &mut self,
        active: &mut Connection,
        workbench: &mut Workbench,
        ui: &mut ClientUiState,
    ) -> Result<()> {
        let menu = workbench.code_action_menu();
        let requested = workbench.editor.requested_preview();
        if let Some((previous, preview)) = self.sent_preview {
            if menu == Some(previous) {
                if requested.is_some_and(|(id, _)| id == preview) {
                    return Ok(());
                }
                active.send(&ClientMessage::CancelCodeActionPreview {
                    menu: previous,
                    preview,
                })?;
            }
            // Closing the picker transfers the menu to the apply or dismiss path.
            self.sent_preview = None;
        }
        let (Some(menu), Some((preview, index))) = (menu, requested) else {
            return Ok(());
        };
        if !workbench.documents.workspace_command_ready() {
            if workbench.documents.has_closed_edits()
                || workbench.documents.conflict_notice().is_some()
            {
                let error = ErrorReport::message(
                    "Resolve pending document conflicts before previewing changes",
                );
                ui.dirty |= workbench.editor.receive_preview(preview, Err(error));
            }
            return Ok(());
        }
        active.send(&ClientMessage::PreviewCodeAction {
            menu,
            index,
            preview,
        })?;
        self.sent_preview = Some((menu, preview));
        Ok(())
    }

    pub(super) fn synchronize(
        &mut self,
        target: Option<CodeActionQuery>,
        now: Instant,
        active: &mut Connection,
        workbench: &mut Workbench,
        ui: &mut ClientUiState,
    ) -> Result<()> {
        self.synchronize_preview(active, workbench, ui)?;
        let version = target.as_ref().and_then(|query| {
            workbench
                .documents
                .synchronized_version(query.source.pane.buffer_id)
        });
        if let Some(mut previous) = self.lookup.take_if(|lookup| {
            Some(&lookup.target) != target.as_ref()
                || (lookup.version.is_some() && lookup.version != version)
        }) {
            previous.release(active)?;
        }
        if self
            .opening
            .as_ref()
            .is_some_and(|(query, _)| Some(query) != target.as_ref())
        {
            self.opening = None;
            ui.dirty = true;
        }
        let Some(target) = target else {
            return Ok(());
        };
        let lookup = self.lookup.get_or_insert_with(|| Lookup {
            target,
            version,
            phase: Phase::Scheduled(now + PREFETCH_DELAY),
        });
        if let Some((_, feedback)) = &mut self.opening
            && let Feedback::QuietUntil(deadline) = *feedback
            && now >= deadline
        {
            *feedback = Feedback::Visible;
            ui.dirty = true;
        }
        let Some(version) = version else {
            if self.opening.is_some()
                && workbench
                    .documents
                    .reload_ready(lookup.target.source.pane.buffer_id)
            {
                self.opening = None;
                ui.show_notice("Resolve the document conflict before requesting code actions");
            }
            return Ok(());
        };
        lookup.version = Some(version);
        let phase = std::mem::replace(&mut lookup.phase, Phase::Stopped);
        lookup.phase = match phase {
            Phase::Scheduled(deadline) if now < deadline && self.opening.is_none() => phase,
            Phase::Stopped if self.opening.is_none() => phase,
            Phase::Scheduled(_) | Phase::Stopped => {
                self.next_id = self
                    .next_id
                    .checked_add(1)
                    .context("code action request ID sequence exhausted")?;
                let id = CodeActionRequestId(self.next_id);
                let request = CodeActionRequest {
                    id,
                    buffer_id: lookup.target.source.pane.buffer_id,
                    version,
                    range: lookup.target.range.clone(),
                };
                active.send(&ClientMessage::CodeActions { request })?;
                Phase::Running(id)
            }
            Phase::Ready(result) => match (self.opening.take(), result) {
                (None, Ok(menu)) => Phase::Ready(Ok(menu)),
                (None, Err(_)) => Phase::Stopped,
                (Some(_), Ok(menu)) if menu.items.is_empty() => {
                    ui.show_notice("No code actions available");
                    Phase::Ready(Ok(menu))
                }
                (Some((query, _)), Ok(menu)) => {
                    workbench.show_code_actions(query, version, menu);
                    ui.dirty = true;
                    Phase::Stopped
                }
                (Some(_), Err(error)) => {
                    ui.show_error(error);
                    Phase::Stopped
                }
            },
            Phase::Running(_) => phase,
        };
        Ok(())
    }
}
