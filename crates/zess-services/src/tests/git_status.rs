use super::*;

#[test]
fn git_decorations_are_empty_in_an_ordinary_directory() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note"), "ordinary file\n").unwrap();
    let mut services = fixture.services();
    let handle = start(&mut services, "git.decorations", &json!({}));
    let result = ready(&mut services, handle);
    assert_eq!(result["kind"], "git_decorations", "{result}");
    assert_eq!(result["entries"], json!([]), "{result}");
    assert!(services.call("git.status", &json!({}))["error"].is_string());
}

#[test]
fn git_decorations_report_a_corrupt_index() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join(".git/index"), "corrupt index").unwrap();
    let mut services = fixture.services();
    let mut handle = services
        .start_query(QueryRequest::GitDecorations {})
        .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match services.poll_query(&mut handle).unwrap() {
            super::QueryPoll::Pending => {}
            super::QueryPoll::Ready(result) => {
                let error = result.unwrap_err();
                assert_eq!(
                    error.to_string(),
                    format!("read Git status in {}", fixture.0.display())
                );
                assert!(error.source().is_some());
                break;
            }
        }
        assert!(Instant::now() < deadline, "decoration query timed out");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn git_decorations_report_staging_from_a_background_query() {
    use super::{QueryPoll, QueryResult};
    use zess_git::{FileStatus, StagingStatus};

    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    for name in ["staged", "unstaged", "both", "old"] {
        fs::write(fixture.0.join(name), "baseline\n").unwrap();
    }
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    for name in ["staged", "both"] {
        fs::write(fixture.0.join(name), "index\n").unwrap();
    }
    git(&fixture.0, &["add", "staged", "both"]);
    for name in ["unstaged", "both"] {
        fs::write(fixture.0.join(name), "worktree\n").unwrap();
    }
    fs::write(fixture.0.join("untracked"), [0, 255]).unwrap();
    git(&fixture.0, &["mv", "old", "renamed"]);

    let mut services = fixture.services();
    let mut handle = services
        .start_query(QueryRequest::GitDecorations {})
        .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    let entries = loop {
        match services.poll_query(&mut handle).unwrap() {
            QueryPoll::Pending => {}
            QueryPoll::Ready(result) => {
                let QueryResult::GitDecorations { entries, .. } = result.unwrap() else {
                    panic!("wrong result kind");
                };
                break entries;
            }
        }
        assert!(Instant::now() < deadline, "decoration query timed out");
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(entries.len(), 5);
    for (path, expected) in [
        ("staged", StagingStatus::Staged),
        ("unstaged", StagingStatus::Unstaged),
        ("both", StagingStatus::Both),
        ("untracked", StagingStatus::Untracked),
        ("renamed", StagingStatus::Staged),
    ] {
        let entry = entries.iter().find(|entry| entry.path == path).unwrap();
        assert_eq!(entry.staging_status, expected, "{path}");
        if path == "untracked" {
            assert!(matches!(entry.status, FileStatus::Added));
        } else {
            assert!(matches!(entry.status, FileStatus::Modified));
        }
        assert_eq!(
            entry.original_path.as_deref(),
            (path == "renamed").then_some("old")
        );
    }
}

#[test]
fn git_status_and_decorations_observe_external_changes_in_a_linked_worktree() {
    let fixture = Fixture::new();
    let repository = fixture.0.join("repository");
    let linked = fixture.0.join("linked");
    fs::create_dir(&repository).unwrap();
    git(&repository, &["init", "--quiet"]);
    fs::write(repository.join("note"), "baseline\n").unwrap();
    git(&repository, &["add", "."]);
    git(&repository, &["commit", "--quiet", "-m", "baseline"]);
    git(
        &repository,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked",
            linked.to_str().unwrap(),
        ],
    );
    let mut services = NativeServices::new(&linked).unwrap();
    let mut decorations = observe(&mut services, "git.decorations", &json!({}));
    let mut status = observe(&mut services, "git.status", &json!({}));
    fs::write(linked.join("note"), "changed\n").unwrap();
    wait_for_change(&mut services, &mut decorations);
    wait_for_change(&mut services, &mut status);
    let result = services.call("git.decorations", &json!({}));
    assert_eq!(result["kind"], "git_decorations", "{result}");
    assert_eq!(result["entries"][0]["path"], "note", "{result}");
    assert_eq!(
        result["entries"][0]["staging_status"], "unstaged",
        "{result}"
    );
    assert!(result["entries"][0].get("line_stats").is_none(), "{result}");

    git(&linked, &["add", "note"]);
    wait_for_change(&mut services, &mut decorations);
    wait_for_change(&mut services, &mut status);
    let result = services.call("git.decorations", &json!({}));
    assert_eq!(result["entries"][0]["staging_status"], "staged", "{result}");
    let result = services.call("git.status", &json!({}));
    assert_eq!(result["entries"][0]["path"], "note", "{result}");
    assert_eq!(result["entries"][0]["index"], "M", "{result}");
    assert_eq!(result["entries"][0]["worktree"], " ", "{result}");
}

