use serde::{Deserialize, Serialize};
use zess_plugin::ItemSelection;

use crate::resource::{PageFilter, PageId, PageSource, PageSplit};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PreviewPosition {
    pub slot: String,
    pub scroll: usize,
    pub horizontal_scroll: usize,
    pub focused: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PagePosition<M = String> {
    pub page_id: PageId,
    pub clone_from: Option<PageSplit>,
    pub source: PageSource,
    pub source_buffer: Option<u64>,
    pub selection: ItemSelection,
    pub scroll: usize,
    pub horizontal_scroll: usize,
    pub mode: M,
    pub filter: Option<PageFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_expanded: Option<BTreeSet<String>>,
    pub preview: Option<PreviewPosition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inactive_tabs: Vec<PageTabPosition>,
}

impl<M> PagePosition<M> {
    pub fn model_id(&self) -> PageId {
        self.clone_from.map_or(self.page_id, |origin| origin.model)
    }

    pub fn map_mode<N>(self, map: impl FnOnce(M) -> N) -> PagePosition<N> {
        PagePosition {
            page_id: self.page_id,
            clone_from: self.clone_from,
            source: self.source,
            source_buffer: self.source_buffer,
            selection: self.selection,
            scroll: self.scroll,
            horizontal_scroll: self.horizontal_scroll,
            mode: map(self.mode),
            filter: self.filter,
            files_expanded: self.files_expanded,
            preview: self.preview,
            inactive_tabs: self.inactive_tabs,
        }
    }
}

impl PagePosition {
    pub fn positions(&self) -> impl Iterator<Item = &Self> {
        let mut pending = Vec::new();
        std::iter::successors(Some(self), move |page| {
            pending.extend(
                page.inactive_tabs
                    .iter()
                    .rev()
                    .flat_map(|tab| tab.stack.iter().rev()),
            );
            pending.pop()
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageTabPosition {
    pub parent: Option<PageId>,
    pub group: String,
    pub tab: String,
    pub stack: Vec<PagePosition>,
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageWorkspace {
    pub stack: Vec<PagePosition>,
    pub cached: Vec<PagePosition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inactive_tabs: Vec<PageTabPosition>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub modified_models: BTreeSet<PageId>,
    pub suspended: bool,
}

impl PageWorkspace {
    pub fn set_modified_models(&mut self, models: &std::collections::HashSet<PageId>) {
        self.modified_models = self
            .positions()
            .map(PagePosition::model_id)
            .filter(|id| models.contains(id))
            .collect();
    }

    pub fn positions(&self) -> impl Iterator<Item = &PagePosition> {
        self.stack
            .iter()
            .chain(&self.cached)
            .chain(self.inactive_tabs.iter().flat_map(|tab| &tab.stack))
            .flat_map(PagePosition::positions)
    }
}
use std::collections::BTreeSet;
