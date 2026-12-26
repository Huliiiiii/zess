use zess_plugin::{ItemSelection, git_tree::TreeNavigation};

pub(super) use zess_plugin::git_tree::{
    GitTree, ItemPath, LineCountState, TreeFile, TreeFiles, line_stats_cells,
};

use super::{Event, browser};

pub(super) fn navigate(
    tree: &mut GitTree,
    event: Event,
    primary: Option<&str>,
) -> Option<ItemSelection> {
    let event = match event {
        Event::Left => TreeNavigation::Left,
        Event::Right => TreeNavigation::Right,
        Event::Toggle => {
            tree.toggle_directory(primary?);
            return None;
        }
        _ => return None,
    };
    let target = tree.navigate(event, primary)?;
    Some(browser::single(Some(target)))
}
