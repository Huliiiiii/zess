use zess_plugin::{ItemSelection, git_tree::TreeNavigation};

pub(super) use zess_plugin::git_tree::{
    GitTree, ItemPath, LineCountState, TreeFile, TreeFiles, line_stats_cells,
};

use super::{
    Context, DisplayRow, Event, PluginInput, PluginOutput, Result, Services, SnapshotPresentation,
    SourceEdit, browser,
};
use crate::builtin::file_actions::{Source, Target, TargetKind, Yanks};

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

pub(super) fn first_file(rows: &[DisplayRow], selection: &ItemSelection) -> Option<ItemSelection> {
    if selection
        .primary
        .as_ref()
        .is_none_or(|id| !rows.iter().any(|row| &row.id == id))
        && let Some(file) = rows
            .iter()
            .find(|row| matches!(ItemPath::parse(&row.id), Some(ItemPath::File(_))))
    {
        Some(browser::single(Some(file.id.clone())))
    } else {
        None
    }
}

pub(super) fn edit<'a>(
    tree: &'a GitTree,
    event: Event,
    command_primary: Option<&str>,
) -> Option<SourceEdit<'a>> {
    if matches!(event, Event::Edit | Event::EditLayer) {
        command_primary
            .and_then(|id| tree.item_path(id))
            .and_then(|item| match item {
                ItemPath::File(path) => Some(SourceEdit {
                    path,
                    presentation: if event == Event::EditLayer {
                        SnapshotPresentation::Fullscreen
                    } else {
                        SnapshotPresentation::Editor
                    },
                }),
                ItemPath::Directory(_) => None,
            })
    } else {
        None
    }
}

pub(super) fn queue_yank(
    tree: &GitTree,
    source: impl Fn() -> Source,
    yanks: &mut Yanks,
    event: Event,
    input: &PluginInput,
    services: &Services,
    output: &mut PluginOutput,
) -> Result<()> {
    if !matches!(
        event,
        Event::YankPath
            | Event::YankAbsolutePath
            | Event::YankName
            | Event::YankContent
            | Event::YankDiff
    ) {
        return Ok(());
    }
    let targets = input
        .selection
        .selected
        .iter()
        .map(|id| {
            let item = tree
                .item_path(id)
                .with_context(|| format!("Selected path is unavailable: {id}"))?;
            let (path, kind) = match item {
                ItemPath::Directory(path) => (path, TargetKind::Directory),
                ItemPath::File(path) => (
                    path,
                    TargetKind::File {
                        source: source(),
                        original_path: tree.original_path(id).map(str::to_owned),
                    },
                ),
            };
            Ok(Target {
                path: path.into(),
                name: std::path::Path::new(path)
                    .file_name()
                    .context("Selected path has no file name")?
                    .to_string_lossy()
                    .into_owned(),
                kind,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    yanks.queue(services, event, input, targets, output)?;
    Ok(())
}