#[test]
fn git_decorations_retry_outdated_results_and_release_cancelled_queries() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note"), "baseline\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    let mut services = fixture.services();
    let mut probe = ReadProbe::install(&mut services, 1);
    let handle = start(&mut services, "git.decorations", &json!({}));
    assert_eq!(
        probe.wait_for_read(&mut services, handle),
        "git.decorations"
    );
    let mut observation = observe(&mut services, "git.status", &json!({}));
    fs::write(fixture.0.join("note"), "changed\n").unwrap();
    wait_for_change(&mut services, &mut observation);
    probe.release();
    let result = ready(&mut services, handle);
    assert_eq!(result["entries"].as_array().unwrap().len(), 1, "{result}");
    assert_eq!(result["entries"][0]["path"], "note", "{result}");
    assert_eq!(
        result["entries"][0]["staging_status"], "unstaged",
        "{result}"
    );
    assert!(probe.count() >= 2);

    drop(observation);
    let cancelled = services
        .start_query(QueryRequest::GitDecorations {})
        .unwrap();
    drop(cancelled);
    assert_eq!(
        services.call("service.stats", &json!({}))["observed_queries"],
        0
    );
    assert_eq!(
        services.call("service.stats", &json!({}))["watched_paths"],
        0
    );
}

#[test]
fn git_status_lists_changes_when_the_palette_cannot_be_read() {
    use zess_platform::{
        Cancellation, NativeFileSystem, OwnedProcess, ProcessRunner, ProcessSpec,
        SystemProcessRunner,
    };
    use zess_watcher::NativeWatchBackend;

    struct UnavailablePalette;

    impl ProcessRunner for UnavailablePalette {
        fn output(
            &self,
            spec: &ProcessSpec,
            input: Option<&[u8]>,
            cancellation: &dyn Cancellation,
        ) -> anyhow::Result<std::process::Output, zess_platform::ProcessError> {
            if spec.args.iter().any(|arg| arg == "--type=color") {
                return Err(anyhow::anyhow!("reading the palette failed").into());
            }
            SystemProcessRunner.output(spec, input, cancellation)
        }

        fn spawn(
            &self,
            spec: &ProcessSpec,
        ) -> anyhow::Result<OwnedProcess, zess_platform::ProcessError> {
            SystemProcessRunner.spawn(spec)
        }
    }

    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "text\n").unwrap();
    let mut services = NativeServices::with_backends(
        &fixture.0,
        Arc::new(NativeFileSystem),
        Arc::new(UnavailablePalette),
        Arc::new(NativeWatchBackend),
    )
    .unwrap();

    let handle = start(&mut services, "git.status", &json!({}));
    let status = ready(&mut services, handle);
    assert_eq!(status["entries"][0]["path"], "note.txt");
    assert_eq!(status["entries"][0]["untracked"], true);
}

#[test]
fn git_status_ignores_arguments() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "text").unwrap();
    let mut services = fixture.services();

    for argument in [
        Value::Null,
        json!(false),
        json!(7),
        json!("unused"),
        json!([]),
        json!({"unused":true}),
    ] {
        let status = services.call("git.status", &argument);
        assert_eq!(status["entries"].as_array().unwrap().len(), 1);
        assert_eq!(status["entries"][0]["path"], "note.txt");
        assert_eq!(status["entries"][0]["untracked"], true);
        assert_eq!(
            status["entries"][0]["line_stats"],
            json!({"additions":1,"deletions":0})
        );
        let handle = start(&mut services, "git.status", &argument);
        let status = ready(&mut services, handle);
        assert_eq!(status["entries"].as_array().unwrap().len(), 1);
        assert_eq!(status["entries"][0]["path"], "note.txt");
        assert_eq!(status["entries"][0]["untracked"], true);
        assert_eq!(
            status["entries"][0]["line_stats"],
            json!({"additions":1,"deletions":0})
        );
    }
}

