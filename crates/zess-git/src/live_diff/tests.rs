use std::{fs, path::Path, process::Output};

use zess_platform::ProcessSpec;

use crate::{
    ComparisonContent, DeletionSelection, Execution, FilteredHead, IndexSnapshot, LineChange,
    ProjectEdit, StagedLines,
    tests::{Execute, Repository},
};

fn text_snapshot(repository: &crate::Repository, path: &Path) -> IndexSnapshot {
    let ComparisonContent::Text(snapshot) = repository.index_snapshot(path, &Execute).unwrap()
    else {
        panic!("expected a text index snapshot");
    };
    snapshot
}

#[test]
fn staging_a_worktree_deletion_removes_only_that_index_entry() {
    for content in ["text without a final newline", ""] {
        let repo = Repository::new();
        repo.commit(content);
        let path = repo.0.join("file");
        fs::remove_file(&path).unwrap();
        fs::write(repo.0.join("other"), "unrelated\n").unwrap();
        repo.git(&["add", "other"]);
        let repository = crate::Repository::open(&repo.0).unwrap();
        let ComparisonContent::Text(snapshot) = repository
            .deleted_worktree_snapshot(&path, &Execute)
            .unwrap()
        else {
            panic!("expected the original index text for the deletion");
        };
        assert_eq!(snapshot.text, content);

        repository
            .apply_project_changes(
                &[ProjectEdit::StageDeletion {
                    path: "file".into(),
                    index: snapshot.index,
                    selection: DeletionSelection::File,
                }],
                &Execute,
            )
            .unwrap();

        assert_eq!(
            repo.git(&["diff", "--cached", "--name-status"]),
            "D\tfile\nA\tother\n"
        );
        assert_eq!(repo.git(&["show", ":other"]), "unrelated\n");
        assert!(!path.exists());
    }
}

#[test]
fn staging_a_worktree_deletion_refuses_a_restored_file() {
    let repo = Repository::new();
    repo.commit("base\n");
    let path = repo.0.join("file");
    fs::remove_file(&path).unwrap();
    let repository = crate::Repository::open(&repo.0).unwrap();
    let ComparisonContent::Text(snapshot) = repository
        .deleted_worktree_snapshot(&path, &Execute)
        .unwrap()
    else {
        panic!("expected the original index text for the deletion");
    };
    fs::write(&path, "restored but unstaged\n").unwrap();

    let error = repository
        .apply_project_changes(
            &[ProjectEdit::StageDeletion {
                path: "file".into(),
                index: snapshot.index,
                selection: DeletionSelection::File,
            }],
            &Execute,
        )
        .unwrap_err();

    assert!(error.to_string().contains("no longer deleted"));
    assert_eq!(repo.git(&["show", ":file"]), "base\n");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "restored but unstaged\n"
    );
}

#[test]
fn restoring_a_worktree_deletion_recreates_only_the_missing_file_from_the_index() {
    let repo = Repository::new();
    repo.commit("committed\n");
    let path = repo.0.join("file");
    fs::write(&path, "indexed without a final newline").unwrap();
    repo.git(&["add", "file"]);
    let indexed = repo.git(&["ls-files", "--stage"]);
    fs::remove_file(&path).unwrap();
    let repository = crate::Repository::open(&repo.0).unwrap();
    let ComparisonContent::Text(snapshot) = repository
        .deleted_worktree_snapshot(&path, &Execute)
        .unwrap()
    else {
        panic!("expected indexed text for the deleted file");
    };

    repository
        .restore_worktree_deletion(&path, &snapshot.index, &DeletionSelection::File, &Execute)
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), snapshot.text);
    assert_eq!(repo.git(&["ls-files", "--stage"]), indexed);

    fs::write(&path, "new worktree contents\n").unwrap();
    let error = repository
        .restore_worktree_deletion(&path, &snapshot.index, &DeletionSelection::File, &Execute)
        .unwrap_err();
    assert!(error.to_string().contains("no longer deleted"));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "new worktree contents\n"
    );
}

