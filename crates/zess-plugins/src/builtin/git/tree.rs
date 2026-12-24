use anyhow::{Result, bail};
use serde_json::Value;
use zess_plugin::{ItemSelection, git_tree::TreeNavigation};

pub(super) use zess_plugin::git_tree::{
    GitTree, ItemPath, LineCountState, TreeFile, TreeFiles, ViewMode, line_stats_cells,
};

use super::{Event, Page, browser};

pub(super) fn parse_view_mode(page: Page, options: &Value) -> Result<ViewMode> {
    match options.get("file-layout") {
        None if page == Page::Sidebar => Ok(ViewMode::Flat),
        None => Ok(ViewMode::Tree),
        Some(value) => match value.as_str() {
            Some("tree") => Ok(ViewMode::Tree),
            Some("flat") => Ok(ViewMode::Flat),
            _ => bail!("file-layout must be \"tree\" or \"flat\""),
        },
    }
}

pub(super) fn navigate(
    tree: &mut GitTree,
    event: Event,
    primary: Option<&str>,
) -> Option<ItemSelection> {
    let event = match event {
        Event::Left => TreeNavigation::Left,
        Event::Right => TreeNavigation::Right,
        _ => return None,
    };
    let target = tree.navigate(event, primary)?;
    Some(browser::single(Some(target)))
}