#[test]
fn untracked_line_counts_distinguish_text_binary_and_oversized_files() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join(".gitignore"), "ignored.txt\n").unwrap();
    fs::write(fixture.0.join(".gitattributes"), "forced.bin binary\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "rules"]);
    for (path, content) in [
        ("empty.txt", b"".as_slice()),
        ("text.txt", b"first\nsecond\n".as_slice()),
        ("no-newline.txt", b"first\nsecond".as_slice()),
        ("binary.dat", b"\0binary".as_slice()),
        ("forced.bin", b"plain text\n".as_slice()),
        ("ignored.txt", b"ignored\n".as_slice()),
    ] {
        fs::write(fixture.0.join(path), content).unwrap();
    }
    fs::write(fixture.0.join("large.txt"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
    let mut services = fixture.services();
    let handle = start(&mut services, "git.status", &json!({}));
    let status = ready(&mut services, handle);
    let entries = status["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 6, "{status}");
    for (path, expected) in [
        ("empty.txt", json!({"additions":0,"deletions":0})),
        ("text.txt", json!({"additions":2,"deletions":0})),
        ("no-newline.txt", json!({"additions":2,"deletions":0})),
        ("binary.dat", Value::Null),
        ("forced.bin", Value::Null),
        ("large.txt", Value::Null),
    ] {
        let entry = entries.iter().find(|entry| entry["path"] == path).unwrap();
        assert_eq!(entry["untracked"], true);
        assert_eq!(entry["line_stats"], expected, "{path}: {entry}");
    }
}

#[cfg(unix)]
#[test]
fn untracked_counts_use_nested_workspace_paths_and_symbolic_link_content() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::create_dir_all(fixture.0.join("nested/deeper")).unwrap();
    fs::write(fixture.0.join("outside.txt"), "outside\n".repeat(4)).unwrap();
    fs::write(fixture.0.join("nested/deeper/new\tname\n.txt"), "one\ntwo").unwrap();
    std::os::unix::fs::symlink("../outside.txt", fixture.0.join("nested/link")).unwrap();
    let mut services = NativeServices::new(&fixture.0.join("nested")).unwrap();
    let status = services.call("git.status", &json!({}));
    let entries = status["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{status}");
    assert_eq!(entries[0]["path"], "deeper/new\tname\n.txt");
    assert_eq!(
        entries[0]["line_stats"],
        json!({"additions":2,"deletions":0})
    );
    assert_eq!(entries[1]["path"], "link");
    assert_eq!(
        entries[1]["line_stats"],
        json!({"additions":1,"deletions":0})
    );
}

#[test]
fn external_edits_refresh_untracked_line_counts() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("new.txt"), "first\n").unwrap();
    let mut services = fixture.services();
    let mut observation = observe(&mut services, "git.status", &json!({}));
    let status = services.call("git.status", &json!({}));
    assert_eq!(
        status["entries"][0]["line_stats"],
        json!({"additions":1,"deletions":0})
    );

    fs::write(fixture.0.join("new.txt"), "first\nsecond").unwrap();
    wait_for_change(&mut services, &mut observation);
    let status = services.call("git.status", &json!({}));
    assert_eq!(
        status["entries"][0]["line_stats"],
        json!({"additions":2,"deletions":0})
    );
}