#[test]
fn a_partial_worktree_deletion_changes_only_the_selected_lines_on_the_requested_side() {
    let repo = Repository::new();
    repo.commit("first\nsecond\nthird\n");
    let path = repo.0.join("file");
    fs::remove_file(&path).unwrap();
    let repository = crate::Repository::open(&repo.0).unwrap();
    let ComparisonContent::Text(snapshot) = repository
        .deleted_worktree_snapshot(&path, &Execute)
        .unwrap()
    else {
        panic!("expected a text index snapshot");
    };
    let selection = DeletionSelection::Lines(vec![LineChange {
        original: 1..2,
        modified: 0..0,
    }]);
    repository
        .restore_worktree_deletion(&path, &snapshot.index, &selection, &Execute)
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "second\n");
    assert_eq!(repo.git(&["show", ":file"]), "first\nsecond\nthird\n");

    fs::remove_file(&path).unwrap();
    repository
        .apply_project_changes(
            &[ProjectEdit::StageDeletion {
                path: "file".into(),
                index: snapshot.index,
                selection,
            }],
            &Execute,
        )
        .unwrap();
    assert_eq!(repo.git(&["show", ":file"]), "first\nthird\n");
    assert!(!path.exists());
}

#[test]
fn live_document_stages_selected_text_into_the_index_only() {
    let repo = Repository::new();
    fs::write(repo.0.join(".gitattributes"), "file text eol=crlf\n").unwrap();
    repo.commit("first\nsecond\nthird\n");
    fs::write(repo.0.join(".gitignore"), "file\n").unwrap();
    repo.git(&["update-index", "--chmod=+x", "file"]);
    let oid = repo.git(&["rev-parse", ":file"]);
    let mut command = ProcessSpec::new("git");
    command
        .args(["update-index", "--index-info"])
        .current_dir(&repo.0);
    let index_info = format!(
        "100644 {oid} 1\tother\n100644 {oid} 2\tother\n100755 {oid} 3\tother\n",
        oid = oid.trim()
    );
    let output = Execute
        .output_with_input(&command, index_info.as_bytes())
        .unwrap();
    assert!(output.status.success());
    repo.git(&["update-index", "--split-index"]);
    let unrelated_index = repo.git(&["ls-files", "--stage", "other"]);
    assert_eq!(unrelated_index.lines().count(), 3);
    let path = repo.0.join("file");
    let disk = "first\r\nsecond\r\nthird\r\n";
    fs::write(&path, disk).unwrap();

    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = text_snapshot(&repository, &path);
    assert_eq!(original.text, disk);
    let staged = repository
        .stage_document_lines(
            &path,
            "FIRST\r\nSECOND\r\nthird\r\n",
            original.index,
            &[LineChange {
                original: 0..1,
                modified: 0..1,
            }],
            &Execute,
        )
        .unwrap();

    assert_eq!(repo.git(&["show", ":file"]), "FIRST\nsecond\nthird\n");
    assert_eq!(staged.text, "FIRST\r\nsecond\r\nthird\r\n");
    assert_eq!(
        staged.staged,
        Some(StagedLines {
            changes: vec![LineChange {
                original: 0..1,
                modified: 0..1
            }],
            last_row: 3,
            filtered_head: Some(Box::new(FilteredHead {
                oid: repo.git(&["rev-parse", "HEAD:file"]).trim().into(),
                text: disk.into(),
            })),
        })
    );
    assert_eq!(text_snapshot(&repository, &path), staged);
    assert!(
        repo.git(&["ls-files", "--stage", "file"])
            .starts_with("100755 ")
    );
    assert_eq!(repo.git(&["ls-files", "--stage", "other"]), unrelated_index);
    assert_eq!(fs::read_to_string(path).unwrap(), disk);
}

