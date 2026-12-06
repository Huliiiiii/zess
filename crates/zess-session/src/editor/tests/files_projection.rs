use zess_filter::{Case, Query};
use zess_plugin::PathFilter;
use zess_plugin::{
    FileEdit, PluginInput, PluginOutput, WorkspaceFileTree, workspace_file_row,
    write_workspace_file_row,
};
use zess_ui::DisplayRow;

// Direct Session tests have no terminal to consume the Files publication.
pub(in crate::editor) fn project_workspace_files(
    mut output: PluginOutput,
    input: &PluginInput,
    previous_query: &Query,
    previous_rows: &[DisplayRow],
) -> (PluginOutput, bool) {
    let Some(files) = &output.workspace_files else {
        return (output, false);
    };
    let display = output.display.as_mut().unwrap();
    let query = input
        .query
        .as_ref()
        .filter(|_| input.event == "filter_changed")
        .unwrap_or(previous_query);
    let filter = PathFilter::compile(query, Case::Sensitive)
        .expect("the Files plugin validated the displayed query");
    append_directory(files, &filter, "", 0, &mut display.rows);
    for (path, edit) in &files.pending {
        if let FileEdit::Create { directory } = edit
            && filter.is_match(path)
        {
            let mut row = DisplayRow {
                id: path.clone(),
                ..DisplayRow::default()
            };
            write_workspace_file_row(
                &mut row,
                path,
                *directory,
                false,
                &filter.match_ranges(path),
                Some(edit),
            );
            display.rows.push(row);
        }
    }

    let primary = output
        .selection
        .as_ref()
        .unwrap_or_else(|| input.view_selection())
        .primary
        .as_ref();
    let selected_item_loading = primary.is_some_and(|path| {
        previous_rows.iter().any(|row| &row.id == path)
            && !display.rows.iter().any(|row| &row.id == path)
    });
    if display.loading && (display.rows.is_empty() || selected_item_loading) {
        display.rows.clear();
        display.rows.extend_from_slice(previous_rows);
        return (output, false);
    }
    let selection = output
        .selection
        .get_or_insert_with(|| input.view_selection().clone());
    let previous = selection.primary.clone();
    selection.reconcile(&display.rows);
    let changed = input.mode != zess_plugin::ModeId::FILTER
        && selection.primary.is_some()
        && selection.primary != previous;
    (output, changed)
}

fn append_directory(
    files: &WorkspaceFileTree,
    filter: &PathFilter,
    path: &str,
    depth: usize,
    rows: &mut Vec<DisplayRow>,
) {
    let Some(entries) = files.entries.get(path) else {
        return;
    };
    for entry in entries {
        let reveals_scope = entry.directory && filter.contains_scope(&entry.path);
        let expanded = entry.directory && (reveals_scope || files.expanded.contains(&entry.path));
        if reveals_scope || filter.is_match(&entry.path) {
            let edit = files
                .pending
                .iter()
                .find_map(|(path, edit)| (path == &entry.path).then_some(edit));
            let badge = files
                .badges
                .as_ref()
                .and_then(|badges| badges.get(&entry.path, entry.directory));
            rows.push(workspace_file_row(
                entry, depth, expanded, filter, edit, badge,
            ));
        }
        if expanded && (reveals_scope || filter.is_in_scope(&entry.path)) {
            append_directory(files, filter, &entry.path, depth + 1, rows);
        }
    }
}