#[test]
fn conflicted_files_keep_their_unmerged_status() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet", "-b", "main"]);
    fs::write(fixture.0.join("conflict.txt"), "base\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "base"]);
    git(&fixture.0, &["checkout", "--quiet", "-b", "other"]);
    fs::write(fixture.0.join("conflict.txt"), "other\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "other"]);
    git(&fixture.0, &["checkout", "--quiet", "main"]);
    fs::write(fixture.0.join("conflict.txt"), "main\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "main"]);
    let merge = Command::new("git")
        .args(["-c", "core.hooksPath=/dev/null", "merge", "other"])
        .current_dir(&fixture.0)
        .output()
        .unwrap();
    assert_eq!(merge.status.code(), Some(1));
    let mut services = fixture.services();
    let status = services.call("git.status", &json!({}));
    assert_eq!(status["entries"].as_array().unwrap().len(), 1, "{status}");
    assert_eq!(status["entries"][0]["path"], "conflict.txt");
    assert_eq!(status["entries"][0]["index"], "U");
    assert_eq!(status["entries"][0]["worktree"], "U");
    assert!(status["entries"][0]["line_stats"].is_null(), "{status}");
}

#[test]
fn changed_file_line_counts_compare_working_content_to_the_commit() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("mixed.txt"), "baseline\nkeep\n").unwrap();
    fs::write(fixture.0.join("cancelled.txt"), "baseline\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("mixed.txt"), "staged\nkeep\n").unwrap();
    fs::write(fixture.0.join("cancelled.txt"), "staged\n").unwrap();
    git(&fixture.0, &["add", "."]);
    fs::write(fixture.0.join("mixed.txt"), "baseline\nkeep\nextra\n").unwrap();
    fs::write(fixture.0.join("cancelled.txt"), "baseline\n").unwrap();
    let mut services = fixture.services();
    let handle = start(&mut services, "git.status", &json!({}));
    let status = ready(&mut services, handle);
    let entries = status["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["path"], "cancelled.txt");
    assert_eq!(entries[0]["index"], "M");
    assert_eq!(entries[0]["worktree"], "M");
    assert_eq!(
        entries[0]["line_stats"],
        json!({"additions":0,"deletions":0})
    );
    assert_eq!(entries[1]["path"], "mixed.txt");
    assert_eq!(entries[1]["index"], "M");
    assert_eq!(entries[1]["worktree"], "M");
    assert_eq!(
        entries[1]["line_stats"],
        json!({"additions":1,"deletions":0})
    );
}

#[test]
fn unborn_file_line_counts_compare_working_content_to_an_empty_tree() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "staged\n").unwrap();
    git(&fixture.0, &["add", "."]);
    fs::write(fixture.0.join("note.txt"), "first\nsecond").unwrap();
    let mut services = fixture.services();
    let handle = start(&mut services, "git.status", &json!({}));
    let status = ready(&mut services, handle);
    assert_eq!(status["entries"][0]["path"], "note.txt");
    assert_eq!(status["entries"][0]["index"], "A");
    assert_eq!(status["entries"][0]["worktree"], "M");
    assert_eq!(
        status["entries"][0]["line_stats"],
        json!({"additions":2,"deletions":0})
    );
}

#[test]
fn sha256_repositories_report_working_and_committed_line_counts() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet", "--object-format=sha256"]);
    fs::write(fixture.0.join("note.txt"), "first\nsecond\n").unwrap();
    git(&fixture.0, &["add", "."]);
    fs::write(fixture.0.join("note.txt"), "first\nsecond\nthird\n").unwrap();
    let mut services = fixture.services();
    let status = services.call("git.status", &json!({}));
    assert_eq!(
        status["entries"][0]["line_stats"],
        json!({"additions":3,"deletions":0})
    );

    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "root"]);
    let root = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    let files = services.call("git.commit-files", &json!({"commit":root}));
    assert_eq!(files["files"][0]["additions"], 3);
    assert_eq!(files["files"][0]["deletions"], 0);

    fs::write(fixture.0.join("note.txt"), "first\nthird\nfourth\n").unwrap();
    let status = services.call("git.status", &json!({}));
    assert_eq!(
        status["entries"][0]["line_stats"],
        json!({"additions":1,"deletions":1})
    );
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "change"]);
    let head = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    let files = services.call("git.commit-files", &json!({"commit":head}));
    assert_eq!(files["files"][0]["additions"], 1);
    assert_eq!(files["files"][0]["deletions"], 1);
}

#[test]
fn binary_changes_have_no_numeric_line_counts() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("binary.dat"), b"\0old").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("binary.dat"), b"\0new").unwrap();
    let mut services = fixture.services();
    let status = services.call("git.status", &json!({}));
    assert_eq!(status["entries"][0]["path"], "binary.dat");
    assert!(status["entries"][0]["line_stats"].is_null());
}