#[test]
fn staging_selected_lines_adds_only_those_lines_from_an_untracked_file() {
    let repo = Repository::new();
    let path = repo.0.join("untracked.txt");
    fs::write(&path, "disk file\n").unwrap();
    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = text_snapshot(&repository, &path);

    repository
        .stage_document_lines(
            &path,
            "first\nsecond\n",
            original.index,
            &[LineChange {
                original: 0..0,
                modified: 1..2,
            }],
            &Execute,
        )
        .unwrap();

    assert_eq!(repo.git(&["show", ":untracked.txt"]), "second\n");
    assert_eq!(
        text_snapshot(&repository, &path).staged.unwrap().changes,
        [LineChange {
            original: 0..0,
            modified: 0..1
        }]
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "disk file\n");
}

#[test]
fn a_staged_rename_in_a_nested_workspace_tracks_edits_against_the_original_file() {
    let repo = Repository::new();
    repo.git(&["config", "status.renames", "true"]);
    repo.git(&["config", "core.autocrlf", "false"]);
    let workspace = repo.0.join("sub");
    fs::create_dir(&workspace).unwrap();
    let head = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n";
    fs::write(workspace.join("old.txt"), head).unwrap();
    repo.git(&["add", "sub/old.txt"]);
    repo.git(&["commit", "--quiet", "-m", "baseline"]);
    repo.git(&["mv", "sub/old.txt", "sub/new.txt"]);
    let repository = crate::Repository::open(workspace).unwrap();
    let path = repo.0.join("sub/new.txt");
    let renamed = text_snapshot(&repository, &path);
    assert!(renamed.staged.unwrap().changes.is_empty());

    let edited = head.replace("two", "TWO");
    let written = repository
        .stage_document_lines(
            &path,
            &edited,
            renamed.index,
            &[LineChange {
                original: 1..2,
                modified: 1..2,
            }],
            &Execute,
        )
        .unwrap();
    assert_eq!(
        written.staged.as_ref().unwrap().changes,
        [LineChange {
            original: 1..2,
            modified: 1..2
        }]
    );
    assert_eq!(text_snapshot(&repository, &path), written);
    assert_eq!(repo.git(&["show", ":sub/new.txt"]), edited);

    repo.git(&["config", "status.renames", "false"]);
    assert_eq!(
        text_snapshot(&repository, &path).staged.unwrap().changes,
        [LineChange {
            original: 0..0,
            modified: 0..8
        }]
    );
}

#[test]
fn a_stage_receipt_uses_the_rename_classification_after_the_write() {
    let repo = Repository::new();
    repo.git(&["config", "status.renames", "true"]);
    repo.git(&["config", "core.autocrlf", "false"]);
    repo.commit("north\nsouth\neast\nwest\n");
    repo.git(&["mv", "file", "renamed"]);
    let repository = crate::Repository::open(&repo.0).unwrap();
    let path = repo.0.join("renamed");
    let renamed = text_snapshot(&repository, &path);
    assert!(renamed.staged.unwrap().changes.is_empty());

    let written = repository
        .write_document_index(
            &path,
            "north\nred\ngreen\nblue\n",
            renamed.index,
            &[LineChange {
                original: 1..4,
                modified: 1..4,
            }],
            &Execute,
        )
        .unwrap();
    let inventory = repository.worktree_snapshot(&Execute).unwrap();
    let receipt = written.snapshot(&repository, Some(&inventory), &Execute);
    assert_eq!(
        receipt.staged.as_ref().unwrap().changes,
        [LineChange {
            original: 0..0,
            modified: 0..4
        }]
    );
    assert_eq!(text_snapshot(&repository, &path), receipt);
}

