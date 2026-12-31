use helix_lsp_types::OneOf;
use zess_protocol::SymbolPosition;

use super::*;

impl Document {
    fn symbol_provider(&self) -> Option<&ServerKey> {
        self.providers(Feature::GotoDefinition)
            .find_map(|(key, _)| (key.name == "clangd").then_some(key))
    }
}

impl LanguageServers {
    pub(in crate::editor) fn supports_symbol_name(&self, buffer: BufferId) -> bool {
        self.documents
            .get(&buffer)
            .and_then(Document::symbol_provider)
            .is_some()
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SymbolDetails {
    name: String,
    container_name: String,
}

pub(super) struct SymbolCopy {
    word: String,
    client_request: Option<u64>,
}

impl SymbolCopy {
    fn qualified_name(&self, value: Value) -> Option<String> {
        let symbol =
            match serde_json::from_value::<OneOf<SymbolDetails, [SymbolDetails; 1]>>(value).ok()? {
                OneOf::Left(symbol) | OneOf::Right([symbol]) => symbol,
            };
        if symbol.name != self.word {
            return None;
        }
        let container = symbol
            .container_name
            .strip_suffix("::")
            .unwrap_or(&symbol.container_name);
        if container
            .split("::")
            .any(|part| part.is_empty() || !part.chars().all(helix_core::chars::char_is_word))
        {
            return None;
        }
        Some(format!("{container}::{}", symbol.name))
    }
}

impl Session {
    pub(in crate::editor) fn cancel_symbol_copy(&mut self) {
        self.cancel_language_requests(|target| matches!(target, Request::SymbolName(..)));
    }

    pub(crate) fn request_symbol_name(&mut self, id: u64, position: SymbolPosition) {
        if let Some(text) = self.document(position.buffer_id)
            && text.document_version() == position.version
            && let Some(word) = text.word_at(position.row, position.column)
            && self.send_symbol_request(position, word, Some(id)).is_ok()
        {
            return;
        }
        self.client_state
            .lsp
            .messages
            .push(ServerMessage::SymbolName { id, name: None });
    }

    pub(in crate::editor) fn copy_symbol_name(&mut self, position: SymbolPosition, word: String) {
        if self
            .send_symbol_request(position, word.clone(), None)
            .is_err()
        {
            self.client_state.clipboard_writes.push(word);
        }
    }

    fn send_symbol_request(
        &mut self,
        position: SymbolPosition,
        word: String,
        client_request: Option<u64>,
    ) -> Result<()> {
        self.cancel_symbol_copy();
        let buffer = position.buffer_id;
        anyhow::ensure!(
            self.document_visible_to_client(buffer),
            "document is unavailable"
        );
        let Some(Buffer::Text(text)) = self.buffers.get(&buffer) else {
            bail!("symbol names require a text document");
        };
        let document = self
            .language_servers
            .documents
            .get(&buffer)
            .context("no language server document")?;
        let key = document
            .symbol_provider()
            .context("no symbol name provider")?;
        let Some(ServerState::Running(server)) = self.language_servers.servers.get_mut(key) else {
            bail!("symbol name provider is unavailable");
        };
        let source = Source::capture(buffer, text, document)?;
        anyhow::ensure!(source.version == position.version, "symbol source changed");
        server.sync(&document.uri, &document.language_id, text)?;
        anyhow::ensure!(
            server.synchronized(&document.uri, source.version),
            "symbol source is not synchronized"
        );
        let position = server
            .encoding()
            .position(text.rope(), position.row, position.column)?;
        server.request(
            "textDocument/symbolInfo",
            json!({"textDocument":{"uri":document.uri},"position":position}),
            PendingRequest {
                owner: self.active_client.clone(),
                target: Request::SymbolName(
                    source,
                    SymbolCopy {
                        word,
                        client_request,
                    },
                ),
            },
        )
    }

    pub(super) fn complete_symbol_name(
        &mut self,
        source: &Source,
        copy: SymbolCopy,
        result: Result<Value>,
    ) {
        let name = result
            .ok()
            .filter(|_| source.current(self).is_ok())
            .and_then(|value| copy.qualified_name(value));
        if let Some(id) = copy.client_request {
            self.client_state
                .lsp
                .messages
                .push(ServerMessage::SymbolName { id, name });
        } else {
            self.client_state
                .clipboard_writes
                .push(name.unwrap_or(copy.word));
        }
    }
}
