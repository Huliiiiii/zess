use anyhow::{Result, ensure};
use zess_protocol::{
    DocumentRanges, SessionSnapshot,
    resource::{ReferenceLocation, ResultCursor, ResultLocations},
    workspace_view::ReferencePages,
};

use super::{JumpSource, PaneSurface, Workbench, workspace_search::SearchSource};
use crate::pages::ResultRequest;

const STALE_REFERENCES: &str = "A document changed. Find references again before changing pages.";

#[derive(Default)]
pub(super) struct ResultLoading {
    search: Option<(ResultRequest, SearchSource)>,
    references: Option<(ResultRequest, ReferenceTarget, ReferencePages)>,
}

impl ResultLoading {
    pub(super) fn cancel_references(&mut self) {
        self.references = None;
    }
}

enum ReferenceTarget {
    Open {
        source: JumpSource,
        buffer_id: u64,
        version: u64,
    },
    Replace {
        layer: u64,
    },
}

impl Workbench {
    pub(super) fn resolve_search(
        &mut self,
        source: SearchSource,
        pattern: String,
        start: Option<zess_plugin::SearchCursor>,
    ) -> Result<()> {
        ensure!(!pattern.is_empty(), "Workspace search requires a pattern");
        let request = self
            .pages
            .resolve_results(ResultLocations::Search { pattern, start });
        self.result_loading.search = Some((request, source));
        Ok(())
    }

    pub(super) fn cancel_search_resolution(&mut self) {
        self.result_loading.search = None;
    }

    pub(crate) fn cancel_stale_search_resolution(&mut self) {
        if let Some((_, source)) = &self.result_loading.search
            && !source.is_current(self)
        {
            self.cancel_search_resolution();
        }
    }

    pub(crate) fn resolve_references(
        &mut self,
        source: JumpSource,
        buffer_id: u64,
        version: u64,
        locations: Vec<ReferenceLocation>,
        state: &SessionSnapshot,
    ) -> Result<bool> {
        if !self.language_jump_source_is_current(&source, buffer_id, version, state) {
            return Ok(false);
        }
        let pages = ReferencePages {
            locations,
            versions: [(buffer_id, version)].into(),
            previous: Vec::new(),
            start: 0,
            next: None,
        };
        self.load_references(
            ReferenceTarget::Open {
                source,
                buffer_id,
                version,
            },
            pages,
        )?;
        Ok(true)
    }

    pub(super) fn reference_page(&mut self, forward: bool) -> Result<bool> {
        let PaneSurface::Excerpts(layer) = self.active_surface() else {
            return Ok(false);
        };
        let Some(pages) = self.reference_pages(layer) else {
            return Ok(false);
        };
        let start = if forward {
            pages.next
        } else {
            pages.previous.last().copied()
        };
        if let Some(start) = start {
            self.check_reference_versions(pages)?;
            let mut pages = pages.clone();
            if forward {
                pages.previous.push(pages.start);
            } else {
                pages.previous.pop();
            }
            pages.start = start;
            self.load_references(ReferenceTarget::Replace { layer }, pages)?;
        }
        Ok(true)
    }

    fn check_reference_versions(&self, pages: &ReferencePages) -> Result<()> {
        for (&buffer, &version) in &pages.versions {
            if self.documents.contains(buffer) {
                ensure!(
                    self.documents.synchronized_version(buffer) == Some(version),
                    STALE_REFERENCES
                );
            }
        }
        Ok(())
    }

    fn load_references(
        &mut self,
        target: ReferenceTarget,
        mut pages: ReferencePages,
    ) -> Result<()> {
        ensure!(
            pages.start < pages.locations.len(),
            "Invalid reference page"
        );
        let end = (pages.start + zess_plugin::RESULT_PAGE_RANGES).min(pages.locations.len());
        pages.next = (end < pages.locations.len()).then_some(end);
        let locations = pages.locations[pages.start..end].to_vec();
        let request = self
            .pages
            .resolve_results(ResultLocations::References(locations));
        self.result_loading.references = Some((request, target, pages));
        Ok(())
    }

    pub(super) fn results_resolved(
        &mut self,
        request_id: u64,
        outcome: Result<Vec<DocumentRanges>, String>,
        next: Option<ResultCursor>,
        state: &SessionSnapshot,
    ) -> Result<()> {
        if let Some((_request, source)) = self
            .result_loading
            .search
            .take_if(|(request, _)| request.id == request_id)
        {
            if !source.is_current(self) {
                return Ok(());
            }
            let documents = outcome.map_err(anyhow::Error::msg)?;
            let Some(ResultCursor::Search { next, matches }) = next else {
                anyhow::bail!("Expected a search cursor");
            };
            return self.search_resolved(source, documents, next, matches);
        }

        let Some((_request, target, mut pages)) = self
            .result_loading
            .references
            .take_if(|(request, ..)| request.id == request_id)
        else {
            return Ok(());
        };
        match &target {
            ReferenceTarget::Open {
                source,
                buffer_id,
                version,
            } if !self.language_jump_source_is_current(source, *buffer_id, *version, state) => {
                return Ok(());
            }
            ReferenceTarget::Replace { layer } if !matches!(self.active_surface(), PaneSurface::Excerpts(id) if id == *layer) =>
            {
                return Ok(());
            }
            _ => {}
        }
        let documents = outcome.map_err(anyhow::Error::msg)?;
        for document in &documents {
            let original = pages
                .versions
                .entry(document.buffer_id)
                .or_insert(document.version);
            ensure!(*original == document.version, STALE_REFERENCES);
        }
        self.check_reference_versions(&pages)?;
        match next {
            Some(ResultCursor::References(offset)) => {
                ensure!(
                    offset > 0 && offset < pages.locations.len() - pages.start,
                    "Invalid next reference page"
                );
                pages.next = Some(pages.start + offset);
            }
            Some(ResultCursor::Search { .. }) => anyhow::bail!("Expected a reference cursor"),
            None => {}
        }
        match target {
            ReferenceTarget::Open { source, .. } => {
                self.open_references(source.navigation, pages, documents)
            }
            ReferenceTarget::Replace { layer } => self.replace_references(layer, pages, documents),
        }
    }
}