#[test]
fn crlf_expansion_preserves_staged_lines_at_the_head_and_index_blob_limits() {
    let repo = Repository::new();
    fs::write(repo.0.join(".gitattributes"), "* text eol=crlf\n").unwrap();
    let line = format!("{}\n", "x".repeat(1024 * 1024 - 1));
    repo.commit(&line);
    let tracked = repo.0.join("file");
    fs::write(&tracked, format!("{line}added\n")).unwrap();
    let path = repo.0.join("new.txt");
    fs::write(&path, line.repeat(2)).unwrap();
    repo.git(&["add", "file", "new.txt"]);
    let repository = crate::Repository::open(&repo.0).unwrap();

    assert_eq!(
        text_snapshot(&repository, &tracked).staged.unwrap().changes,
        [LineChange {
            original: 1..1,
            modified: 1..2
        }]
    );
    let added = text_snapshot(&repository, &path);
    assert_eq!(added.text.len(), 2 * 1024 * 1024 + 2);
    assert_eq!(
        added.staged,
        Some(StagedLines {
            changes: vec![LineChange {
                original: 0..0,
                modified: 0..2
            }],
            last_row: 2,
            filtered_head: None,
        })
    );
    fs::write(&path, format!("{line}{line}x")).unwrap();
    repo.git(&["add", "new.txt"]);
    assert_eq!(text_snapshot(&repository, &path).staged, None);
}

#[test]
fn a_binary_head_does_not_prevent_comparing_or_staging_a_text_index() {
    let repo = Repository::new();
    repo.commit("binary\0original");
    let path = repo.0.join("file");
    fs::write(&path, "index\n").unwrap();
    repo.git(&["add", "file"]);
    let repository = crate::Repository::open(&repo.0).unwrap();
    let baseline = text_snapshot(&repository, &path);
    assert_eq!(baseline.text, "index\n");
    assert_eq!(baseline.staged, None);

    let written = repository
        .stage_document_lines(
            &path,
            "edited\n",
            baseline.index,
            &[LineChange {
                original: 0..1,
                modified: 0..1,
            }],
            &Execute,
        )
        .unwrap();
    assert_eq!(written.staged, None);
    assert_eq!(repo.git(&["show", ":file"]), "edited\n");
}

#[test]
fn staging_selected_lines_respects_an_ignored_parent_directory() {
    let repo = Repository::new();
    fs::write(repo.0.join(".gitignore"), "ignored/\n").unwrap();
    fs::create_dir(repo.0.join("ignored")).unwrap();
    let path = repo.0.join("ignored/notes.txt");
    fs::write(&path, "disk file\n").unwrap();
    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = text_snapshot(&repository, &path);

    let error = repository
        .stage_document_lines(
            &path,
            "first\nsecond\n",
            original.index,
            &[LineChange {
                original: 0..0,
                modified: 1..2,
            }],
            &Execute,
        )
        .unwrap_err();

    assert_eq!(error.to_string(), "cannot stage an ignored file");
    assert!(repo.git(&["ls-files", "--cached"]).is_empty());
    assert_eq!(fs::read_to_string(path).unwrap(), "disk file\n");
}

struct UnsupportedIgnoreQuery;

impl Execution for UnsupportedIgnoreQuery {
    fn check(&self) -> anyhow::Result<()> {
        Execute.check()
    }

    fn output(&self, command: &ProcessSpec) -> anyhow::Result<Output> {
        if !command.args.iter().any(|arg| arg == "check-ignore") {
            return Execute.output(command);
        }
        let mut unsupported = ProcessSpec::new(&command.program);
        unsupported
            .current_dir(
                command
                    .cwd
                    .as_deref()
                    .expect("Git ignore query needs a worktree"),
            )
            .arg("--literal-pathspecs")
            .args(&command.args);
        Execute.output(&unsupported)
    }

    fn output_with_input(&self, command: &ProcessSpec, input: &[u8]) -> anyhow::Result<Output> {
        Execute.output_with_input(command, input)
    }
}

