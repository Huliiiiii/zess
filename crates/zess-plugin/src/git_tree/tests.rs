use zess_filter::{Case, QueryKind};
use zess_git::{CommitFileStatus, TrackedChange, WorktreeEntryStatus};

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
    assert_eq!(paths(items.staged_worktree), ["a.txt"]);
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
    let check = |entries: &[GitEntry]| {
        let items = SidebarItems::from_entries(entries);
        assert!(items.staged_worktree.is_empty());
        for targets in [items.targets, items.staged, items.unstaged] {
            assert_eq!(targets.as_slice(), std::slice::from_ref(&target));
        }
        let mut tree = GitTree::default();
        tree.update(TreeFiles::Sidebar(entries), 1, &filter);
        let rows = tree.rows();
        let mut files = rows.iter().filter(|row| row.id == "file:src/recreated");
        let file = files.next().unwrap();
        assert!(files.next().is_none());
        assert_eq!(file.prefix[0].text, "D");
        assert_eq!(file.prefix[1].text, "?");
    };
    assert!(
        SidebarItems::from_entries(&entries[..1])
            .staged_worktree
            .is_empty()
    );
    check(&entries);
    entries.reverse();
    check(&entries);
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
    tree.update(TreeFiles::Sidebar(&entries), 1, &filter);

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
fn rename_filter_highlights_the_source_path_and_destination_name() {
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
    tree.update(TreeFiles::Sidebar(&entries), 1, &filter);
    let rows = tree.rows();
    let row = rows.last().unwrap();
    assert_eq!(row.id, "file:src/école.rs");
    assert_eq!(row.text, "old/école.rs → école.rs");
    assert_eq!(
        row.matches
            .iter()
            .map(|range| &row.text[range.clone()])
            .collect::<Vec<_>>(),
        ["old/école.rs → ", "école.rs"],
    );
    assert_eq!(row.prefix[0].style, zess_ui::MATCH_STYLE);
    assert_eq!(row.prefix[1].style, zess_ui::MATCH_STYLE);
}

#[test]
fn commit_tree_filters_and_highlights_the_status_letter_without_the_score() {
    for (status, code) in [
        (CommitFileStatus::Renamed { similarity: 100 }, "R"),
        (CommitFileStatus::Copied { similarity: 82 }, "C"),
    ] {
        let files = [CommitFile {
            path: "new".into(),
            original_path: Some("old".into()),
            status,
            additions: Some(0),
            deletions: Some(0),
        }];
        let filter = PathFilter::compile(
            &Query {
                kind: QueryKind::Plain,
                text: format!("{code} old"),
            },
            Case::Sensitive,
        )
        .unwrap();
        let mut tree = GitTree::default();
        tree.update(TreeFiles::Commit(&files, LineCountState::Ready), 1, &filter);
        let rows = tree.rows();
        let [row] = rows.as_slice() else {
            panic!("the status letter and source name should match the file");
        };
        assert_eq!(row.prefix[0].text, code);
        assert_eq!(row.prefix[0].style, zess_ui::MATCH_STYLE);
        assert_eq!(row.matches.as_slice(), std::slice::from_ref(&(0..3)));
    }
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
