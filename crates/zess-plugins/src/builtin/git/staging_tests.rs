use super::*;

#[test]
fn sidebar_colors_each_file_by_its_status_in_that_section() {
    let entries = [
        ("both.txt", "A", "M"),
        ("gone.txt", " ", "D"),
        ("new.txt", "?", "?"),
        ("conflict.txt", "U", "U"),
    ]
    .map(|(path, index, worktree)| GitEntry {
        path: path.into(),
        original_path: None,
        index: index.into(),
        worktree: worktree.into(),
        untracked: index == "?",
        line_stats: None,
    });
    let scoped = [
        (
            DiffSide::Staged,
            &[
                ("staged:both.txt", "git.added"),
                ("staged:conflict.txt", "error"),
            ][..],
        ),
        (
            DiffSide::Unstaged,
            &[
                ("unstaged:both.txt", "modified"),
                ("unstaged:conflict.txt", "error"),
                ("unstaged:gone.txt", "git.deleted"),
                ("unstaged:new.txt", "git.added"),
            ][..],
        ),
    ];
    for (side, expected) in scoped {
        let mut tree = GitTree::default();
        tree.rebuild(
            entries.iter().cloned().map(TreeFile::Changed).collect(),
            ViewMode::Flat,
            Some(side),
            1,
            &Filter::default(),
            LineCountState::Ready,
        );
        let rows = tree.rows();
        let files = rows
            .iter()
            .map(|row| (row.id.as_str(), row.style.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(files, expected);
    }
}

#[test]
fn sidebar_orders_flat_paths_and_tree_siblings_naturally() {
    let mut tree = GitTree::default();
    for (mode, expected) in [
        (
            ViewMode::Flat,
            &[
                "unstaged:.env2",
                "unstaged:.env10",
                "unstaged:Readme",
                "unstaged:SRC2/Case2",
                "unstaged:SRC2/case2",
                "unstaged:SRC2/File2",
                "unstaged:SRC2/file02",
                "unstaged:SRC2/FILE10",
                "unstaged:src10/file1",
            ][..],
        ),
        (
            ViewMode::Tree,
            &[
                "directory:SRC2",
                "unstaged:SRC2/Case2",
                "unstaged:SRC2/case2",
                "unstaged:SRC2/File2",
                "unstaged:SRC2/file02",
                "unstaged:SRC2/FILE10",
                "directory:src10",
                "unstaged:src10/file1",
                "unstaged:.env2",
                "unstaged:.env10",
                "unstaged:Readme",
            ][..],
        ),
    ] {
        let files = [
            ("SRC2/FILE10", "M"),
            ("Readme", "M"),
            (".env10", "M"),
            ("SRC2/File2", "?"),
            ("src10/file1", "M"),
            ("SRC2/file02", "M"),
            (".env2", "?"),
            ("SRC2/case2", "M"),
            ("SRC2/Case2", "M"),
        ]
        .into_iter()
        .map(|(path, worktree)| {
            TreeFile::Changed(GitEntry {
                path: path.into(),
                original_path: None,
                index: " ".into(),
                worktree: worktree.into(),
                untracked: worktree == "?",
                line_stats: None,
            })
        })
        .collect();
        tree.rebuild(
            files,
            mode,
            Some(DiffSide::Unstaged),
            1,
            &Filter::default(),
            LineCountState::Ready,
        );
        assert_eq!(
            tree.rows()
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            tree.sidebar_file_near("SRC2/file9", DiffSide::Unstaged)
                .as_deref(),
            Some("unstaged:SRC2/FILE10")
        );
    }
}

#[test]
fn sidebar_projects_both_change_sides_by_path_and_keeps_file_identity_across_layouts() {
    let services = std::rc::Rc::new(std::cell::RefCell::new(
        zess_services::NativeServices::new(std::env::current_dir().unwrap()).unwrap(),
    ));
    let mut git = Git::new(services, Page::Sidebar);
    git.models.insert(
        1,
        Model {
            result: LoadResult::Ready,
            entries: [
                ("src/z.txt", "M", "M"),
                ("a.txt", "A", " "),
                ("src/nested/a.txt", "?", "?"),
                ("src/b.txt", " ", "M"),
            ]
            .map(|(path, index, worktree)| GitEntry {
                path: path.into(),
                original_path: None,
                index: index.into(),
                worktree: worktree.into(),
                untracked: index == "?",
                line_stats: None,
            })
            .into(),
            ..Default::default()
        },
    );
    let mut input = super::scheduling_tests::input();
    input.event = "render".into();
    input.selection = browser::single(Some("unstaged:src/z.txt".into()));
    let flat = git.update(&input).unwrap().display.unwrap();
    assert_eq!(
        flat.rows
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>(),
        ["src/b.txt", "src/nested/a.txt", "src/z.txt"]
    );
    assert!(flat.rows.iter().all(|row| row.depth == 0));

    input.event = "toggle-layout".into();
    let tree = git.update(&input).unwrap();
    assert!(tree.requests.iter().any(|request| matches!(request,
        HostRequest::ConfigureView { options } if options["git-view"] == "tree"
    )));
    assert_eq!(tree.selection.unwrap().primary, input.selection.primary);
    let tree = tree.display.unwrap();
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
            ("z.txt", 1)
        ]
    );

    input.options = json!({"git-view": "tree"});
    input.event = "left".into();
    input.selection = git.update(&input).unwrap().selection.unwrap();
    assert_eq!(input.selection.primary.as_deref(), Some("directory:src"));
    let collapsed = git.update(&input).unwrap().display.unwrap();
    assert_eq!(collapsed.rows[0].text, "▸ src");
    assert_eq!(collapsed.rows.len(), 1);
    let targets: Vec<DiffTarget> =
        serde_json::from_value(collapsed.status_data["targets"].clone()).unwrap();
    assert_eq!(
        targets
            .iter()
            .map(|target| target.path.as_str())
            .collect::<Vec<_>>(),
        ["src/nested/a.txt", "src/b.txt", "src/z.txt"]
    );

    input.event = "toggle-view".into();
    let staged = git.update(&input).unwrap();
    assert_eq!(staged.selection.unwrap().primary, input.selection.primary);
    let staged = staged.display.unwrap();
    assert_eq!(staged.status_data["side"], "staged");
    assert_eq!(
        staged
            .rows
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["directory:src", "staged:a.txt"]
    );
    input.event = "right".into();
    let expanded = git.update(&input).unwrap();
    assert_eq!(expanded.display.unwrap().rows[1].id, "staged:src/z.txt");
    input.selection = git.update(&input).unwrap().selection.unwrap();
    assert_eq!(input.selection.primary.as_deref(), Some("staged:src/z.txt"));

    input.event = "toggle-view".into();
    let unstaged = git.update(&input).unwrap();
    assert_eq!(
        unstaged.selection.unwrap().primary.as_deref(),
        Some("unstaged:src/z.txt")
    );

    input.event = "left".into();
    input.selection = browser::single(Some("directory:src".into()));
    assert_eq!(git.update(&input).unwrap().display.unwrap().rows.len(), 1);
    input.event = "select".into();
    input.selection = browser::single(Some("unstaged:src/nested/a.txt".into()));
    let revealed = git.update(&input).unwrap();
    assert_eq!(revealed.selection.unwrap().primary, input.selection.primary);
    assert!(
        revealed
            .display
            .unwrap()
            .rows
            .iter()
            .any(|row| row.id == "unstaged:src/nested/a.txt")
    );

    input.event = "toggle-layout".into();
    let flat = git.update(&input).unwrap();
    assert_eq!(flat.selection.unwrap().primary, input.selection.primary);
    assert_eq!(flat.display.unwrap().rows[1].text, "src/nested/a.txt");
}

