use std::{fs, path::Path, process::Output};

use zess_platform::ProcessSpec;

use crate::{
    ComparisonContent, Execution, IndexSnapshot,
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
            .stage_worktree_deletion(&path, &snapshot.index, &Execute)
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
        .stage_worktree_deletion(&path, &snapshot.index, &Execute)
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
        .restore_worktree_deletion(&path, &snapshot.index, &Execute)
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), snapshot.text);
    assert_eq!(repo.git(&["ls-files", "--stage"]), indexed);

    fs::write(&path, "new worktree contents\n").unwrap();
    let error = repository
        .restore_worktree_deletion(&path, &snapshot.index, &Execute)
        .unwrap_err();
    assert!(error.to_string().contains("no longer deleted"));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "new worktree contents\n"
    );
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
            std::slice::from_ref(&(0..=0)),
            &Execute,
        )
        .unwrap();

    assert_eq!(repo.git(&["show", ":file"]), "FIRST\nsecond\nthird\n");
    assert_eq!(staged.text, "FIRST\r\nsecond\r\nthird\r\n");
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
            std::slice::from_ref(&(1..=1)),
            &Execute,
        )
        .unwrap();

    assert_eq!(repo.git(&["show", ":untracked.txt"]), "second\n");
    assert_eq!(fs::read_to_string(path).unwrap(), "disk file\n");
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
            std::slice::from_ref(&(1..=1)),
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
            std::slice::from_ref(&(0..=0)),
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
            std::slice::from_ref(&(1..=1)),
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
            std::slice::from_ref(&(1..=1)),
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
            std::slice::from_ref(&(1..=1)),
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
fn unequal_replacement_can_only_be_staged_as_a_whole() {
    let repo = Repository::new();
    let disk = "old_a\nold_b\n";
    repo.commit(disk);
    let path = repo.0.join("file");
    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = text_snapshot(&repository, &path);
    let edited = "new_a\nnew_b\nnew_c\n";

    let result = repository.stage_document_lines(
        &path,
        edited,
        original.index.clone(),
        std::slice::from_ref(&(1..=1)),
        &Execute,
    );

    assert_eq!(repo.git(&["show", ":file"]), disk);
    assert_eq!(fs::read_to_string(&path).unwrap(), disk);
    assert_eq!(
        result.unwrap_err().to_string(),
        "Cannot stage part of a replacement that changes the line count. Select the whole hunk."
    );

    repository
        .stage_document_lines(&path, edited, original.index, &[0..=0, 1..=2], &Execute)
        .unwrap();
    assert_eq!(repo.git(&["show", ":file"]), edited);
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
            std::slice::from_ref(&(0..=0)),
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
fn staging_a_deletion_at_end_of_file_requires_selecting_the_trailing_row() {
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
        std::slice::from_ref(&(0..=0)),
        &Execute,
    );

    assert_eq!(result.unwrap_err().to_string(), "No Git changes selected");
    assert_eq!(repo.git(&["show", ":file"]), disk);

    repository
        .stage_document_lines(
            &path,
            edited,
            original.index,
            std::slice::from_ref(&(1..=1)),
            &Execute,
        )
        .unwrap();
    assert_eq!(repo.git(&["show", ":file"]), edited);
    assert_eq!(fs::read_to_string(path).unwrap(), disk);
}

#[test]
fn project_changes_restore_selected_head_lines_and_publish_the_whole_batch_together() {
    use crate::{DiffSide, DiffTarget, LineChange, PatchRequest, ProjectEdit, patch::RawPatch};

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
    use crate::{DiffSide, DiffTarget, LineChange, ProjectEdit};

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
    let unstage = |path: &str, original, modified| ProjectEdit::Unstage {
        target: DiffTarget {
            path: path.into(),
            original_path: None,
        },
        raw: repository
            .diff(path, None, Some(DiffSide::Staged), &Execute)
            .unwrap(),
        ranges: vec![LineChange { original, modified }],
    };
    let edits = [unstage(deleted, 1..2, 0..0), unstage(added, 0..0, 1..2)];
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
