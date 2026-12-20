use zess_filter::{Case, QueryKind};
use zess_git::{TrackedChange, WorktreeEntryStatus};

use super::*;

#[test]
fn sidebar_targets_classify_staged_and_unstaged_entries_including_both_sides() {
    use TrackedChange::{Added, Modified, Unmodified};
    use WorktreeEntryStatus::{Tracked, Untracked};

    let entries = [
        (
            "src/z.txt",
            Tracked {
                index: Modified,
                worktree: Modified,
            },
        ),
        (
            "a.txt",
            Tracked {
                index: Added,
                worktree: Unmodified,
            },
        ),
        ("src/nested/a.txt", Untracked),
        (
            "src/b.txt",
            Tracked {
                index: Unmodified,
                worktree: Modified,
            },
        ),
    ]
    .map(|(path, status)| GitEntry {
        path: path.into(),
        original_path: None,
        status,
        line_stats: None,
    });
    let items = SidebarItems::from_entries(&entries);
    let paths = |targets: Vec<DiffTarget>| {
        targets
            .into_iter()
            .map(|target| target.path)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        paths(items.targets),
        ["src/nested/a.txt", "src/b.txt", "src/z.txt", "a.txt"]
    );
    assert_eq!(
        paths(items.unstaged),
        ["src/nested/a.txt", "src/b.txt", "src/z.txt"]
    );
    assert_eq!(paths(items.staged), ["src/z.txt", "a.txt"]);
}

#[test]
fn a_recreated_path_is_one_file_with_both_comparison_targets() {
    let path = "src/recreated";
    let mut entries = [
        WorktreeEntryStatus::Tracked {
            index: TrackedChange::Deleted,
            worktree: TrackedChange::Unmodified,
        },
        WorktreeEntryStatus::Untracked,
    ]
    .map(|status| GitEntry {
        path: path.into(),
        original_path: None,
        status,
        line_stats: None,
    });
    let target = DiffTarget {
        path: path.into(),
        original_path: None,
    };
    let filter = PathFilter::compile(
        &Query {
            kind: QueryKind::Plain,
            text: "D? src/recreated".into(),
        },
        Case::Sensitive,
    )
    .unwrap();
    for mode in [ViewMode::Flat, ViewMode::Tree] {
        let items = SidebarItems::from_entries(&entries);
        for targets in [items.targets, items.staged, items.unstaged] {
            assert_eq!(targets.as_slice(), std::slice::from_ref(&target));
        }
        let mut tree = GitTree::default();
        tree.update(
            TreeFiles::Changes(&entries),
            mode,
            1,
            &filter,
            LineCountState::Ready,
        );
        let rows = tree.rows();
        let mut files = rows.iter().filter(|row| row.id == "file:src/recreated");
        let file = files.next().unwrap();
        assert!(files.next().is_none());
        assert_eq!(file.prefix[0].text, "D");
        assert_eq!(file.prefix[1].text, "?");
        for side in [DiffSide::Staged, DiffSide::Unstaged] {
            let targets = tree.file_targets(&file.id, Some(side));
            assert_eq!(targets.as_slice(), std::slice::from_ref(&target));
        }
        entries.reverse();
    }
}

#[test]
fn filtering_scoped_git_renames_matches_the_old_name_only_inside_the_destination_scope() {
    let entries = [
        ("src/new.rs", "old/original.rs"),
        ("src2/new.rs", "old/original.rs"),
        ("outside/new.rs", "src/original.rs"),
    ]
    .map(|(path, original_path)| GitEntry {
        path: path.into(),
        original_path: Some(original_path.into()),
        status: WorktreeEntryStatus::Tracked {
            index: TrackedChange::Renamed,
            worktree: TrackedChange::Modified,
        },
        line_stats: None,
    });
    let query = Query {
        kind: QueryKind::Plain,
        text: "./src original.rs".into(),
    };
    let filter = PathFilter::compile(&query, Case::Sensitive).unwrap();
    let mut tree = GitTree::default();
    tree.update(
        TreeFiles::Sidebar(&entries),
        ViewMode::Tree,
        1,
        &filter,
        LineCountState::Ready,
    );

    let rows = tree.rows();
    let [directory, renamed] = rows.as_slice() else {
        panic!("only the matching destination inside ./src should be shown");
    };
    assert_eq!(directory.id, "directory:src");
    assert_eq!(renamed.id, "file:src/new.rs");
    assert_eq!(renamed.text, "old/original.rs → new.rs");
    assert_eq!(renamed.matches.as_slice(), std::slice::from_ref(&(4..15)));
    assert_eq!(SidebarItems::from_entries(&entries).targets.len(), 3);
}

