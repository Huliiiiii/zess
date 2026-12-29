use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use zess_filter::{Case, Filter, Query};
use zess_plugin::{SearchCursor, SearchMatch};
use zess_protocol::{
    DocumentRanges, SessionSnapshot,
    resource::{PageFilter, PageId},
    workspace_view::{ExcerptPosition, SearchPosition},
};

use super::{CursorNavigation, Effect, PaneSurface, PromptEvent, PromptTarget, Workbench};
use crate::pages::filter::{filter_query, page_filter};

pub(super) struct SearchSource {
    target: Target,
    search: SearchPosition,
}

enum Target {
    Open {
        navigation: CursorNavigation,
        pane: Option<(u64, Option<u64>)>,
        page: Option<PageId>,
    },
    Replace {
        layer: u64,
        filter_after_load: bool,
    },
}

impl SearchSource {
    pub(super) fn is_current(&self, workbench: &Workbench) -> bool {
        if workbench.editor.prompt_active() || workbench.editor.help_focused() {
            return false;
        }
        match self.target {
            Target::Open { pane, page, .. } => {
                pane == workbench.search_origin() && page == workbench.pages.active_page_id()
            }
            Target::Replace { layer, .. } => workbench.active_search_layer() == Some(layer),
        }
    }
}

pub(super) type SearchCache = BTreeMap<(u64, usize), CachedPage>;

pub(super) struct CachedPage {
    start: Option<SearchCursor>,
    next: Option<SearchCursor>,
    documents: Vec<DocumentRanges>,
    matches: Vec<SearchMatch>,
    saved: Option<(Option<PageFilter>, ExcerptPosition)>,
}

impl CachedPage {
    fn project(&self, search: &mut SearchPosition) -> Result<Vec<DocumentRanges>> {
        search.hidden_buffers.clear();
        let Some(query) = &search.filter else {
            search.visible_matches = self.documents.iter().map(|doc| doc.ranges.len()).sum();
            return Ok(self.documents.clone());
        };
        let filter = Filter::compile(&filter_query(query), Case::Sensitive)?;
        // The resolver emits one row per matching line and one document range per hit.
        let mut visible = self
            .matches
            .iter()
            .flat_map(|line| std::iter::repeat_n(line.row(&filter).is_some(), line.ranges.len()));
        let mut documents = Vec::new();
        for document in &self.documents {
            let mut document = document.clone();
            document.ranges.retain(|_| {
                visible
                    .next()
                    .expect("the resolver returned one filter entry per range")
            });
            if document.ranges.is_empty() {
                search.hidden_buffers.push(document.buffer_id);
            } else {
                documents.push(document);
            }
        }
        search.visible_matches = documents.iter().map(|doc| doc.ranges.len()).sum();
        Ok(documents)
    }
}

pub(super) struct FilterEdit {
    pub(super) layer: u64,
    // Keep the live view and its tracked positions until the preview is accepted.
    pub(super) original: Option<super::excerpts::ExcerptView>,
}

impl Workbench {
    fn search_origin(&self) -> Option<(u64, Option<u64>)> {
        let view = self.active_pane()?.view_id;
        Some((view, self.stack_top(view)))
    }

    pub(super) fn active_search_layer(&self) -> Option<u64> {
        let PaneSurface::Excerpts(layer) = self.active_surface() else {
            return None;
        };
        self.search_position(layer).map(|_| layer)
    }

    pub(super) fn start_workspace_search(&mut self, pattern: String) -> Result<()> {
        let target = Target::Open {
            navigation: self.begin_jump(),
            pane: self.search_origin(),
            page: self.pages.active_page_id(),
        };
        let search = SearchPosition {
            pattern,
            ..SearchPosition::default()
        };
        self.load_search_page(target, search)
    }

    fn load_search_page(&mut self, target: Target, search: SearchPosition) -> Result<()> {
        let pattern = search.pattern.clone();
        let start = search.starts.last().cloned();
        self.resolve_search(SearchSource { target, search }, pattern, start)
    }

    pub(super) fn search_resolved(
        &mut self,
        source: SearchSource,
        documents: Vec<DocumentRanges>,
        next: Option<SearchCursor>,
        matches: Vec<SearchMatch>,
    ) -> Result<()> {
        let SearchSource { target, mut search } = source;
        ensure!(
            documents.iter().map(|doc| doc.ranges.len()).sum::<usize>()
                == matches.iter().map(|line| line.ranges.len()).sum::<usize>(),
            "Search rows do not match the resolved document ranges"
        );
        let page = CachedPage {
            start: search.starts.last().cloned(),
            next: next.clone(),
            documents,
            matches,
            saved: None,
        };
        let index = search.starts.len();
        search.next = next;
        let documents = page.project(&mut search)?;
        let layer = match target {
            Target::Open { navigation, .. } => {
                self.open_search_results(navigation, search, documents)?
            }
            Target::Replace {
                layer,
                filter_after_load,
            } => {
                if filter_after_load {
                    self.open_search_filter(layer);
                }
                if let Err(error) = self.replace_search_results(
                    layer,
                    search,
                    documents,
                    ExcerptPosition::default(),
                ) {
                    if filter_after_load {
                        self.close_filter_prompt();
                    }
                    return Err(error);
                }
                self.searches.retain(|&(id, i), _| id != layer || i < index);
                layer
            }
        };
        self.searches.insert((layer, index), page);
        Ok(())
    }