#[test]
fn staging_reports_ignore_query_failure_and_preserves_the_index() {
    let repo = Repository::new();
    repo.commit("tracked\n");
    let index_before = fs::read(repo.0.join(".git/index")).unwrap();
    let path = repo.0.join("pending.txt");
    fs::write(&path, "disk file\n").unwrap();
    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = text_snapshot(&repository, &path);

    let error = repository
        .stage_document_lines(
            &path,
            "editor text\n",
            original.index,
            &[LineChange {
                original: 0..0,
                modified: 0..1,
            }],
            &UnsupportedIgnoreQuery,
        )
        .unwrap_err()
        .to_string();

    assert!(error.starts_with("git check-ignore"), "{error}");
    assert!(error.contains("literal"), "{error}");
    assert_eq!(fs::read(repo.0.join(".git/index")).unwrap(), index_before);
    assert_eq!(fs::read_to_string(path).unwrap(), "disk file\n");
}

#[test]
fn staging_selected_lines_cannot_replace_a_tracked_ancestor() {
    let repo = Repository::new();
    repo.commit("tracked file\n");
    let parent = repo.0.join("file");
    fs::remove_file(&parent).unwrap();
    fs::create_dir(&parent).unwrap();
    let path = parent.join("notes.txt");
    fs::write(&path, "disk file\n").unwrap();
    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = text_snapshot(&repository, &path);

    let error = repository
        .stage_document_lines(
            &path,
            "first\nsecond\n",
            original.index,
            &[LineChange {
                original: 0..0,
                modified: 1..2,
            }],
            &Execute,
        )
        .unwrap_err();

    assert!(error.to_string().starts_with("git update-index:"));
    assert_eq!(repo.git(&["ls-files", "--cached"]), "file\n");
    assert_eq!(repo.git(&["show", ":file"]), "tracked file\n");
    assert_eq!(fs::read_to_string(path).unwrap(), "disk file\n");
}

#[cfg(unix)]
#[test]
fn staging_selected_lines_checks_special_filenames_against_ignore_rules() {
    let repo = Repository::new();
    fs::write(repo.0.join(".gitignore"), "/file[[]1]\n").unwrap();
    fs::write(repo.0.join("file1"), "tracked lookalike\n").unwrap();
    repo.git(&["add", "file1"]);
    let repository = crate::Repository::open(&repo.0).unwrap();
    let ignored = repo.0.join("file[1]");
    let untracked = repo.0.join(":(literal)notes.txt");
    fs::write(&ignored, "ignored file\n").unwrap();
    fs::write(&untracked, "disk file\n").unwrap();

    let original = text_snapshot(&repository, &ignored);
    let error = repository
        .stage_document_lines(
            &ignored,
            "first\nsecond\n",
            original.index,
            &[LineChange {
                original: 0..0,
                modified: 1..2,
            }],
            &Execute,
        )
        .unwrap_err();
    assert_eq!(error.to_string(), "cannot stage an ignored file");

    let original = text_snapshot(&repository, &untracked);
    repository
        .stage_document_lines(
            &untracked,
            "first\nsecond\n",
            original.index,
            &[LineChange {
                original: 0..0,
                modified: 1..2,
            }],
            &Execute,
        )
        .unwrap();
    assert_eq!(repo.git(&["show", "::(literal)notes.txt"]), "second\n");
    assert_eq!(
        repo.git(&["ls-files", "--cached", "-z"]),
        ":(literal)notes.txt\0file1\0"
    );
}

#[test]
fn staging_part_of_an_unequal_replacement_preserves_unselected_index_lines() {
    let repo = Repository::new();
    let disk = "old_a\nold_b\nold_c\n";
    repo.commit(disk);
    let path = repo.0.join("file");
    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = text_snapshot(&repository, &path);
    let edited = "new_a\nnew_b\nextra\nnew_c\n";
    let changes = [
        LineChange {
            original: 0..1,
            modified: 0..1,
        },
        LineChange {
            original: 2..2,
            modified: 2..3,
        },
    ];
    repository
        .stage_document_lines(&path, edited, original.index, &changes, &Execute)
        .unwrap();
    assert_eq!(repo.git(&["show", ":file"]), "new_a\nold_b\nextra\nold_c\n");
    assert_eq!(fs::read_to_string(path).unwrap(), disk);
}

struct StageDuringHash<'a>(&'a Repository);

