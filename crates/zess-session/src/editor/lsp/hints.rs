use helix_lsp_types::{InlayHint as Hint, InlayHintKind as Kind, InlayHintLabel};
use zess_protocol::{InlayHint, InlayHintKind};

use super::*;

impl Session {
    pub(crate) fn request_inlay_hints(
        &mut self,
        view_id: ViewId,
        request: Option<InlayHintRequest>,
    ) {
        self.cancel_language_requests(
            |target| matches!(target, Request::Hints { view_id: id, .. } if *id == view_id),
        );
        self.client_state.lsp.messages.retain(|message| !matches!(message, ServerMessage::InlayHints { view_id: id, .. } if *id == view_id));
        if let Some(request) = request
            && let Err(error) = self.send_hint_request(view_id, &request)
        {
            self.publish_hints(view_id, request, Err(error));
        }
    }

    fn send_hint_request(&mut self, view_id: ViewId, request: &InlayHintRequest) -> Result<()> {
        let buffer = request.buffer_id;
        anyhow::ensure!(
            self.document_visible_to_client(buffer),
            "document is unavailable"
        );
        let Some(Buffer::Text(text)) = self.buffers.get(&buffer) else {
            bail!("inlay hints require a text document");
        };
        let (document, server) = self
            .language_servers
            .first_provider(buffer, Feature::InlayHints)
            .context("no language server supports inlay hints for this document")?;
        let source = Source::capture(buffer, text, document)?;
        anyhow::ensure!(
            source.version == request.version,
            "inlay hint source changed"
        );
        let rope = text.rope();
        let lines = &request.lines;
        anyhow::ensure!(
            !lines.is_empty() && lines.end <= rope.len_lines(),
            "invalid inlay hint line range"
        );
        server.sync(&document.uri, &document.language_id, text)?;
        let start = Position::new(lines.start.try_into()?, 0);
        let end = server.encoding().at(rope, rope.line_to_char(lines.end))?;
        server.request(
            "textDocument/inlayHint",
            json!({"textDocument":{"uri":document.uri},"range":{"start":start,"end":end}}),
            PendingRequest {
                owner: self.active_client.clone(),
                target: Request::Hints {
                    view_id,
                    source,
                    request: request.clone(),
                },
            },
        )
    }

    pub(super) fn complete_hints(
        &mut self,
        view_id: ViewId,
        source: &Source,
        request: InlayHintRequest,
        result: Result<Value>,
        encoding: Encoding,
    ) {
        let result = result.and_then(|value| {
            let text = source.current(self)?;
            let hints = serde_json::from_value::<Option<Vec<Hint>>>(value)?.unwrap_or_default();
            let mut hints = hints
                .into_iter()
                .filter_map(|hint| {
                    if !request.lines.contains(&(hint.position.line as usize)) {
                        return None;
                    }
                    let position = encoding.strict_offset(text.rope(), hint.position)?;
                    let label = match hint.label {
                        InlayHintLabel::String(label) => label,
                        InlayHintLabel::LabelParts(parts) => {
                            parts.into_iter().map(|part| part.value).collect()
                        }
                    };
                    if label.is_empty() {
                        return None;
                    }
                    Some(InlayHint {
                        position,
                        label: label.replace(char::is_control, " "),
                        kind: match hint.kind {
                            Some(Kind::TYPE) => InlayHintKind::Type,
                            Some(Kind::PARAMETER) => InlayHintKind::Parameter,
                            _ => InlayHintKind::Other,
                        },
                        padding_left: hint.padding_left.unwrap_or(false),
                        padding_right: hint.padding_right.unwrap_or(false),
                    })
                })
                .collect::<Vec<_>>();
            hints.sort_by_key(|hint| hint.position);
            Ok(hints)
        });
        self.publish_hints(view_id, request, result);
    }

    fn publish_hints(
        &mut self,
        view_id: ViewId,
        request: InlayHintRequest,
        result: Result<Vec<InlayHint>>,
    ) {
        self.client_state
            .lsp
            .messages
            .push(ServerMessage::InlayHints {
                view_id,
                request,
                result: result.map_err(|error| zess_error::ErrorReport::capture(&error)),
            });
    }
}
