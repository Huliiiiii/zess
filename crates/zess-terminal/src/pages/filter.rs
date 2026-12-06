use anyhow::Result;
use std::collections::HashMap;
use zess_filter::{Case, Filter, Query, QueryKind};
use zess_plugin::{BindingCatalog, PathFilter};
use zess_protocol::workspace_view::pages::PreviewPosition;

use crate::editor::filter::{FilterExit, FilterTarget};

use super::*;

pub(crate) struct ItemAnchors {
    selection: ItemSelection,
    primary_row: Option<usize>,
    top: Option<(String, usize)>,
    scroll: usize,
}

impl ItemAnchors {
    pub(super) fn remap(&mut self, ids: &HashMap<String, String>) {
        self.selection.primary = self
            .selection
            .primary
            .as_ref()
            .and_then(|id| ids.get(id))
            .cloned();
        self.selection.anchor = self
            .selection
            .anchor
            .as_ref()
            .and_then(|id| ids.get(id))
            .cloned();
        self.selection.selected = self
            .selection
            .selected
            .iter()
            .filter_map(|id| ids.get(id).cloned())
            .collect();
        self.top = self
            .top
            .as_ref()
            .and_then(|(id, offset)| ids.get(id).map(|id| (id.clone(), *offset)));
    }
}

enum LocalFilter {
    Text(Filter),
    Path(PathFilter),
}

pub(super) struct PageFilterEdit {
    original: Option<PageFilter>,
    compiled: Option<LocalFilter>,
    mode: ModeId,
    preview: Option<PreviewPosition>,
    anchors: ItemAnchors,
}

pub(super) fn filter_query(filter: &PageFilter) -> Query {
    Query {
        kind: match filter.kind {
            FilterKind::Plain => QueryKind::Plain,
            FilterKind::Glob => QueryKind::Glob,
            FilterKind::Regex => QueryKind::Regex,
        },
        text: filter.text.clone(),
    }
}

impl Page {
    fn local_filter(&self) -> Option<LocalFilter> {
        match &self.rows {
            PageRows::WorkspaceFiles(_) => self.local_file_filter().cloned().map(LocalFilter::Path),
            PageRows::Git(_) => self.local_git_filter().cloned().map(LocalFilter::Path),
            PageRows::ClientOutline(_) => self.outline_filter().cloned().map(LocalFilter::Text),
            PageRows::ProjectSymbols(symbols) => Some(LocalFilter::Text(symbols.filter().clone())),
            PageRows::WorkspaceSearch(search) => Some(LocalFilter::Text(search.filter().clone())),
            _ => None,
        }
    }

    fn compile_item_filter(&self, query: &Query) -> Result<LocalFilter> {
        match &self.rows {
            PageRows::Git(_) | PageRows::WorkspaceFiles(_) => Ok(LocalFilter::Path(
                PathFilter::compile(query, Case::Sensitive)?,
            )),
            PageRows::ProjectSymbols(_) => Ok(LocalFilter::Text(Filter::compile(
                query,
                Case::Insensitive,
            )?)),
            PageRows::Plugin(_) if self.item_filter_domain == ItemFilterDomain::WorkspacePath => {
                Ok(LocalFilter::Path(PathFilter::compile(
                    query,
                    Case::Sensitive,
                )?))
            }
            _ => Ok(LocalFilter::Text(Filter::compile(query, Case::Sensitive)?)),
        }
    }

    pub(super) fn remap_filter_anchors(&mut self, ids: &HashMap<String, String>) {
        if let Some(edit) = &mut self.filter_edit {
            edit.anchors.remap(ids);
        }
    }

    pub(super) fn item_anchors(&self) -> ItemAnchors {
        let scroll = self.position.scroll;
        let top = self
            .display
            .rows
            .iter()
            .skip(scroll)
            .enumerate()
            .find(|(_, row)| !row.id.is_empty())
            .map(|(offset, row)| (row.id.clone(), offset));
        ItemAnchors {
            primary_row: self
                .display
                .rows
                .iter()
                .position(|row| Some(&row.id) == self.position.selection.primary.as_ref()),
            selection: self.position.selection.clone(),
            top,
            scroll,
        }
    }