    pub(super) fn search_command(
        &mut self,
        name: &str,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        let Some(layer) = self.active_search_layer() else {
            return Ok(false);
        };
        match name {
            "workspace.search.close" => {
                self.cancel_search_resolution();
                self.remove_layers(&[layer], false, state, effects)?;
            }
            "data.filter" => {
                self.cancel_search_resolution();
                self.begin_search_filter(layer)?;
            }
            "data.refresh" => {
                let mut search = self.search_position(layer).unwrap().clone();
                search.starts.clear();
                self.load_search_page(
                    Target::Replace {
                        layer,
                        filter_after_load: false,
                    },
                    search,
                )?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn change_search_page(
        &mut self,
        layer: u64,
        forward: bool,
        state: &SessionSnapshot,
    ) -> Result<()> {
        self.cancel_search_resolution();
        let mut search = self.search_position(layer).unwrap().clone();
        let index = search.starts.len();
        if forward {
            let Some(next) = search.next.take() else {
                return Ok(());
            };
            search.starts.push(next);
        } else if search.starts.pop().is_none() {
            return Ok(());
        }
        let position = self.excerpt_position(layer);
        if let Some(page) = self.searches.get_mut(&(layer, index)) {
            page.saved = position.map(|position| (search.filter.clone(), position));
        }
        let retained = self.stack_documents();
        let Some(page) = self.cached_search_page(layer, &search).filter(|page| {
            page.documents.iter().all(|doc| {
                retained.contains(&doc.buffer_id)
                    || state.workspace.buffers.contains(&doc.buffer_id)
            })
        }) else {
            return self.load_search_page(
                Target::Replace {
                    layer,
                    filter_after_load: false,
                },
                search,
            );
        };
        search.next.clone_from(&page.next);
        let documents = page.project(&mut search)?;
        let position = page
            .saved
            .as_ref()
            .filter(|(filter, _)| filter == &search.filter)
            .map(|(_, position)| position.clone())
            .unwrap_or_default();
        self.replace_search_results(layer, search, documents, position)
    }

    fn cached_search_page(&self, layer: u64, search: &SearchPosition) -> Option<&CachedPage> {
        let page = self.searches.get(&(layer, search.starts.len()))?;
        (page.start.as_ref() == search.starts.last()
            && page.documents.iter().all(|doc| {
                self.documents.synchronized_version(doc.buffer_id) == Some(doc.version)
                    || (self
                        .search_position(layer)
                        .is_some_and(|current| current.starts == search.starts)
                        && self.documents.text(doc.buffer_id).is_none())
            }))
        .then_some(page)
    }

    fn begin_search_filter(&mut self, layer: u64) -> Result<()> {
        let search = self.search_position(layer).unwrap();
        if self.cached_search_page(layer, search).is_none() {
            return self.load_search_page(
                Target::Replace {
                    layer,
                    filter_after_load: true,
                },
                search.clone(),
            );
        }
        self.open_search_filter(layer);
        Ok(())
    }

    fn open_search_filter(&mut self, layer: u64) {
        let search = self.search_position(layer).unwrap();
        let query = search
            .filter
            .as_ref()
            .map_or_else(Query::default, filter_query);
        self.editor.open_filter_prompt(query);
        self.prompt = Some(PromptTarget::SearchFilter(Box::new(FilterEdit {
            layer,
            original: None,
        })));
    }

    pub(super) fn notify_search_filter(&mut self, event: PromptEvent) {
        let Some(PromptTarget::SearchFilter(edit)) = &self.prompt else {
            return;
        };
        let layer = edit.layer;
        if !matches!(event, PromptEvent::Cancel) {
            if let Err(error) = self.preview_search_filter(layer) {
                self.editor.set_prompt_error(error.to_string());
                return;
            }
            if matches!(event, PromptEvent::Changed) {
                return;
            }
        }
        let Some(PromptTarget::SearchFilter(edit)) = self.prompt.take() else {
            unreachable!("a search preview keeps its filter prompt open")
        };
        if let Some(original) = edit.original {
            let discarded =
                if matches!(event, PromptEvent::Cancel) && self.search_position(layer).is_some() {
                    self.swap_results(layer, original)
                } else {
                    original
                };
            self.documents.remove_view(discarded.view_id);
        }
        self.editor.reset_input();
    }

    fn preview_search_filter(&mut self, layer: u64) -> Result<()> {
        let mut search = self
            .search_position(layer)
            .context("Search results have been closed")?
            .clone();
        let filter = page_filter(&Query {
            kind: self.editor.query_kind().unwrap_or_default(),
            text: self.editor.prompt_text().to_owned(),
        });
        if filter == search.filter {
            return Ok(());
        }
        search.filter = filter;
        let documents = self
            .searches
            .get(&(layer, search.starts.len()))
            .context("Search page is no longer available")?
            .project(&mut search)?;
        self.replace_search_results(layer, search, documents, ExcerptPosition::default())
    }
}