impl Execution for StageDuringHash<'_> {
    fn check(&self) -> anyhow::Result<()> {
        Execute.check()
    }

    fn output(&self, command: &ProcessSpec) -> anyhow::Result<Output> {
        Execute.output(command)
    }

    fn output_with_input(&self, command: &ProcessSpec, input: &[u8]) -> anyhow::Result<Output> {
        let output = Execute.output_with_input(command, input)?;
        if command.args.iter().any(|arg| arg == "hash-object") {
            self.0.git(&["add", "file"]);
        }
        Ok(output)
    }
}

#[test]
fn live_document_stage_rejects_an_index_change_during_preparation() {
    let repo = Repository::new();
    repo.commit("base\n");
    let path = repo.0.join("file");
    fs::write(&path, "external stage\n").unwrap();
    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = text_snapshot(&repository, &path);

    let error = repository
        .stage_document_lines(
            &path,
            "editor stage\n",
            original.index,
            &[LineChange {
                original: 0..1,
                modified: 0..1,
            }],
            &StageDuringHash(&repo),
        )
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Git index changed; refresh the comparison and select again"
    );
    assert_eq!(repo.git(&["show", ":file"]), "external stage\n");
    assert!(!repo.0.join(".git/index.lock").exists());
}

#[test]
fn staging_a_deletion_at_end_of_file_rejects_the_unchanged_anchor() {
    let repo = Repository::new();
    let disk = "first\nremoved\n";
    repo.commit(disk);
    let path = repo.0.join("file");
    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = text_snapshot(&repository, &path);
    let edited = "first\n";

    let result = repository.stage_document_lines(
        &path,
        edited,
        original.index.clone(),
        &[LineChange {
            original: 0..1,
            modified: 0..1,
        }],
        &Execute,
    );

    assert!(result.is_err());
    assert_eq!(repo.git(&["show", ":file"]), disk);

    repository
        .stage_document_lines(
            &path,
            edited,
            original.index,
            &[LineChange {
                original: 1..2,
                modified: 1..1,
            }],
            &Execute,
        )
        .unwrap();
    assert_eq!(repo.git(&["show", ":file"]), edited);
    assert_eq!(fs::read_to_string(path).unwrap(), disk);
}

#[test]
fn project_changes_restore_selected_head_lines_and_publish_the_whole_batch_together() {
    use crate::{DiffSide, DiffTarget, PatchRequest, patch::RawPatch};

    let repo = Repository::new();
    fs::write(repo.0.join("other"), "other baseline\n").unwrap();
    fs::write(repo.0.join("deleted"), "removed\n").unwrap();
    repo.git(&["add", "other", "deleted"]);
    repo.commit("first\nsecond\nthird\nlast");
    fs::write(repo.0.join("file"), "one\ntwo\nextra\nthree\nend").unwrap();
    fs::write(repo.0.join("other"), "other staged\n").unwrap();
    repo.git(&["add", "file", "other"]);
    let deleted = repo.0.join("deleted");
    fs::remove_file(&deleted).unwrap();
    let repository = crate::Repository::open(&repo.0).unwrap();
    let ComparisonContent::Text(snapshot) = repository
        .deleted_worktree_snapshot(&deleted, &Execute)
        .unwrap()
    else {
        panic!("expected a text index snapshot");
    };
    let raw = repository
        .diff("other", None, Some(DiffSide::Staged), &Execute)
        .unwrap();
    let rows = RawPatch::parse(&raw)
        .unwrap()
        .hunks()
        .next()
        .unwrap()
        .rows();
    let edits = [
        ProjectEdit::Patch(PatchRequest {
            path: "other".into(),
            original_path: None,
            side: DiffSide::Staged,
            raw,
            rows: vec![rows],
        }),
        ProjectEdit::StageDeletion {
            path: "deleted".into(),
            index: snapshot.index,
            selection: DeletionSelection::File,
        },
        ProjectEdit::Unstage {
            target: DiffTarget {
                path: "file".into(),
                original_path: None,
            },
            raw: repo.diff(DiffSide::Staged),
            ranges: vec![
                LineChange {
                    original: 1..2,
                    modified: 1..3,
                },
                LineChange {
                    original: 3..4,
                    modified: 4..5,
                },
            ],
        },
    ];
    fs::write(repo.0.join("file"), "external change\n").unwrap();
    repo.git(&["add", "file"]);
    let before = repo.git(&["ls-files", "--stage"]);
    assert!(repository.apply_project_changes(&edits, &Execute).is_err());
    assert_eq!(repo.git(&["ls-files", "--stage"]), before);

    fs::write(repo.0.join("file"), "one\ntwo\nextra\nthree\nend").unwrap();
    repo.git(&["add", "file"]);
    fs::write(repo.0.join("file"), "disk text\n").unwrap();
    fs::write(repo.0.join(".gitattributes"), "file filter=example\n").unwrap();
    repo.git(&["config", "filter.example.clean", "sed s/^/clean-/"]);
    repository.apply_project_changes(&edits, &Execute).unwrap();
    assert_eq!(repo.git(&["show", ":file"]), "one\nsecond\nthree\nlast");
    assert_eq!(repo.git(&["show", ":other"]), "other baseline\n");
    assert_eq!(repo.git(&["ls-files", "deleted"]), "");
    assert_eq!(
        fs::read_to_string(repo.0.join("file")).unwrap(),
        "disk text\n"
    );
}