    pub(super) fn restore_item_anchors(&mut self, mut anchors: ItemAnchors, height: u16) -> bool {
        let rows = &self.display.rows;
        let top = anchors.top.and_then(|(id, offset)| {
            rows.iter()
                .position(|row| row.id == id)
                .map(|index| index.saturating_sub(offset))
        });
        self.position.scroll =
            top.unwrap_or(anchors.scroll)
                .min(zess_ui::scroll_limit_with_margin(
                    rows.len(),
                    self.item_rows(height).len(),
                    5,
                ));
        if let Some(previous_row) = anchors.primary_row
            && !anchors
                .selection
                .primary
                .as_ref()
                .is_some_and(|primary| rows.iter().any(|row| &row.id == primary))
        {
            anchors.selection.primary = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| !row.id.is_empty())
                .min_by_key(|(index, _)| index.abs_diff(previous_row))
                .map(|(_, row)| row.id.clone());
        }
        anchors.selection.reconcile(rows);
        let moved = anchors.selection != self.position.selection;
        self.position.selection = anchors.selection;
        if let Some(subscription) = &mut self.subscription {
            subscription.reconcile_source_navigation(self.position.selection.primary.as_deref());
        }
        moved
    }

    pub(super) fn save_filter_position(&self, position: &mut PagePosition<ModeId>) {
        let anchors = if let Some(edit) = &self.filter_edit {
            position.filter.clone_from(&edit.original);
            position.mode = edit.mode;
            position.preview.clone_from(&edit.preview);
            Some(&edit.anchors)
        } else {
            self.pending_filter_anchors.as_ref()
        };
        if let Some(anchors) = anchors {
            position.selection.clone_from(&anchors.selection);
            position.scroll = anchors.scroll;
        }
    }
}

impl Pages {
    pub(crate) fn item_anchors(&self) -> ItemAnchors {
        self.stack
            .last()
            .expect("capturing item anchors requires an open list")
            .item_anchors()
    }

    pub(crate) fn restore_item_anchors(&mut self, anchors: ItemAnchors) {
        if let Some(page) = self.stack.last_mut() {
            page.restore_item_anchors(anchors, self.height);
        }
    }

    pub(crate) fn filter_target_id(
        &self,
        catalog: Option<&BindingCatalog>,
    ) -> Option<(PageId, Option<u64>)> {
        if self.suspended {
            return None;
        }
        let page = self.stack.last()?;
        let subscription = page.subscription_id();
        let filterable = page.has_local_outline()
            || matches!(page.rows, PageRows::ProjectSymbols(_))
            || catalog
                .is_some_and(|catalog| catalog.supports_item_filter(&page.position.source.kind));
        (filterable
            && (subscription.is_some() || page.has_local_outline())
            && page.previews.scope().is_none())
        .then_some((page.position.page_id, subscription))
    }

    pub(crate) fn filter(&mut self, filter: Option<&PageFilter>) {
        let query = filter.map_or_else(Query::default, filter_query);
        if let Err(error) = self.set_filter(&query) {
            self.effects.push(HostRequest::Error {
                error: zess_error::ErrorReport::capture(&error),
            });
        }
    }

    pub(crate) fn abort_filter(&mut self) {
        self.finish_filter(FilterExit::Cancel);
    }