#[test]
fn renamed_and_deleted_file_line_counts_preserve_unusual_paths() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::create_dir(fixture.0.join("dir")).unwrap();
    let original = "dir/old\tname\n.txt";
    let path = "dir/new\tname\n.txt";
    fs::write(
        fixture.0.join(original),
        "old\nkeep1\nkeep2\nkeep3\nkeep4\n",
    )
    .unwrap();
    fs::write(fixture.0.join("dir/deleted.txt"), "first\nsecond\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::rename(fixture.0.join(original), fixture.0.join(path)).unwrap();
    fs::write(fixture.0.join(path), "new\nkeep1\nkeep2\nkeep3\nkeep4\n").unwrap();
    fs::remove_file(fixture.0.join("dir/deleted.txt")).unwrap();
    git(&fixture.0, &["add", "--all"]);
    let mut services = NativeServices::new(&fixture.0.join("dir")).unwrap();
    let status = services.call("git.status", &json!({}));
    let entries = status["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["path"], "deleted.txt");
    assert_eq!(
        entries[0]["line_stats"],
        json!({"additions":0,"deletions":2})
    );
    assert_eq!(entries[1]["path"], "new\tname\n.txt");
    assert_eq!(entries[1]["original_path"], "old\tname\n.txt");
    assert_eq!(
        entries[1]["line_stats"],
        json!({"additions":1,"deletions":1})
    );
}

#[test]
fn renaming_a_file_without_changing_its_content_has_zero_line_counts() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("before.txt"), "first\nsecond\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "base"]);
    fs::rename(fixture.0.join("before.txt"), fixture.0.join("after.txt")).unwrap();
    git(&fixture.0, &["add", "--all"]);
    let mut services = fixture.services();
    let status = services.call("git.status", &json!({}));
    assert_eq!(status["entries"].as_array().unwrap().len(), 1);
    assert_eq!(status["entries"][0]["path"], "after.txt");
    assert_eq!(
        status["entries"][0]["line_stats"],
        json!({"additions":0,"deletions":0})
    );
}

#[test]
fn status_lists_changed_files_before_counting_their_lines() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "old\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("note.txt"), "new\nextra\n").unwrap();
    #[cfg(target_os = "linux")]
    {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        fs::write(fixture.0.join(OsStr::from_bytes(b"raw-\xff")), "raw\n").unwrap();
    }
    let mut services = fixture.services();
    let mut probe = ReadProbe::install(&mut services, 1);
    let mut handle = services.start_query(QueryRequest::Status {}).unwrap();
    assert_eq!(
        probe.wait_for_task(&mut services, &mut handle),
        "git.status"
    );
    let progress = services.status_progress(&handle).unwrap().unwrap();
    let entries = progress.entries;
    #[cfg(target_os = "linux")]
    assert_eq!(
        progress.path_warning.as_deref(),
        Some("Skipped 1 Git entry with a non-UTF-8 path")
    );
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, "note.txt");
    assert_eq!(
        entries[0].status,
        zess_git::WorktreeEntryStatus::Tracked {
            index: zess_git::TrackedChange::Unmodified,
            worktree: zess_git::TrackedChange::Modified,
        }
    );
    assert!(entries[0].line_stats.is_none());
    assert!(services.status_progress(&handle).unwrap().is_none());
    assert!(matches!(
        services.poll_query(&mut handle).unwrap(),
        super::QueryPoll::Pending
    ));
    probe.release();
    let (scan, result) = ready_status(&mut services, handle);
    assert_eq!(scan, progress.scan);
    assert_eq!(result["path_warning"], json!(progress.path_warning));
    assert_eq!(result["entries"].as_array().unwrap().len(), 1);
    assert_eq!(result["entries"][0]["path"], entries[0].path);
    assert_eq!(result["entries"][0]["worktree"], "M");
    assert_eq!(
        result["entries"][0]["line_stats"],
        json!({"additions":2,"deletions":1})
    );
    assert_eq!(probe.count(), 1);
}

