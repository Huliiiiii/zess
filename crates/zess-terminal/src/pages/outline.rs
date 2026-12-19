use std::collections::HashMap;
use std::path::PathBuf;

use zess_filter::{Case, Filter};
use zess_plugin::{
    BindingCatalog, BindingCommand, OUTLINE, OutlineAction, OutlineSymbol, StatusContext,
    outline_rows_with_paths,
};

use super::*;

#[derive(Default, PartialEq)]
pub(super) enum OutlineBackend {
    Client {
        options: Value,
    },
    #[default]
    Server,
}

impl OutlineBackend {
    fn from_catalog(catalog: &BindingCatalog) -> Self {
        if !matches!(
            catalog.implementation(OUTLINE),
            Some(BindingCommand::OpenOutline)
        ) {
            return Self::Server;
        }
        let options = catalog
            .status
            .view_options
            .get(OUTLINE)
            .cloned()
            .unwrap_or_else(|| json!({}));
        let statusline = options
            .get("statusline")
            .and_then(Value::as_str)
            .unwrap_or("default");
        if !statusline.is_empty()
            && catalog
                .status
                .format_local(
                    statusline,
                    &StatusContext {
                        kind: OUTLINE.into(),
                        options: options.clone(),
                        ..Default::default()
                    },
                )
                .is_none()
        {
            return Self::Server;
        }
        Self::Client { options }
    }
}

#[derive(Clone)]
pub(super) struct ClientOutline {
    filter: Filter,
    collapsed: HashSet<String>,
    symbols: Vec<OutlineSymbol>,
    source: OutlineSource,
    waiting: bool,
}

#[derive(Clone)]
enum OutlineSource {
    Document {
        revision: Option<(u64, String)>,
        path: Option<PathBuf>,
    },
    MultiBuffer(ProjectDocuments),
}

impl ClientOutline {
    fn new(source: OutlineSource, filter: Option<&PageFilter>) -> Self {
        let filter = filter
            .map(super::filter::filter_query)
            .and_then(|query| Filter::compile(&query, Case::Sensitive).ok())
            .unwrap_or_default();
        Self {
            filter,
            collapsed: HashSet::new(),
            symbols: Vec::new(),
            source,
            waiting: true,
        }
    }

    fn replace_symbols(&mut self, symbols: Vec<OutlineSymbol>) -> HashMap<String, String> {
        fn identity(symbol: &OutlineSymbol) -> (&str, &str, usize) {
            (&symbol.kind, &symbol.name, symbol.depth)
        }

        if self.symbols.is_empty() {
            self.symbols = symbols;
            return HashMap::new();
        }

        let mut next_ids = HashMap::new();
        for symbol in &symbols {
            next_ids
                .entry(identity(symbol))
                .and_modify(|id| *id = None)
                .or_insert(Some(symbol.id.as_str()));
        }
        let ids_at_same_location = symbols
            .iter()
            .map(|symbol| (symbol.id.as_str(), identity(symbol)))
            .collect::<HashMap<_, _>>();
        let ids = self
            .symbols
            .iter()
            .filter_map(|symbol| {
                let identity = identity(symbol);
                let same_location = ids_at_same_location.get(symbol.id.as_str()) == Some(&identity);
                let id = if same_location {
                    symbol.id.as_str()
                } else {
                    next_ids.get(&identity).copied().flatten()?
                };
                Some((symbol.id.clone(), id.to_owned()))
            })
            .collect::<HashMap<_, _>>();
        self.collapsed = self
            .collapsed
            .iter()
            .filter_map(|id| ids.get(id).cloned())
            .collect();
        self.symbols = symbols;
        ids
    }
}

impl Page {
    pub(super) fn outline_filter(&self) -> Option<&Filter> {
        match &self.rows {
            PageRows::ClientOutline(outline) => Some(&outline.filter),
            _ => None,
        }
    }

    pub(super) const fn has_local_outline(&self) -> bool {
        matches!(self.rows, PageRows::ClientOutline(_))
    }

    pub(super) fn multi_buffer(&self) -> Option<&ProjectDocuments> {
        let PageRows::ClientOutline(outline) = &self.rows else {
            return None;
        };
        match &outline.source {
            OutlineSource::MultiBuffer(documents) => Some(documents),
            OutlineSource::Document { .. } => None,
        }
    }

    pub(super) fn has_document_outline(&self) -> bool {
        self.has_local_outline() && self.multi_buffer().is_none()
    }