#[test]
fn pending_line_counts_are_distinct_from_completed_unknown_counts() {
    let mut tree = GitTree::default();
    let entry = GitEntry {
        path: "binary.bin".into(),
        original_path: None,
        index: " ".into(),
        worktree: "M".into(),
        untracked: false,
        line_stats: None,
    };
    tree.rebuild(
        vec![TreeFile::Changed(entry.clone())],
        ViewMode::Flat,
        None,
        1,
        &Filter::default(),
        LineCountState::Loading,
    );
    let row = &tree.nodes["file:binary.bin"].row;
    assert!(row.cells[0].spans[0].text.trim().is_empty());
    assert!(row.cells[1].spans[0].text.trim().is_empty());
    tree.rebuild(
        vec![TreeFile::Changed(entry)],
        ViewMode::Flat,
        None,
        2,
        &Filter::default(),
        LineCountState::Ready,
    );
    assert_eq!(
        tree.nodes["file:binary.bin"].row.cells[0].spans[0].text,
        "uncounted"
    );
}

#[test]
fn index_and_worktree_status_precede_the_filename_in_a_narrow_tree() {
    for (index, worktree, index_marker, worktree_marker, style) in [
        ("M", " ", "✓", " ", "modified"),
        (" ", "M", " ", " ", "modified"),
        ("M", "M", "M", "M", "modified"),
        ("A", "M", "A", "M", "git.added"),
        (" ", "D", " ", "D", "git.deleted"),
        (" ", "T", " ", "T", "modified"),
        ("U", "U", "U", "U", "error"),
    ] {
        let mut tree = GitTree::default();
        tree.rebuild(
            vec![TreeFile::Changed(GitEntry {
                path: "folder/note.txt".into(),
                original_path: None,
                index: index.into(),
                worktree: worktree.into(),
                untracked: index == "?",
                line_stats: Some(LineStats {
                    additions: 3,
                    deletions: 2,
                }),
            })],
            ViewMode::Tree,
            None,
            1,
            &Filter::default(),
            LineCountState::Ready,
        );
        let row = &tree.nodes["file:folder/note.txt"].row;
        assert_eq!(row.text, "note.txt");
        assert_eq!(row.depth, 1);
        assert_eq!(row.style, style);
        assert_eq!(row.cells.len(), 2);
        assert_eq!(row.prefix[0].text, index_marker);
        assert_eq!(row.prefix[1].text, worktree_marker);
        assert_eq!(
            row.prefix[0].style,
            if index == "U" { "error" } else { "git.added" }
        );
        assert_eq!(
            row.prefix[1].style,
            if worktree == "U" {
                "error"
            } else {
                "git.deleted"
            }
        );
        assert_eq!(row.cells[0].spans[0].text, "+3");
        assert_eq!(row.cells[1].spans[0].text, "-2");
        let columns = zess_ui::RowColumns::measure(std::slice::from_ref(row), ColumnAlignment::All);
        let style = zess_ui::RowStyle::named(style);
        let spans = zess_ui::align_row(
            zess_ui::item_label(row, &style, None),
            &row.cells,
            &style,
            &columns.layout(0, 8),
        );
        let visible: String = spans.into_iter().map(|span| span.text).collect();
        assert_eq!(visible, format!("  {index_marker}{worktree_marker} not"));
    }
}

