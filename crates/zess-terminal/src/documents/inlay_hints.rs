use super::{Documents, Recovery, SubscriptionRead};
use std::collections::BTreeMap;
use zess_error::ErrorReport;
use zess_protocol::{ClientMessage, InlayHint, InlayHintRequest, workspace_view::DocumentPane};

struct Coverage {
    request: InlayHintRequest,
    pending: bool,
}

#[derive(Default)]
pub(super) struct InlayHints {
    next_id: u64,
    views: BTreeMap<u64, Coverage>,
    outgoing: BTreeMap<u64, Option<InlayHintRequest>>,
}

impl Documents {
    pub(crate) fn toggle_inlay_hints(&mut self, buffer: u64, configured: bool) {
        let doc = self
            .copies
            .get_mut(&buffer)
            .expect("an editable language document is loaded");
        doc.inlay_hints = Some(!doc.inlay_hints.unwrap_or(configured));
        self.refresh_inlay_hints(buffer);
    }

    pub(crate) fn refresh_inlay_hints(&mut self, buffer: u64) -> bool {
        self.clear_inlay_hints(|_, request| request.buffer_id == buffer)
    }

    fn inlay_hint_version(&self, buffer: u64) -> Option<u64> {
        let doc = self.copies.get(&buffer)?;
        (matches!(
            self.subscriptions.get(&buffer),
            Some(SubscriptionRead::Settled)
        ) && doc.reload.is_none()
            && matches!(doc.recovery, Recovery::Ready)
            && !doc.has_pending())
        .then_some(doc.version)
    }

    pub(crate) fn prepare_inlay_hints(
        &mut self,
        pane: DocumentPane,
        configured: bool,
    ) -> Option<u64> {
        let doc = self.copies.get(&pane.buffer_id)?;
        let version = if doc.inlay_hints.unwrap_or(configured) {
            self.inlay_hint_version(pane.buffer_id)
        } else {
            None
        };
        self.clear_inlay_hints(|view, request| {
            view == pane.view_id
                && (request.buffer_id != pane.buffer_id || Some(request.version) != version)
        });
        version
    }

    pub(crate) fn request_inlay_hints(&mut self, pane: DocumentPane, version: u64) {
        let DocumentPane { buffer_id, view_id } = pane;
        let text = &self.copies[&buffer_id].text;
        let visible = text.visible_lines(view_id);
        if visible.is_empty() {
            self.clear_inlay_hints(|view, _| view == view_id);
            return;
        }

        let hints = &mut self.inlay_hints;
        if let Some(entry) = hints.views.get(&view_id)
            && entry.request.lines.start <= visible.start
            && entry.request.lines.end >= visible.end
        {
            return;
        }

        let margin = visible.len();
        hints.next_id += 1;
        let request = InlayHintRequest {
            id: hints.next_id,
            buffer_id,
            version,
            lines: visible.start.saturating_sub(margin)
                ..(visible.end + margin).min(text.line_count()),
        };
        hints.outgoing.insert(view_id, Some(request.clone()));
        hints.views.insert(
            view_id,
            Coverage {
                request,
                pending: true,
            },
        );
    }

    pub(crate) fn inlay_hint_requests(&mut self) -> impl Iterator<Item = ClientMessage> {
        std::mem::take(&mut self.inlay_hints.outgoing)
            .into_iter()
            .map(|(view_id, request)| ClientMessage::InlayHints { view_id, request })
    }

    pub(crate) fn receive_inlay_hints(
        &mut self,
        view_id: u64,
        request: &InlayHintRequest,
        result: Result<Vec<InlayHint>, ErrorReport>,
    ) -> Result<bool, ErrorReport> {
        if self.inlay_hint_version(request.buffer_id) != Some(request.version) {
            return Ok(false);
        }
        let Some(entry) = self.inlay_hints.views.get_mut(&view_id) else {
            return Ok(false);
        };
        if !entry.pending || entry.request != *request {
            return Ok(false);
        }

        entry.pending = false;
        let text = &mut self
            .copies
            .get_mut(&request.buffer_id)
            .expect("the requested version is loaded")
            .text;
        match result {
            Ok(hints) => {
                text.set_inlay_hints(view_id, hints);
                Ok(true)
            }
            Err(error) => {
                text.set_inlay_hints(view_id, Vec::new());
                Err(error)
            }
        }
    }

    pub(crate) fn clear_inlay_hints(
        &mut self,
        discard: impl Fn(u64, &InlayHintRequest) -> bool,
    ) -> bool {
        let hints = &mut self.inlay_hints;
        let mut changed = false;
        for (view, entry) in hints
            .views
            .extract_if(.., |&view, entry| discard(view, &entry.request))
        {
            changed = true;
            if entry.pending {
                hints.outgoing.insert(view, None);
            }
            if let Some(doc) = self.copies.get_mut(&entry.request.buffer_id)
                && doc.views.contains(&view)
            {
                doc.text.set_inlay_hints(view, Vec::new());
            }
        }
        changed
    }

    pub(super) fn reset_inlay_hints(&mut self) {
        self.clear_inlay_hints(|_, _| true);
        self.inlay_hints.outgoing.clear();
    }
}