    pub(super) fn restore_project_symbols(&mut self) {
        let source = &mut self.position.source;
        if source.kind.as_str() == OUTLINE
            && let Some(targets) = source.argument.get("project_symbols")
            && let Ok(targets) = serde_json::from_value(targets.clone())
        {
            source.argument = Value::Null;
            self.set_project_symbols(ProjectDocuments::new(targets));
        }
    }

    fn set_project_symbols(&mut self, documents: ProjectDocuments) {
        self.display.title = "Outline · Project Diff".into();
        self.options = json!({"double-click-command": "outline.open"});
        self.rows = PageRows::ClientOutline(Box::new(ClientOutline::new(
            OutlineSource::MultiBuffer(documents),
            self.position.filter.as_ref(),
        )));
    }

    pub(super) fn prepare_outline(&mut self, backend: &OutlineBackend) {
        if self.multi_buffer().is_some() {
            return;
        }
        if self.position.source.kind.as_str() != OUTLINE {
            return;
        }
        let OutlineBackend::Client { options } = backend else {
            if matches!(
                self.rows,
                PageRows::ClientOutline(_) | PageRows::ServerOutline
            ) {
                self.rows = PageRows::default();
                self.display = Display::default();
                self.item_count = 0;
            }
            return;
        };
        if self.position.source_buffer.is_none() || matches!(self.rows, PageRows::ServerOutline) {
            return;
        }
        self.options.clone_from(options);
        if self.has_local_outline() {
            return;
        }
        self.position.clone_from = None;
        self.rows = PageRows::ClientOutline(Box::new(ClientOutline::new(
            OutlineSource::Document {
                revision: None,
                path: None,
            },
            self.position.filter.as_ref(),
        )));
        self.identity = None;
        self.display = Display {
            title: "Outline · [scratch]".into(),
            loading: true,
            ..Display::default()
        };
    }

    pub(super) fn publish_outline_header(&mut self) {
        let PageRows::ClientOutline(outline) = &self.rows else {
            return;
        };
        if outline.filter.is_empty() || self.position.mode == ModeId::FILTER {
            self.display.header.clear();
        } else {
            self.display.header = format!("/{}", outline.filter.source());
        }
    }

    fn publish_outline_rows(&mut self, anchors: Option<ItemAnchors>, height: u16) {
        let PageRows::ClientOutline(outline) = &self.rows else {
            return;
        };
        let documents = self.multi_buffer();
        self.display.rows = outline_rows_with_paths(
            &outline.symbols,
            |id| outline.collapsed.contains(id),
            &outline.filter,
            |id| documents.and_then(|documents| documents.symbol_path(id)),
        );
        self.jump = None;
        if let Some(anchors) = anchors {
            self.restore_item_anchors(anchors, height);
        } else {
            self.position.selection = ItemSelection::default();
            self.position.scroll = 0;
            self.position.selection.reconcile(&self.display.rows);
        }
        self.publish_outline_header();
        self.measure_display();
    }
}

impl Pages {
    pub(crate) fn has_multi_buffer_outline(&self) -> bool {
        self.stack
            .last()
            .is_some_and(|page| page.multi_buffer().is_some())
    }

    pub(super) fn open_multi_buffer_outline(&mut self, documents: ProjectDocuments) {
        self.suspended = false;
        self.cover();
        let mut page = Page::new(
            self.transport.allocate_page(),
            PageSource {
                kind: OUTLINE.into(),
                argument: Value::Null,
            },
            None,
            self.transport.clone(),
        );
        page.set_project_symbols(documents);
        self.navigated = true;
        self.stack.push(page);
        self.subscribe();
    }

    pub(super) fn receive_multi_buffer_outline(
        &mut self,
        symbols: impl IntoIterator<
            Item = (
                super::project_symbols::ProjectDocument,
                zess_plugin::SymbolSourceFingerprint,
                OutlineSymbol,
            ),
        >,
    ) {
        let Some(page) = self.stack.last_mut() else {
            return;
        };
        let PageRows::ClientOutline(outline) = &mut page.rows else {
            return;
        };
        let OutlineSource::MultiBuffer(documents) = &mut outline.source else {
            return;
        };
        outline.symbols = documents.outline(symbols);
        outline.waiting = false;
        page.display.loading = false;
        page.publish_outline_rows(Some(page.item_anchors()), self.height);
    }

    pub(crate) fn configure_outline(&self, catalog: &BindingCatalog) -> bool {
        let next = OutlineBackend::from_catalog(catalog);
        let mut backend = self.transport.outline_backend.borrow_mut();
        if *backend == next {
            return false;
        }
        *backend = next;
        true
    }

