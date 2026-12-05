use zess_filter::{Case, CompileError, Filter, Query};

use super::PromptEvent;

pub(crate) trait FilterTarget {
    fn filter_case(&self) -> Case;

    /// Saves the current selection and viewport, and returns the applied query.
    fn begin_filter(&mut self) -> Query;

    fn set_filter(&mut self, filter: Filter);

    /// On cancel, reapplies the original filter to current data and restores the saved position.
    fn finish_filter(&mut self, restore: Option<Filter>);
}

pub(crate) struct FilterEdit {
    original: Query,
}

impl FilterEdit {
    pub(crate) fn begin(target: &mut dyn FilterTarget) -> Self {
        Self {
            original: target.begin_filter(),
        }
    }

    pub(crate) fn query(&self) -> &Query {
        &self.original
    }

    pub(crate) fn handle(
        &self,
        target: &mut dyn FilterTarget,
        event: PromptEvent,
        query: Query,
    ) -> Result<(), CompileError> {
        match event {
            PromptEvent::Changed | PromptEvent::Submit => {
                target.set_filter(Filter::compile(&query, target.filter_case())?);
                if matches!(event, PromptEvent::Submit) {
                    target.finish_filter(None);
                }
            }
            PromptEvent::Cancel => {
                target.finish_filter(Some(Filter::compile(&self.original, target.filter_case())?));
            }
        }
        Ok(())
    }
}