    fn apply_item_filter(&mut self, filter: Option<LocalFilter>, position: Option<PageFilter>) {
        let page = self
            .stack
            .last_mut()
            .expect("applying an item filter requires an open list");
        page.position.filter = position;
        let applied = match (&mut page.rows, filter) {
            (PageRows::ProjectSymbols(project), Some(LocalFilter::Text(filter))) => {
                project.set_filter(filter);
                self.publish_project_symbol_rows();
                true
            }
            (PageRows::ClientOutline(_), Some(LocalFilter::Text(filter))) => {
                self.apply_outline_filter(&filter)
            }
            (PageRows::WorkspaceSearch(_), Some(LocalFilter::Text(filter))) => {
                self.apply_workspace_search_filter(&filter)
            }
            (PageRows::WorkspaceFiles(_), Some(LocalFilter::Path(filter))) => {
                self.apply_local_file_filter(&filter)
            }
            (PageRows::Git(_), Some(LocalFilter::Path(filter))) => {
                self.apply_local_git_filter(&filter)
            }
            _ => false,
        };
        if !applied {
            self.update(ResourceEvent::FilterChanged);
        }
    }
}

impl FilterTarget for Pages {
    fn begin_filter(&mut self) -> Query {
        let page = self
            .stack
            .last_mut()
            .expect("starting an item filter requires an open list");
        let original = page.position.filter.clone();
        let query = original.as_ref().map_or_else(Query::default, filter_query);
        page.filter_edit = Some(PageFilterEdit {
            original,
            compiled: page.local_filter(),
            mode: page.position.mode,
            preview: page
                .previews
                .snapshot()
                .or_else(|| page.position.preview.clone()),
            anchors: page
                .pending_filter_anchors
                .take()
                .unwrap_or_else(|| page.item_anchors()),
        });
        self.set_mode(ModeId::FILTER);
        query
    }

    fn set_filter(&mut self, query: &Query) -> Result<()> {
        let Some(page) = self.stack.last_mut() else {
            return Ok(());
        };
        let position = (!query.text.is_empty()).then(|| PageFilter {
            kind: match query.kind {
                QueryKind::Plain => FilterKind::Plain,
                QueryKind::Glob => FilterKind::Glob,
                QueryKind::Regex => FilterKind::Regex,
            },
            text: query.text.clone(),
        });
        if page.position.filter == position {
            return Ok(());
        }
        let filter = page.compile_item_filter(query)?;
        page.pending_filter_anchors = None;
        self.apply_item_filter(Some(filter), position);
        Ok(())
    }

    #[expect(
        clippy::similar_names,
        reason = "exit is the requested outcome and edit is the active filter edit"
    )]
    fn finish_filter(&mut self, exit: FilterExit) {
        let Some(page) = self.stack.last_mut() else {
            return;
        };
        let Some(edit) = page.filter_edit.take() else {
            return;
        };
        if matches!(exit, FilterExit::Accept) {
            let select = (page.has_local_file_rows()
                || (page.has_local_git_files()
                    && page.cache_policy
                        == PageCachePolicy::GitFiles(zess_plugin::GitFilePage::Changes)))
                && page.position.selection.primary != edit.anchors.selection.primary;
            let has_selection = page.position.selection.primary.is_some();
            if select && !has_selection {
                page.previews = Previews::default();
                page.visible_preview = None;
                page.preview_primary = None;
                page.preview_pending();
            }
            self.set_mode(edit.mode);
            if select && has_selection {
                self.update(ResourceEvent::Select {
                    navigation: ItemNavigation::Jump,
                });
            }
            return;
        }
        let mut anchors = Some(edit.anchors);
        if page.local_filter().is_none() {
            page.pending_filter_anchors = anchors.take();
        }
        if page.position.filter == edit.original {
            self.set_mode(edit.mode);
        } else {
            page.position.mode = edit.mode;
            let compiled = edit.compiled.or_else(|| {
                if page.local_filter().is_some() {
                    let query = edit
                        .original
                        .as_ref()
                        .map_or_else(Query::default, filter_query);
                    page.compile_item_filter(&query).ok()
                } else {
                    None
                }
            });
            self.apply_item_filter(compiled, edit.original);
        }
        if let Some(anchors) = anchors {
            self.restore_item_anchors(anchors);
        }
    }
}