#[test]
fn an_index_notification_reuses_the_confirmed_write_but_observes_a_later_same_status_write() {
    use zess_watcher::WatchEventKind::{Create, ModifyData, Remove};

    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    let path = fixture.0.join("note.txt");
    fs::write(&path, "original\n").unwrap();
    git(&fixture.0, &["add", "note.txt"]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(&path, "internal change\n").unwrap();
    let watches = Arc::new(ManualWatches::default());
    let mut services = NativeServices::with_backends(
        &fixture.0,
        Arc::new(NativeFileSystem),
        Arc::new(SystemProcessRunner),
        watches.clone(),
    )
    .unwrap();
    let mut observation = observe(&mut services, "git.status", &json!({}));
    let mut decorations = observe(&mut services, "git.decorations", &json!({}));
    let handle = services.start_query(QueryRequest::Status {}).unwrap();
    ready_status(&mut services, handle);
    assert_eq!(staged_text(&mut services, "note.txt", None).1, "original\n");
    let entries = services.git_worktree().unwrap().entries.clone();
    let mut task = services
        .start_file_mutation(zess_git::mutation::FileMutationRequest {
            operation: zess_git::mutation::FileMutation::Stage,
            entries,
        })
        .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    let mut written = loop {
        if let Some(result) = task.poll() {
            break result
                .as_ref()
                .unwrap()
                .git_worktree
                .as_ref()
                .unwrap()
                .clone();
        }
        assert!(Instant::now() < deadline, "staging should finish");
        thread::yield_now();
    };
    assert_eq!(written.entries[0].status.porcelain_codes(), ("M", " "));
    assert_eq!(
        staged_text(&mut services, "note.txt", None).1,
        "internal change\n"
    );
    services
        .observe_git_write(&mut written, Some(&["note.txt".into()]))
        .unwrap();
    let metadata = fixture.0.join(".git");
    watches.file_event(metadata.join("objects/1a/tmp_obj_created"), Create);
    watches.file_event(metadata.join("objects/1a/new_blob"), Create);
    watches.file_event(metadata.join("zess-index-private/index"), Remove);
    watches.file_event(metadata.join("index"), ModifyData);
    wait_for_change(&mut services, &mut decorations);
    let result = services.call("git.decorations", &json!({}));
    assert_eq!(result["entries"][0]["staging_status"], "staged", "{result}");
    loop {
        services.poll_changes().unwrap();
        let current = services.git_worktree().unwrap();
        assert_eq!(current.scan, written.scan);
        assert!(
            !observation.changed(),
            "the covered Index event should not rescan Git status"
        );
        if current.line_counts == zess_git::GitLineCountPhase::Complete {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "counts should finish for the written scan"
        );
        thread::yield_now();
    }

    fs::write(&path, "external change on the same path\n").unwrap();
    git(&fixture.0, &["add", "note.txt"]);
    watches.file_event(metadata.join("index"), ModifyData);
    wait_for_change(&mut services, &mut observation);
    let handle = services.start_query(QueryRequest::Status {}).unwrap();
    let (scan, status) = ready_status(&mut services, handle);
    assert!(scan > written.scan);
    assert_eq!(status["entries"][0]["index"], "M");
    assert_eq!(status["entries"][0]["worktree"], " ");
    for relative in ["HEAD", "refs/heads/main", "objects/info/alternates"] {
        watches.file_event(metadata.join(relative), ModifyData);
        wait_for_change(&mut services, &mut observation);
    }
}

#[test]
fn cancelling_status_releases_its_unpublished_file_list() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("new.txt"), "new\n").unwrap();
    let mut services = fixture.services();
    let mut probe = ReadProbe::install(&mut services, 1);
    let mut handle = services.start_query(QueryRequest::Status {}).unwrap();
    probe.wait_for_task(&mut services, &mut handle);
    drop(handle);
    assert_eq!(services.call("service.stats", &json!({}))["jobs"], 0);
    probe.release();
}

#[test]
fn git_lock_files_notify_status_observers_only_when_published_to_metadata() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "old").unwrap();
    git(&fixture.0, &["init", "--quiet"]);
    let mut services = fixture.services();
    let mut observation = observe(&mut services, "git.status", &json!({}));
    let _preview = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    assert_eq!(
        services.call("fs.preview", &json!({"path":"note.txt"}))["text"],
        "old"
    );

    fs::write(fixture.0.join(".git/index.lock"), "index").unwrap();
    let deadline = Instant::now() + Duration::from_millis(150);
    while Instant::now() < deadline {
        services.poll_changes().unwrap();
        assert!(!observation.changed());
        thread::sleep(Duration::from_millis(5));
    }

    fs::rename(
        fixture.0.join(".git/index.lock"),
        fixture.0.join(".git/index"),
    )
    .unwrap();
    wait_for_change(&mut services, &mut observation);
    assert_eq!(
        services.call("service.stats", &json!({}))["cached_paths"],
        1
    );
}

