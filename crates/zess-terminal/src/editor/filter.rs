use anyhow::Result;
use zess_filter::Query;

pub(crate) enum FilterExit {
    Accept,
    Cancel,
}

pub(crate) trait FilterTarget {
    /// Saves the current selection and viewport, and returns the applied query.
    fn begin_filter(&mut self) -> Query;

    fn set_filter(&mut self, query: &Query) -> Result<()>;

    /// On cancel, reapplies the original filter to current data and restores the saved position.
    fn finish_filter(&mut self, exit: FilterExit);
}
