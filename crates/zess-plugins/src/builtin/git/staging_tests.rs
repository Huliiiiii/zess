use super::*;
use zess_git::{
    CommitFileStatus, MergeConflict,
    TrackedChange::{self, Added, Deleted, Modified, Unmodified},
    WorktreeEntryStatus::{self, Unmerged, Untracked},
};

fn tracked(index: TrackedChange, worktree: TrackedChange) -> WorktreeEntryStatus {
    WorktreeEntryStatus::Tracked { index, worktree }
}

#[test]
fn sidebar_displays_index_and_worktree_statuses_in_one_row_per_file() {
    let entries = [
        ("both.txt", tracked(Added, Modified)),
        ("gone.txt", tracked(Unmodified, Deleted)),
        ("new.txt", Untracked),
        ("staged.txt", tracked(Modified, Unmodified)),
        ("conflict.txt", Unmerged(MergeConflict::BothModified)),
    ]
    .map(|(path, status)| GitEntry {
        path: path.into(),
        original_path: None,
        status,
        line_stats: None,
    });
    let mut tree = GitTree::default();
    tree.update(TreeFiles::Sidebar(&entries), 1, &PathFilter::default());
    let rows = tree.rows();
    let files = rows
        .iter()
        .map(|row| {
            (
                row.id.as_str(),
                row.prefix[0].text.as_str(),
                row.prefix[1].text.as_str(),
                row.style.as_str(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        files,
        [
            ("file:both.txt", "A", "M", "git.added"),
            ("file:conflict.txt", "U", "U", "error"),
            ("file:gone.txt", " ", "D", "git.deleted"),
            ("file:new.txt", " ", "?", "git.added"),
            ("file:staged.txt", "M", " ", "modified"),
        ]
    );
}

#[test]
fn sidebar_orders_files_naturally_with_directories_first() {
    let mut tree = GitTree::default();
    let modified = tracked(Unmodified, Modified);
    let files = [
        ("SRC2/FILE10", modified),
        ("Readme", modified),
        (".env10", modified),
        ("SRC2/File2", Untracked),
        ("src10/file1", modified),
        ("SRC2/file02", modified),
        (".env2", Untracked),
        ("SRC2/case2", modified),
        ("SRC2/Case2", modified),
    ]
    .into_iter()
    .map(|(path, status)| GitEntry {
        path: path.into(),
        original_path: None,
        status,
        line_stats: None,
    })
    .collect::<Vec<_>>();
    tree.update(TreeFiles::Sidebar(&files), 1, &PathFilter::default());
    assert_eq!(
        tree.rows()
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        [
            "directory:SRC2",
            "file:SRC2/Case2",
            "file:SRC2/case2",
            "file:SRC2/File2",
            "file:SRC2/file02",
            "file:SRC2/FILE10",
            "directory:src10",
            "file:src10/file1",
            "file:.env2",
            "file:.env10",
            "file:Readme",
        ]
    );
    assert_eq!(
        tree.sidebar_file_near("SRC2/file9").as_deref(),
        Some("file:SRC2/FILE10")
    );
}

#[test]
fn the_sidebar_reveals_selected_files_in_collapsed_directories() {
    let services = std::rc::Rc::new(std::cell::RefCell::new(
        zess_services::NativeServices::new(&std::env::current_dir().unwrap()).unwrap(),
    ));
    let mut git = GitSidebar::new(services);
    git.models.insert(
        1,
        SidebarModel {
            list: GitList {
                result: LoadResult::Ready,
                ..GitList::default()
            },
            worktree: Some(super::scheduling_tests::worktree_snapshot(
                [
                    ("src/z.txt", tracked(Modified, Modified)),
                    ("a.txt", tracked(Added, Unmodified)),
                    ("src/nested/a.txt", Untracked),
                    ("src/b.txt", tracked(Unmodified, Modified)),
                ]
                .map(|(path, status)| GitEntry {
                    path: path.into(),
                    original_path: None,
                    status,
                    line_stats: None,
                })
                .into(),
            )),
            ..Default::default()
        },
    );
    let mut input = super::scheduling_tests::input();
    input.event = "render".into();
    input.selection = browser::single(Some("file:src/z.txt".into()));
    let tree = git.update(&input, &mut crate::TestHost).unwrap();
    let Some(GitWorktreeUpdate::Snapshot(worktree)) = tree.git_worktree else {
        panic!("the first status publication should contain the complete inventory");
    };
    assert_eq!(worktree.entries.len(), 4);
    for name in ["src/z.txt", "a.txt", "src/nested/a.txt", "src/b.txt"] {
        assert!(worktree.entries.iter().any(|entry| entry.path == name));
    }
    assert_eq!(tree.selection.unwrap().primary, input.selection.primary);
    let tree = tree.display.unwrap();
    assert!(tree.tabs.is_empty());
    assert_eq!(
        tree.rows
            .iter()
            .map(|row| (row.text.as_str(), row.depth))
            .collect::<Vec<_>>(),
        [
            ("▾ src", 0),
            ("▾ nested", 1),
            ("a.txt", 2),
            ("b.txt", 1),
            ("z.txt", 1),
            ("a.txt", 0)
        ]
    );

    input.event = "left".into();
    input.selection = git
        .update(&input, &mut crate::TestHost)
        .unwrap()
        .selection
        .unwrap();
    assert_eq!(input.selection.primary.as_deref(), Some("directory:src"));
    let collapsed = git.update(&input, &mut crate::TestHost).unwrap();
    assert!(collapsed.git_worktree.is_none());
    let collapsed = collapsed.display.unwrap();
    assert_eq!(collapsed.rows[0].text, "▸ src");
    assert_eq!(collapsed.rows.len(), 2);
    input.event = "select".into();
    input.selection = browser::single(Some("file:src/nested/a.txt".into()));
    let revealed = git.update(&input, &mut crate::TestHost).unwrap();
    assert_eq!(revealed.selection.unwrap().primary, input.selection.primary);
    assert!(
        revealed
            .display
            .unwrap()
            .rows
            .iter()
            .any(|row| row.id == "file:src/nested/a.txt")
    );
}

#[test]
fn directory_targets_follow_the_filtered_tree_beyond_collapsed_children() {
    let mut tree = GitTree::default();
    let files = [
        ("dir/nested/keep.txt", CommitFileStatus::Added, None),
        (
            "dir/keep.txt",
            CommitFileStatus::Renamed { similarity: 100 },
            Some("dir/old\tname\n.txt"),
        ),
        ("dir/skip.txt", CommitFileStatus::Added, None),
    ]
    .map(|(path, status, original)| CommitFile {
        path: path.into(),
        original_path: original.map(str::to_owned),
        status,
        additions: None,
        deletions: None,
    });
    tree.update(
        TreeFiles::Commit(&files, LineCountState::Ready),
        1,
        &PathFilter::compile(
            &zess_filter::Query {
                kind: zess_filter::QueryKind::Plain,
                text: "keep".into(),
            },
            Case::Sensitive,
        )
        .unwrap(),
    );
    tree.navigate(
        zess_plugin::git_tree::TreeNavigation::Left,
        Some("directory:dir/nested"),
    );
    let targets = tree.file_targets("directory:dir");
    assert_eq!(
        targets
            .iter()
            .map(|target| target.path.as_str())
            .collect::<Vec<_>>(),
        ["dir/nested/keep.txt", "dir/keep.txt"]
    );
    assert_eq!(
        targets[1].original_path.as_deref(),
        Some("dir/old\tname\n.txt")
    );
}