#[test]
fn ignore_rules_above_the_repository_notify_directory_observers_but_not_git_status() {
    let fixture = Fixture::new();
    let repository = fixture.0.join("repository");
    let directory = repository.join("subdir");
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("ignored-later.txt"), "generated").unwrap();
    fs::write(directory.join("visible.txt"), "visible").unwrap();
    git(&repository, &["init", "--quiet"]);
    let mut services = NativeServices::new(&directory).unwrap();
    let mut preview = observe(&mut services, "fs.preview", &json!({"path":""}));
    let mut status = observe(&mut services, "git.status", &json!({}));
    assert_eq!(
        names(&services.call("fs.preview", &json!({"path":""}))),
        ["ignored-later.txt", "visible.txt"]
    );

    fs::write(fixture.0.join(".gitignore"), "ignored-later.txt\n").unwrap();
    wait_for_change(&mut services, &mut preview);
    assert!(!status.changed());
    assert_eq!(
        names(&services.call("fs.preview", &json!({"path":""}))),
        ["visible.txt"]
    );
    assert_eq!(
        services.call("git.status", &json!({}))["entries"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    fs::write(repository.join(".gitignore"), "visible.txt\n").unwrap();
    wait_for_change(&mut services, &mut status);
    wait_for_change(&mut services, &mut preview);
    assert!(names(&services.call("fs.preview", &json!({"path":""}))).is_empty());
    let entries = services.call("git.status", &json!({}));
    assert_eq!(entries["entries"].as_array().unwrap().len(), 1);
    assert_eq!(entries["entries"][0]["path"], "ignored-later.txt");
}

#[test]
fn external_worktree_commits_notify_status_observers_opened_in_a_subdirectory() {
    let fixture = Fixture::new();
    let repository = fixture.0.join("repository");
    let linked = fixture.0.join("linked");
    fs::create_dir_all(repository.join("folder")).unwrap();
    fs::write(repository.join("folder/note.txt"), "text").unwrap();
    git(&repository, &["init", "--quiet"]);
    git(&repository, &["add", "."]);
    git(&repository, &["commit", "--quiet", "-m", "baseline"]);
    git(
        &repository,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked",
            linked.to_str().unwrap(),
        ],
    );
    let mut services = NativeServices::new(&linked.join("folder")).unwrap();
    let mut observation = observe(&mut services, "git.status", &json!({}));
    let _preview = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    assert_eq!(
        services.call("fs.preview", &json!({"path":"note.txt"}))["text"],
        "text"
    );

    git(
        &linked,
        &["commit", "--quiet", "--allow-empty", "-m", "external"],
    );
    wait_for_change(&mut services, &mut observation);
    assert_eq!(
        services.call("service.stats", &json!({}))["cached_paths"],
        1
    );
}

#[test]
fn reading_files_and_git_status_does_not_trigger_filesystem_invalidation() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "text").unwrap();
    git(&fixture.0, &["init", "--quiet"]);
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    let mut services = fixture.services();
    let mut observation = observe(&mut services, "git.status", &json!({}));
    let mut preview = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    fs::write(fixture.0.join("note.txt"), "text").unwrap();
    wait_for_change(&mut services, &mut observation);
    wait_for_change(&mut services, &mut preview);
    let settled = Instant::now() + Duration::from_millis(150);
    while Instant::now() < settled {
        services.poll_changes().unwrap();
        observation.changed();
        observation.acknowledge();
        preview.changed();
        preview.acknowledge();
        thread::sleep(Duration::from_millis(5));
    }
    let index = fixture.0.join(".git/index");
    let index_contents = fs::read(&index).unwrap();
    let index_modified = fs::metadata(&index).unwrap().modified().unwrap();

    let deadline = Instant::now() + Duration::from_millis(250);

    while Instant::now() < deadline {
        assert!(services.call("git.status", &json!({}))["error"].is_null());
        assert_eq!(
            services.call("fs.preview", &json!({"path":"note.txt"}))["text"],
            "text"
        );
        services.poll_changes().unwrap();
        assert!(!observation.changed());
        assert!(!preview.changed());
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(fs::read(&index).unwrap(), index_contents);
    assert_eq!(
        fs::metadata(index).unwrap().modified().unwrap(),
        index_modified
    );
}