#[test]
fn switching_git_view_projects_the_same_rename_filter_onto_the_visible_path() {
    let entries = [GitEntry {
        path: "src/école.rs".into(),
        original_path: Some("old/école.rs".into()),
        status: WorktreeEntryStatus::Tracked {
            index: TrackedChange::Renamed,
            worktree: TrackedChange::Modified,
        },
        line_stats: None,
    }];
    let filter = PathFilter::compile(
        &Query {
            kind: QueryKind::Regex,
            text: "^RM old/école\\.rs → src/école\\.rs$".into(),
        },
        Case::Sensitive,
    )
    .unwrap();
    let mut tree = GitTree::default();
    for (view, path) in [
        (ViewMode::Tree, "école.rs"),
        (ViewMode::Flat, "src/école.rs"),
    ] {
        tree.update(
            TreeFiles::Sidebar(&entries),
            view,
            1,
            &filter,
            LineCountState::Ready,
        );
        let rows = tree.rows();
        let row = rows.last().unwrap();
        assert_eq!(row.id, "file:src/école.rs");
        assert_eq!(row.text, format!("old/école.rs → {path}"));
        assert_eq!(
            row.matches
                .iter()
                .map(|range| &row.text[range.clone()])
                .collect::<Vec<_>>(),
            ["old/école.rs → ", path],
        );
        assert_eq!(row.prefix[0].style, zess_ui::MATCH_STYLE);
        assert_eq!(row.prefix[1].style, zess_ui::MATCH_STYLE);
    }
}

#[test]
fn changing_the_git_line_count_phase_updates_cells_and_preserves_collapsed_directories() {
    let entries = ["src/nested.rs", "root.rs"].map(|path| GitEntry {
        path: path.into(),
        original_path: None,
        status: WorktreeEntryStatus::Untracked,
        line_stats: None,
    });
    let mut tree = GitTree::default();
    let filter = PathFilter::default();
    tree.update(
        TreeFiles::Changes(&entries),
        ViewMode::Tree,
        1,
        &filter,
        LineCountState::Loading,
    );
    tree.navigate(TreeNavigation::Left, Some("directory:src"));
    let rows = tree.rows();
    assert_eq!(rows[1].cells[0].spans[0].text, "  ");
    let revision = tree.rows_revision();

    tree.update(
        TreeFiles::Changes(&entries),
        ViewMode::Tree,
        1,
        &filter,
        LineCountState::Failed,
    );
    let rows = tree.rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, "directory:src");
    assert_eq!(rows[1].id, "file:root.rs");
    assert_eq!(rows[1].cells[0].spans[0].text, "count failed");
    assert_ne!(tree.rows_revision(), revision);
}

#[test]
fn worktree_snapshots_keep_git_entries_in_porcelain_wire_format() {
    use zess_git::{GitLineCountPhase, GitWorktreeSnapshot, MergeConflict};

    let wire = serde_json::json!({
        "worktree": "/repo",
        "workspace": "/repo/subdir",
        "scan": 7,
        "line_counts": "complete",
        "path_warning": null,
        "entries": [
            {
                "path": "new.rs",
                "original_path": "old.rs",
                "index": "R",
                "worktree": "M",
                "untracked": false,
                "line_stats": { "additions": 2, "deletions": 1 },
            },
            {
                "path": "conflict.rs",
                "original_path": null,
                "index": "U",
                "worktree": "U",
                "untracked": false,
                "line_stats": null,
            },
        ],
    });

    let snapshot: GitWorktreeSnapshot = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(snapshot.workspace, std::path::Path::new("/repo/subdir"));
    assert_eq!(snapshot.scan.get(), 7);
    assert_eq!(snapshot.line_counts, GitLineCountPhase::Complete);
    assert_eq!(
        snapshot.entries[0].status,
        WorktreeEntryStatus::Tracked {
            index: TrackedChange::Renamed,
            worktree: TrackedChange::Modified,
        },
    );
    assert_eq!(
        snapshot.entries[1].status,
        WorktreeEntryStatus::Unmerged(MergeConflict::BothModified),
    );
    assert_eq!(serde_json::to_value(snapshot).unwrap(), wire);
}