#[test]
fn untracked_files_keep_their_names_and_counts_without_question_marks() {
    let mut tree = GitTree::default();
    tree.rebuild(
        vec![TreeFile::Changed(GitEntry {
            path: "new.txt".into(),
            original_path: None,
            index: "?".into(),
            worktree: "?".into(),
            untracked: true,
            line_stats: Some(LineStats {
                additions: 3,
                deletions: 0,
            }),
        })],
        ViewMode::Tree,
        None,
        1,
        &Filter::default(),
        LineCountState::Ready,
    );
    let row = &tree.nodes["file:new.txt"].row;
    assert_eq!(row.text, "new.txt");
    assert_eq!(row.style, "git.added");
    assert!(row.prefix.iter().all(|span| span.text.trim().is_empty()));
    assert_eq!(row.cells[0].spans[0].text, "+3");
}

#[test]
fn directory_targets_follow_the_filtered_tree_beyond_collapsed_children() {
    let mut tree = GitTree::default();
    let files = [
        ("dir/nested/keep.txt", " ", "M", None),
        ("dir/keep.txt", "R", "M", Some("dir/old\tname\n.txt")),
        ("dir/skip.txt", "M", " ", None),
    ]
    .into_iter()
    .map(|(path, index, worktree, original)| {
        TreeFile::Changed(GitEntry {
            path: path.into(),
            original_path: original.map(str::to_owned),
            index: index.into(),
            worktree: worktree.into(),
            untracked: false,
            line_stats: None,
        })
    })
    .collect();
    tree.rebuild(
        files,
        ViewMode::Tree,
        None,
        1,
        &Filter::compile(
            &zess_filter::Query {
                kind: zess_filter::QueryKind::Plain,
                text: "keep".into(),
            },
            Case::Sensitive,
        )
        .unwrap(),
        LineCountState::Ready,
    );
    tree.collapsed.insert("dir/nested".into());
    let targets = tree.file_targets("directory:dir", Some(DiffSide::Unstaged));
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
    let staged = tree.file_targets("directory:dir", Some(DiffSide::Staged));
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].path, "dir/keep.txt");
}