#[test]
fn unstaging_a_project_hunk_restores_file_presence_and_mode_from_head() {
    use crate::{DiffSide, DiffTarget};

    let repo = Repository::new();
    let deleted = "deleted script";
    let added = "added script";
    fs::write(repo.0.join(deleted), "first\nsecond\nthird").unwrap();
    repo.git(&["add", deleted]);
    repo.git(&["update-index", "--chmod=+x", deleted]);
    repo.git(&["commit", "--quiet", "-m", "baseline"]);
    let baseline = repo.git(&["ls-files", "--stage"]);

    repo.git(&["rm", "--cached", "--", deleted]);
    fs::write(repo.0.join(deleted), "first\nworking\nthird").unwrap();
    fs::write(repo.0.join(added), "first\nsecond\nthird").unwrap();
    repo.git(&["add", added]);
    let repository = crate::Repository::open(&repo.0).unwrap();
    let unstage = |path: &str, ranges| ProjectEdit::Unstage {
        target: DiffTarget {
            path: path.into(),
            original_path: None,
        },
        raw: repository
            .diff(path, None, Some(DiffSide::Staged), &Execute)
            .unwrap(),
        ranges,
    };
    let edits = [
        unstage(
            deleted,
            vec![LineChange {
                original: 1..2,
                modified: 0..0,
            }],
        ),
        unstage(
            added,
            vec![LineChange {
                original: 0..0,
                modified: 1..2,
            }],
        ),
    ];
    repository.apply_project_changes(&edits, &Execute).unwrap();
    assert_eq!(repo.git(&["show", ":deleted script"]), "second\n");
    assert_eq!(repo.git(&["show", ":added script"]), "first\nthird");
    let edits = [
        unstage(
            deleted,
            vec![
                LineChange {
                    original: 0..1,
                    modified: 0..0,
                },
                LineChange {
                    original: 2..3,
                    modified: 1..1,
                },
            ],
        ),
        unstage(
            added,
            vec![LineChange {
                original: 0..0,
                modified: 0..2,
            }],
        ),
    ];
    repository.apply_project_changes(&edits, &Execute).unwrap();
    assert_eq!(repo.git(&["ls-files", "--stage"]), baseline);
    assert_eq!(
        fs::read_to_string(repo.0.join(deleted)).unwrap(),
        "first\nworking\nthird"
    );
    assert_eq!(
        fs::read_to_string(repo.0.join(added)).unwrap(),
        "first\nsecond\nthird"
    );
}
