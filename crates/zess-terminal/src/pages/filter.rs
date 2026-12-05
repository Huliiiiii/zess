use zess_filter::{Case, Filter, Query, QueryKind};
use zess_plugin::BindingCatalog;
use zess_protocol::workspace_view::pages::PreviewPosition;

use crate::editor::filter::FilterTarget;

use super::*;

pub(crate) struct ItemAnchors {
    selection: ItemSelection,
    primary_row: Option<usize>,
    top: Option<(String, usize)>,
    scroll: usize,
}

pub(super) struct PageFilterEdit {
    original: Option<PageFilter>,
    mode: ModeId,
    preview: Option<PreviewPosition>,
    anchors: ItemAnchors,
}

fn filter_query(filter: &PageFilter) -> Query {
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
    fn item_anchors(&self) -> ItemAnchors {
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
        if let Some(primary) = &anchors.selection.primary
            && !rows.iter().any(|row| &row.id == primary)
            && let Some(previous_row) = anchors.primary_row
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
    ) -> Option<(PageId, u64)> {
        let page = self.stack.last()?;
        let subscription = page.subscription_id()?;
        let filterable = page.project_symbols.is_some()
            || catalog
                .is_some_and(|catalog| catalog.supports_item_filter(&page.position.source.kind));
        (filterable && page.previews.scope().is_none())
            .then_some((page.position.page_id, subscription))
    }

    pub(crate) fn filter(&mut self, filter: Option<PageFilter>) {
        let query = filter.as_ref().map_or_else(Query::default, filter_query);
        match Filter::compile(&query, self.filter_case()) {
            Ok(filter) => self.set_filter(filter),
            Err(error) => self.effects.push(HostRequest::Error {
                error: zess_error::ErrorReport::from_error(&error),
            }),
        }
    }

    pub(crate) fn abort_filter(&mut self) {
        let Some(edit) = self.stack.last().and_then(|page| page.filter_edit.as_ref()) else {
            return;
        };
        let query = edit
            .original
            .as_ref()
            .map_or_else(Query::default, filter_query);
        let original = Filter::compile(&query, self.filter_case())
            .expect("the original item filter was accepted before editing");
        self.finish_filter(Some(original));
    }

    fn apply_item_filter(&mut self, filter: Filter, position: Option<PageFilter>) {
        let page = self
            .stack
            .last_mut()
            .expect("applying an item filter requires an open list");
        page.position.filter = position;
        if let Some(project) = &mut page.project_symbols {
            project.set_filter(filter);
            self.publish_project_symbol_rows();
        } else {
            self.update(ResourceEvent::FilterChanged);
        }
    }
}

impl FilterTarget for Pages {
    fn filter_case(&self) -> Case {
        if self
            .stack
            .last()
            .is_some_and(|page| page.project_symbols.is_some())
        {
            Case::Insensitive
        } else {
            Case::Sensitive
        }
    }

    fn begin_filter(&mut self) -> Query {
        let page = self
            .stack
            .last_mut()
            .expect("starting an item filter requires an open list");
        let original = page.position.filter.clone();
        let query = original.as_ref().map_or_else(Query::default, filter_query);
        page.filter_edit = Some(PageFilterEdit {
            original,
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

    fn set_filter(&mut self, filter: Filter) {
        let Some(page) = self.stack.last_mut() else {
            return;
        };
        let query = filter.query();
        let position = (!filter.is_empty()).then(|| PageFilter {
            kind: match query.kind {
                QueryKind::Plain => FilterKind::Plain,
                QueryKind::Glob => FilterKind::Glob,
                QueryKind::Regex => FilterKind::Regex,
            },
            text: query.text.clone(),
        });
        if page.position.filter == position {
            return;
        }
        page.pending_filter_anchors = None;
        self.apply_item_filter(filter, position);
    }

    fn finish_filter(&mut self, restore: Option<Filter>) {
        let Some(page) = self.stack.last_mut() else {
            return;
        };
        let Some(edit) = page.filter_edit.take() else {
            return;
        };
        let Some(original) = restore else {
            self.set_mode(edit.mode);
            return;
        };
        let mut anchors = Some(edit.anchors);
        if page.project_symbols.is_none() {
            page.pending_filter_anchors = anchors.take();
        }
        if page.position.filter == edit.original {
            self.set_mode(edit.mode);
        } else {
            page.position.mode = edit.mode;
            self.apply_item_filter(original, edit.original);
        }
        if let Some(anchors) = anchors {
            self.restore_item_anchors(anchors);
        }
    }
}