    pub(crate) fn can_open_client_outline(&self) -> bool {
        matches!(
            *self.transport.outline_backend.borrow(),
            OutlineBackend::Client { .. }
        )
    }

    pub(crate) fn reconcile_outline_backend(&mut self) {
        let Some(page) = self.stack.last_mut() else {
            return;
        };
        if page.position.source.kind.as_str() != OUTLINE || page.multi_buffer().is_some() {
            return;
        }
        if page.has_local_outline() {
            let backend = self.transport.outline_backend.borrow();
            if matches!(*backend, OutlineBackend::Client { .. }) {
                page.prepare_outline(&backend);
                return;
            }
        }
        self.release(false);
        self.subscribe();
    }

    pub(crate) fn poll_outline(&mut self, documents: &mut Documents) -> bool {
        if self.suspended {
            return false;
        }
        let Some(page) = self.stack.last_mut() else {
            return false;
        };
        let PageRows::ClientOutline(outline) = &mut page.rows else {
            return false;
        };
        let OutlineSource::Document {
            revision: previous_revision,
            path,
        } = &mut outline.source
        else {
            return false;
        };
        let Some(text) = page
            .position
            .source_buffer
            .and_then(|id| documents.text_mut(id))
        else {
            outline.waiting = true;
            return false;
        };
        let language = text.language_id();
        let revision = text.version();
        let title_changed = text.path() != path.as_deref();
        if title_changed {
            *path = text.path().map(std::path::Path::to_path_buf);
            page.display.title = format!(
                "Outline · {}",
                text.path()
                    .map_or_else(|| "[scratch]".into(), |path| path.to_string_lossy())
            );
        }
        if previous_revision.as_ref().is_some_and(|(previous, name)| {
            *previous == revision && language == Some(name.as_str())
        }) {
            outline.waiting = false;
            return title_changed;
        }
        if language.is_none() || !text.has_outline() || text.syntax_error().is_some() {
            page.rows = PageRows::ServerOutline;
            self.subscribe();
            return true;
        }
        let language = language
            .expect("outline support requires a language")
            .to_owned();
        if !text.poll_outline_syntax() {
            outline.waiting = true;
            return title_changed;
        }
        let symbols = text.outline();
        let update = previous_revision.replace((revision, language)).is_some();
        let ids = outline.replace_symbols(symbols);
        outline.waiting = false;
        let mut anchors = page.item_anchors();
        if update {
            anchors.remap(&ids);
            page.remap_filter_anchors(&ids);
        }
        page.display.loading = false;
        page.publish_outline_rows(Some(anchors), self.height);
        true
    }

    pub(super) fn apply_outline_filter(&mut self, filter: &Filter) -> bool {
        let Some(page) = self.stack.last_mut() else {
            return false;
        };
        let PageRows::ClientOutline(outline) = &mut page.rows else {
            return false;
        };
        outline.filter = filter.clone();
        page.publish_outline_rows(None, self.height);
        true
    }

    pub(super) fn outline_command(&mut self, name: &str) -> bool {
        let Some((OUTLINE, event)) = name.split_once('.') else {
            return false;
        };
        let Some(action) = OutlineAction::from_event(event) else {
            return false;
        };
        let Some(page) = self.stack.last_mut() else {
            return false;
        };
        let PageRows::ClientOutline(outline) = &mut page.rows else {
            return false;
        };
        let Some(primary) = &page.position.selection.primary else {
            return true;
        };
        let Some(index) = outline
            .symbols
            .iter()
            .position(|symbol| &symbol.id == primary)
        else {
            return true;
        };
        let symbol = &outline.symbols[index];
        if action == OutlineAction::Open {
            if !outline.waiting
                && let Some(buffer_id) = page.position.source_buffer
            {
                self.effects.push(HostRequest::FocusText {
                    buffer_id,
                    line: symbol.line,
                });
            }
        } else if outline
            .symbols
            .get(index + 1)
            .is_some_and(|next| next.depth > symbol.depth)
        {
            let unfold = action == OutlineAction::Unfold
                || (action == OutlineAction::Toggle && outline.collapsed.contains(primary));
            if unfold {
                outline.collapsed.remove(primary);
            } else {
                outline.collapsed.insert(primary.clone());
            }
            page.publish_outline_rows(Some(page.item_anchors()), self.height);
        }
        true
    }
}
