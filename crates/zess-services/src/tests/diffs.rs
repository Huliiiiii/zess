use super::*;

#[test]
fn status_rename_settings_override_diff_rename_settings() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("before.txt"), "old\nkeep1\nkeep2\nkeep3\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "base"]);
    fs::rename(fixture.0.join("before.txt"), fixture.0.join("after.txt")).unwrap();
    fs::write(fixture.0.join("after.txt"), "new\nkeep1\nkeep2\nkeep3\n").unwrap();
    git(&fixture.0, &["add", "--all"]);
    git(&fixture.0, &["config", "diff.renames", "false"]);
    git(&fixture.0, &["config", "status.renames", "true"]);
    let mut services = fixture.services();
    let status = services.call("git.status", &json!({}));
    assert_eq!(status["entries"].as_array().unwrap().len(), 1);
    assert_eq!(status["entries"][0]["path"], "after.txt");
    assert_eq!(status["entries"][0]["original_path"], "before.txt");
    assert_eq!(status["entries"][0]["index"], "R");
    assert_eq!(status["entries"][0]["worktree"], " ");

    git(&fixture.0, &["config", "diff.renames", "true"]);
    git(&fixture.0, &["config", "status.renames", "false"]);
    let status = services.call("git.status", &json!({}));
    let entries = status["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{status}");
    assert_eq!(entries[0]["path"], "after.txt");
    assert_eq!(entries[0]["index"], "A");
    assert_eq!(entries[1]["path"], "before.txt");
    assert_eq!(entries[1]["index"], "D");
    assert!(entries.iter().all(|entry| entry["original_path"].is_null()));
}

#[test]
fn status_copy_settings_override_disabled_diff_rewrites() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    let content = "one\ntwo\nthree\nfour\nfive\nsix\n";
    fs::write(fixture.0.join("source.txt"), content).unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "base"]);
    fs::write(fixture.0.join("copy.txt"), content).unwrap();
    fs::write(fixture.0.join("source.txt"), format!("{content}seven\n")).unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["config", "diff.renames", "false"]);
    git(&fixture.0, &["config", "status.renames", "copies"]);
    let mut services = fixture.services();
    let status = services.call("git.status", &json!({}));
    let entries = status["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{status}");
    assert_eq!(entries[0]["path"], "copy.txt");
    assert_eq!(entries[0]["index"], "C");
    assert_eq!(entries[0]["original_path"], "source.txt");
    assert_eq!(entries[1]["path"], "source.txt");
    assert_eq!(entries[1]["index"], "M");
}

#[test]
fn git_diffs_ignore_non_string_original_paths() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "old\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("note.txt"), "new\n").unwrap();
    let mut services = fixture.services();

    for original in [Value::Null, json!(false), json!({"path":"unused"})] {
        let argument = json!({"path":"note.txt", "original_path":original, "unused":true});
        let diff = services.call("git.diff", &argument);
        assert_eq!(diff["path"], "note.txt");
        assert_eq!(
            hunk_lines(diff["text"].as_str().unwrap()),
            ["@@ -1 +1 @@", "-old", "+new"]
        );
        let handle = start(&mut services, "git.diff", &argument);
        let diff = ready(&mut services, handle);
        assert_eq!(diff["path"], "note.txt");
        assert_eq!(
            hunk_lines(diff["text"].as_str().unwrap()),
            ["@@ -1 +1 @@", "-old", "+new"]
        );
    }
}

#[test]
fn git_diff_reads_reject_unknown_sides_that_watches_ignore() {
    let fixture = Fixture::new();
    let mut services = fixture.services();
    let argument = json!({"path":"note.txt", "side":"both"});
    assert_eq!(
        services.call("git.diff", &argument)["error"],
        "unknown variant `both`, expected `staged` or `unstaged`"
    );
    let background = services.call(
        "job.start",
        &json!({"operation":"git.diff", "argument":argument}),
    );
    assert_eq!(
        background["error"],
        "unknown variant `both`, expected `staged` or `unstaged`"
    );
    let _watch = observe(
        &mut services,
        "git.diff",
        &json!({"path":"note.txt", "side":"both"}),
    );
}

#[test]
fn diff_files_keep_requested_order_and_include_untracked_contents() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("tracked.txt"), "baseline\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("tracked.txt"), "changed\n").unwrap();
    fs::write(fixture.0.join("new\tfile.txt"), "untracked\n").unwrap();
    let mut services = fixture.services();
    let source = json!({"kind":"changes", "side":"unstaged"});
    let files = json!([
        {"path":"new\tfile.txt", "original_path":null},
        {"path":"tracked.txt", "original_path":null}
    ]);
    let handle = start(
        &mut services,
        "git.diff-files",
        &json!({"source":source, "files":files}),
    );
    let result = ready(&mut services, handle);
    assert_eq!(result["kind"], "git_diff");
    assert_eq!(result["diff"]["source"], source);
    let diffs = result["diff"]["files"].as_array().unwrap();
    assert_eq!(diffs.len(), 2);
    for index in 0..diffs.len() {
        assert_eq!(diffs[index]["target"], files[index]);
    }
    assert_eq!(
        hunk_lines(diffs[0]["raw"].as_str().unwrap()),
        ["@@ -0,0 +1 @@", "+untracked"]
    );
    assert_eq!(
        hunk_lines(diffs[1]["raw"].as_str().unwrap()),
        ["@@ -1 +1 @@", "-baseline", "+changed"]
    );
}

#[test]
fn native_diff_files_bypass_configured_external_renderers() {
    use zess_git::{DiffSide, DiffSource, DiffTarget};

    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "old\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("note.txt"), "new\n").unwrap();
    fs::write(
        fixture.0.join("renderer.sh"),
        "touch external-started\nprintf 'external\\n'\n",
    )
    .unwrap();
    git(&fixture.0, &["config", "diff.external", "sh ./renderer.sh"]);

    let mut services = fixture.services();
    let mut task = services
        .start_query(super::QueryRequest::DiffFiles {
            source: DiffSource::Changes {
                side: DiffSide::Unstaged,
            },
            files: vec![DiffTarget {
                path: "note.txt".into(),
                original_path: None,
            }],
            render: None,
        })
        .unwrap();
    let super::QueryResult::GitDiff { diff } = ready_query(&mut services, &mut task) else {
        panic!("native diff-files query should return a Git diff");
    };

    assert!(diff.commit_parent.is_none());
    assert!(diff.files[0].rendered.is_none());
    assert!(diff.files[0].raw.contains("-old\n+new\n"));
    assert!(!fixture.0.join("external-started").exists());
}

#[test]
fn native_commit_diff_files_return_the_first_parent_used_by_the_patch() {
    use zess_git::{DiffSource, DiffTarget};

    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "old\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("note.txt"), "new\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "change"]);
    let mut services = fixture.services();
    let log = services.call("git.log", &json!({}));
    let commit = log["commits"][0]["oid"].as_str().unwrap();
    let parent = log["commits"][1]["oid"].as_str().unwrap();
    let mut task = services
        .start_query(super::QueryRequest::DiffFiles {
            source: DiffSource::Commit {
                commit: commit.into(),
            },
            files: vec![DiffTarget {
                path: "note.txt".into(),
                original_path: None,
            }],
            render: None,
        })
        .unwrap();
    let super::QueryResult::GitDiff { diff } = ready_query(&mut services, &mut task) else {
        panic!("native commit diff-files query should return a Git diff");
    };

    assert_eq!(diff.commit_parent.as_deref(), Some(parent));
    assert!(diff.files[0].raw.contains("-old\n+new\n"));
}

#[test]
fn changing_diff_attributes_refreshes_the_configured_rendering() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "raw-old\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("note.txt"), "raw-new\n").unwrap();
    git(&fixture.0, &["config", "diff.external", ""]);
    git(&fixture.0, &["config", "pager.diff", "false"]);
    git(
        &fixture.0,
        &["config", "diff.converted.textconv", "sed s/raw/converted/g"],
    );
    let argument = json!({
        "source":{"kind":"changes", "side":"unstaged"},
        "files":[{"path":"note.txt", "original_path":null}],
    });
    let mut services = fixture.services();
    let mut observation = observe(&mut services, "git.diff-files", &argument);
    let before = services.call("git.diff-files", &argument);
    assert!(before["diff"]["files"][0]["rendered"].is_null());
    fs::write(
        fixture.0.join(".gitattributes"),
        "note.txt diff=converted\n",
    )
    .unwrap();
    wait_for_change(&mut services, &mut observation);
    let after = services.call("git.diff-files", &argument);
    assert_eq!(
        after["diff"]["files"][0]["raw"],
        before["diff"]["files"][0]["raw"]
    );
    let rendered = after["diff"]["files"][0]["rendered"]["text"]
        .as_str()
        .unwrap();
    let lines = zess_ui::AnsiText::parse(rendered)
        .rows
        .into_iter()
        .map(|row| {
            row.spans
                .into_iter()
                .map(|span| span.text)
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    assert!(lines.iter().any(|line| line == "-converted-old"));
    assert!(lines.iter().any(|line| line == "+converted-new"));
}

#[test]
fn commit_diff_files_preserve_rename_targets_without_filesystem_watches() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("old.txt"), "baseline\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    git(&fixture.0, &["mv", "old.txt", "renamed.txt"]);
    fs::write(fixture.0.join("added.txt"), "historical\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "rename and add"]);
    let mut services = fixture.services();
    let oid = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    fs::write(fixture.0.join("renamed.txt"), "working tree\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("missing", fixture.0.join("old.txt")).unwrap();
    let source = json!({"kind":"commit", "commit":oid});
    let files = json!([
        {"path":"renamed.txt", "original_path":"old.txt"},
        {"path":"added.txt", "original_path":null}
    ]);
    let request = json!({"source":source, "files":files});
    let _observation = observe(&mut services, "git.diff-files", &request);
    assert_eq!(
        services.call("service.stats", &json!({}))["watched_paths"],
        0
    );
    let handle = start(&mut services, "git.diff-files", &request);
    let result = ready(&mut services, handle);
    assert_eq!(result["diff"]["source"], source);
    assert!(result["diff"].get("commit_parent").is_none());
    let diffs = result["diff"]["files"].as_array().unwrap();
    assert_eq!(diffs.len(), 2);
    assert_eq!(diffs[0]["target"], files[0]);
    let rename = diffs[0]["raw"].as_str().unwrap();
    assert!(rename.lines().any(|line| line == "rename from old.txt"));
    assert!(rename.lines().any(|line| line == "rename to renamed.txt"));
    assert!(!rename.contains("working tree"));
    assert_eq!(diffs[1]["target"], files[1]);
    assert_eq!(
        hunk_lines(diffs[1]["raw"].as_str().unwrap()),
        ["@@ -0,0 +1 @@", "+historical"]
    );
}

#[test]
fn diff_files_observe_all_targets_original_paths_and_index_changes() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    for path in ["old.txt", "other.txt"] {
        fs::write(fixture.0.join(path), "baseline\n").unwrap();
    }
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    git(&fixture.0, &["mv", "old.txt", "renamed.txt"]);
    let mut services = fixture.services();
    let request = json!({
        "source":{"kind":"changes", "side":"unstaged"},
        "files":[
            {"path":"renamed.txt", "original_path":"old.txt"},
            {"path":"other.txt", "original_path":null}
        ]
    });
    let mut observation = observe(&mut services, "git.diff-files", &request);
    for path in ["renamed.txt", "other.txt", "old.txt"] {
        fs::write(fixture.0.join(path), "changed\n").unwrap();
        wait_for_change(&mut services, &mut observation);
    }
    git(&fixture.0, &["add", "."]);
    wait_for_change(&mut services, &mut observation);
    drop(observation);
    let deadline = Instant::now() + TIMEOUT;
    while services.call("service.stats", &json!({}))["watched_paths"] != 0 {
        services.poll_changes().unwrap();
        assert!(Instant::now() < deadline, "diff watches were not released");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn asynchronous_diff_renderers_receive_the_requested_view_width() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "old\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("note.txt"), "new\n").unwrap();
    fs::write(
        fixture.0.join("renderer.sh"),
        "printf 'external:%s:%s\\n' \"$COLUMNS\" \"$DFT_WIDTH\"\n",
    )
    .unwrap();
    git(&fixture.0, &["config", "diff.external", "sh ./renderer.sh"]);
    git(&fixture.0, &["config", "pager.diff", "false"]);
    let mut services = fixture.services();
    let request = |width| {
        json!({
            "source":{"kind":"changes", "side":"unstaged"},
            "files":[{"path":"note.txt", "original_path":null}],
            "render":{"width":width},
        })
    };
    let narrow = start(&mut services, "git.diff-files", &request(44));
    let wide = start(&mut services, "git.diff-files", &request(120));
    let narrow = ready(&mut services, narrow);
    let wide = ready(&mut services, wide);
    for (result, expected) in [(&narrow, "external:44:44\n"), (&wide, "external:120:120\n")] {
        assert_eq!(result["diff"]["files"][0]["rendered"]["text"], expected);
    }
    assert_eq!(
        narrow["diff"]["files"][0]["raw"],
        wide["diff"]["files"][0]["raw"]
    );
    assert!(
        wide["diff"]["files"][0]["raw"]
            .as_str()
            .unwrap()
            .contains("-old\n+new\n")
    );
}

#[test]
fn zero_diff_width_is_rejected() {
    let fixture = Fixture::new();
    let mut services = fixture.services();
    let result = services.call(
        "git.diff-files",
        &json!({
            "source":{"kind":"changes", "side":"unstaged"},
            "files":[],
            "render":{"width":0},
        }),
    );
    assert_eq!(result["error"], "diff width must be positive");
}

#[test]
fn an_explicit_diff_pager_replaces_the_configured_external_renderer() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "old\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("note.txt"), "new\n").unwrap();
    fs::write(
        fixture.0.join("renderer.sh"),
        "touch external-started\nprintf 'external\\n'\n",
    )
    .unwrap();
    git(&fixture.0, &["config", "diff.external", "sh ./renderer.sh"]);
    git(&fixture.0, &["config", "pager.diff", "false"]);
    let mut services = fixture.services();
    let mut request = json!({
        "source":{"kind":"changes", "side":"unstaged"},
        "files":[{"path":"note.txt", "original_path":null}],
        "render":{"width":120, "pager":{"program":"sh", "args":["-c", "printf 'override:%s\\n' \"$COLUMNS\"; cat"]}},
    });
    let rendered = services.call("git.diff-files", &request);
    let file = &rendered["diff"]["files"][0];
    let raw = file["raw"].as_str().unwrap();
    assert_eq!(file["rendered"]["text"], format!("override:120\n{raw}"));
    assert!(!fixture.0.join("external-started").exists());
    request["render"]["pager"] = json!({"program":"cat", "args":[]});
    let plain = services.call("git.diff-files", &request);
    assert_eq!(plain["diff"]["files"][0]["rendered"]["text"], raw);
    assert_eq!(plain["diff"]["files"][0]["raw"], raw);
    assert!(!fixture.0.join("external-started").exists());
    request["render"]["pager"] = serde_json::Value::Null;
    let automatic = services.call("git.diff-files", &request);
    assert_eq!(
        automatic["diff"]["files"][0]["rendered"]["text"],
        "external\n"
    );
    assert_eq!(automatic["diff"]["files"][0]["raw"], raw);
    assert!(fixture.0.join("external-started").exists());
}

#[test]
fn empty_diff_pager_commands_are_rejected() {
    let fixture = Fixture::new();
    let mut services = fixture.services();
    for pager in ["", " \n "] {
        let result = services.call(
            "git.diff-files",
            &json!({
                "source":{"kind":"changes", "side":"unstaged"},
                "files":[],
                "render":{"pager":{"program":pager, "args":[]}},
            }),
        );
        assert_eq!(result["error"], "diff pager program must not be empty");
    }
}

#[test]
fn live_and_historical_previews_distinguish_images_from_text() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    let text_files = [
        ("cars.txt", "BMW is a car manufacturer.\n"),
        ("notes.PNG", "This is plain text.\n"),
        ("gif-notes.txt", "GIF89a is a format version.\n"),
        (
            "diagram.svg",
            "<!-- <svg/> -->\n<document><svg/></document>\n",
        ),
    ];
    // A 1×1, 24-bit BMP with a single red pixel and one padding byte.
    let bitmap = b"BM\x3a\0\0\0\0\0\0\0\x36\0\0\0\
        \x28\0\0\0\x01\0\0\0\x01\0\0\0\x01\0\x18\0\0\0\0\0\x04\0\0\0\
        \0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\xff\0";
    let svg = br#"<?xml version="1.0"?>
        <!-- caption -->
        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1">
            <rect width="1" height="1"/>
        </svg>"#;
    let images = [
        ("bitmap.data", bitmap.as_slice()),
        ("icon.SVG", svg.as_slice()),
    ];

    for (path, contents) in text_files {
        fs::write(fixture.0.join(path), contents).unwrap();
    }
    for (path, contents) in images {
        fs::write(fixture.0.join(path), contents).unwrap();
    }
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "preview samples"]);
    let mut services = fixture.services();
    let oid = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();

    for (path, contents) in text_files {
        let live = services.call("fs.preview", &json!({"path":path}));
        assert_eq!(live["kind"], "text", "{path}: {live}");
        assert_eq!(live["text"], contents);
        let historical = services.call("git.blob", &json!({"commit":oid,"path":path}));
        assert_eq!(historical["kind"], "snapshot", "{path}: {historical}");
        assert_eq!(historical["snapshot"]["text"], contents);
    }
    for (path, _) in images {
        let live = services.call("fs.preview", &json!({"path":path}));
        let historical = services.call("git.blob", &json!({"commit":oid,"path":path}));
        for result in [live, historical] {
            assert_eq!(result["kind"], "unsupported", "{path}: {result}");
            assert_eq!(result["message"], "Image preview is not implemented");
        }
    }
}

#[test]
fn historical_previews_read_commit_objects_instead_of_working_files() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    let path = "note\nname.txt";
    fs::write(fixture.0.join(path), "original snapshot\n").unwrap();
    git(&fixture.0, &["add", "--", path]);
    git(&fixture.0, &["commit", "--quiet", "-m", "initial\n\nbody"]);
    let mut services = fixture.services();
    let log = services.call("git.log", &json!({}));
    let oid = log["commits"][0]["oid"].as_str().unwrap().to_owned();
    assert_eq!(log["commits"][0]["message"], "initial\n\nbody\n");
    let files = services.call("git.commit-files", &json!({"commit":oid}));
    assert_eq!(files["files"][0]["path"], path);
    assert_eq!(files["files"][0]["status"], "A");
    fs::remove_file(fixture.0.join(path)).unwrap();
    git(&fixture.0, &["add", "--", path]);
    git(&fixture.0, &["commit", "--quiet", "-m", "delete"]);
    let snapshot = services.call("git.blob", &json!({"commit":oid,"path":path}));
    assert_eq!(snapshot["kind"], "snapshot");
    assert_eq!(snapshot["snapshot"]["text"], "original snapshot\n");
    assert_eq!(snapshot["snapshot"]["id"]["commit"], oid);
    let head = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    let files = services.call("git.commit-files", &json!({"commit":head}));
    assert_eq!(files["files"][0]["status"], "D");
    assert_eq!(files["files"][0]["additions"], 0);
    assert_eq!(files["files"][0]["deletions"], 1);
    let absent = services.call("git.blob", &json!({"commit":head,"path":path}));
    assert_eq!(absent["kind"], "unsupported");
    assert!(!fixture.0.join(path).exists());
}

#[test]
fn historical_previews_resolve_paths_relative_to_a_nested_workspace() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet", "--object-format=sha256"]);
    fs::create_dir(fixture.0.join("nested")).unwrap();
    let path = "note\tname\n.txt";
    fs::write(fixture.0.join("nested").join(path), "historical content\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "base"]);
    let mut services = NativeServices::new(&fixture.0.join("nested")).unwrap();
    let oid = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    fs::remove_file(fixture.0.join("nested").join(path)).unwrap();
    let snapshot = services.call("git.blob", &json!({"commit":oid, "path":path}));
    assert_eq!(snapshot["kind"], "snapshot", "{snapshot}");
    assert_eq!(snapshot["snapshot"]["text"], "historical content\n");
    assert_eq!(snapshot["snapshot"]["id"]["path"], path);
    assert_eq!(
        snapshot["snapshot"]["id"]["repository"],
        fixture.0.to_str().unwrap()
    );
    assert_eq!(snapshot["snapshot"]["id"]["commit"], oid);
    assert_eq!(
        snapshot["snapshot"]["id"]["blob"].as_str().unwrap().len(),
        64
    );
}

#[test]
fn historical_previews_read_objects_from_a_linked_worktree() {
    let fixture = Fixture::new();
    let repository = fixture.0.join("repository");
    let linked = fixture.0.join("linked");
    fs::create_dir(&repository).unwrap();
    git(&repository, &["init", "--quiet", "--object-format=sha256"]);
    fs::write(repository.join("note.txt"), "original\n").unwrap();
    git(&repository, &["add", "."]);
    git(&repository, &["commit", "--quiet", "-m", "base"]);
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
    fs::write(linked.join("note.txt"), "linked\n").unwrap();
    git(&linked, &["add", "."]);
    git(&linked, &["commit", "--quiet", "-m", "linked"]);
    let mut services = NativeServices::new(&linked).unwrap();
    let log = services.call("git.log", &json!({}));
    let oid = log["commits"][0]["oid"].as_str().unwrap();
    let snapshot = services.call("git.blob", &json!({"commit":oid,"path":"note.txt"}));
    assert_eq!(snapshot["kind"], "snapshot", "{snapshot}");
    assert_eq!(snapshot["snapshot"]["text"], "linked\n");
    assert_eq!(
        snapshot["snapshot"]["id"]["repository"],
        linked.to_str().unwrap()
    );
    let files = services.call("git.commit-files", &json!({"commit":oid}));
    assert_eq!(files["files"][0]["additions"], 1, "{files}");
    assert_eq!(files["files"][0]["deletions"], 1);
}

#[cfg(unix)]
#[test]
fn historical_previews_reject_binary_large_and_symbolic_link_objects() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("binary.dat"), b"\0binary").unwrap();
    fs::write(fixture.0.join("large.txt"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
    std::os::unix::fs::symlink("binary.dat", fixture.0.join("link")).unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "objects"]);
    let mut services = fixture.services();
    let oid = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    for (path, message) in [
        ("binary.dat", "Binary preview is not implemented"),
        (
            "large.txt",
            "Historical file exceeds the preview size limit",
        ),
        ("link", "Preview unavailable for this Git object"),
    ] {
        let preview = services.call("git.blob", &json!({"commit":oid,"path":path}));
        assert_eq!(preview["kind"], "unsupported", "{preview}");
        assert_eq!(preview["message"], message);
    }
}

#[test]
fn historical_textconv_only_affects_the_configured_rendering_of_binary_files() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    git(&fixture.0, &["config", "diff.external", ""]);
    git(&fixture.0, &["config", "diff.converted.binary", "true"]);
    git(
        &fixture.0,
        &["config", "diff.converted.textconv", "sed s/raw/converted/g"],
    );
    git(&fixture.0, &["config", "pager.diff", "false"]);
    fs::write(fixture.0.join(".gitattributes"), "*.dat diff=converted\n").unwrap();
    fs::write(
        fixture.0.join("old.dat"),
        "raw-old\ncommon\ncommon\ncommon\n",
    )
    .unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "before"]);
    fs::rename(fixture.0.join("old.dat"), fixture.0.join("new.dat")).unwrap();
    fs::write(
        fixture.0.join("new.dat"),
        "raw-new\ncommon\ncommon\ncommon\n",
    )
    .unwrap();
    git(&fixture.0, &["add", "--all"]);
    git(&fixture.0, &["commit", "--quiet", "-m", "after"]);
    let mut services = fixture.services();
    let oid = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    let files = services.call("git.commit-files", &json!({"commit":oid}));
    assert_eq!(
        files["files"],
        json!([
            {"path":"new.dat","status":"A","original_path":null,"additions":null,"deletions":null},
            {"path":"old.dat","status":"D","original_path":null,"additions":null,"deletions":null},
        ])
    );
    let query = json!({
        "source":{"kind":"commit", "commit":oid},
        "files":[{"path":"new.dat", "original_path":null}],
    });
    let diff = services.call("git.diff-files", &query);
    let file = &diff["diff"]["files"][0];
    assert!(
        file["raw"]
            .as_str()
            .unwrap()
            .ends_with("Binary files /dev/null and b/new.dat differ\n")
    );
    let rendered = file["rendered"]["text"].as_str().unwrap();
    assert!(rendered.contains("converted-new"), "{rendered:?}");
}

#[test]
fn root_commit_files_distinguish_text_line_counts_from_binary_files() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("text.txt"), "first\nsecond\n").unwrap();
    fs::write(fixture.0.join("binary.dat"), [0, 1, 2]).unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "root"]);
    let mut services = fixture.services();
    let oid = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    let files = services.call("git.commit-files", &json!({"commit":oid}));
    assert_eq!(files["files"].as_array().unwrap().len(), 2);
    assert_eq!(files["files"][0]["path"], "binary.dat");
    assert_eq!(files["files"][0]["status"], "A");
    assert!(files["files"][0]["additions"].is_null());
    assert!(files["files"][0]["deletions"].is_null());
    assert_eq!(files["files"][1]["path"], "text.txt");
    assert_eq!(files["files"][1]["additions"], 2);
    assert_eq!(files["files"][1]["deletions"], 0);
}

#[test]
fn commit_files_include_line_counts_in_a_partial_clone_with_local_objects() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "historical\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "root"]);
    git(&fixture.0, &["config", "core.repositoryformatversion", "1"]);
    git(&fixture.0, &["config", "extensions.partialClone", "origin"]);
    let mut services = fixture.services();
    let oid = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    let files = services.call("git.commit-files", &json!({"commit":oid}));
    assert_eq!(files["files"][0]["path"], "note.txt", "{files}");
    assert_eq!(files["files"][0]["status"], "A");
    assert_eq!(files["files"][0]["additions"], 1);
    assert_eq!(files["files"][0]["deletions"], 0);
    assert!(files.get("line_count_error").is_none(), "{files}");
    let blob = services.call("git.blob", &json!({"commit":oid, "path":"note.txt"}));
    assert_eq!(blob["snapshot"]["text"], "historical\n", "{blob}");
}

#[test]
fn commit_line_counts_are_relative_to_the_workspace() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::create_dir(fixture.0.join("nested")).unwrap();
    fs::write(fixture.0.join("nested/note.txt"), "first\nsecond\n").unwrap();
    fs::write(fixture.0.join("outside.txt"), "outside\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "root"]);
    let mut services = NativeServices::new(&fixture.0.join("nested")).unwrap();
    let oid = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    let files = services.call("git.commit-files", &json!({"commit":oid}));
    assert_eq!(files["files"].as_array().unwrap().len(), 1);
    assert_eq!(files["files"][0]["path"], "note.txt");
    assert_eq!(files["files"][0]["additions"], 2);
    assert_eq!(files["files"][0]["deletions"], 0);
}

#[test]
fn root_commit_diffs_compare_against_an_empty_tree() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("text.txt"), "first\nsecond\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "root"]);
    let mut services = fixture.services();
    let oid = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    let handle = start(
        &mut services,
        "git.commit-diff",
        &json!({"commit":oid, "path":"text.txt", "unused":true}),
    );
    let patch = ready(&mut services, handle);
    let text = patch["text"].as_str().unwrap();
    assert_eq!(patch["path"], "text.txt");
    assert_eq!(
        text.lines().take(2).collect::<Vec<_>>(),
        ["diff --git a/text.txt b/text.txt", "new file mode 100644"]
    );
    assert_eq!(hunk_lines(text), ["@@ -0,0 +1,2 @@", "+first", "+second"]);
}

#[test]
fn renamed_commit_files_preserve_paths_and_line_counts() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    let original = "old\tname\n.txt";
    let path = "new\tname\n.txt";
    fs::write(
        fixture.0.join(original),
        "old\nkeep1\nkeep2\nkeep3\nkeep4\nkeep5\n",
    )
    .unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "base"]);
    fs::rename(fixture.0.join(original), fixture.0.join(path)).unwrap();
    fs::write(
        fixture.0.join(path),
        "new\nkeep1\nkeep2\nkeep3\nkeep4\nkeep5\n",
    )
    .unwrap();
    git(&fixture.0, &["add", "--all"]);
    git(&fixture.0, &["commit", "--quiet", "-m", "rename"]);
    let mut services = fixture.services();
    let oid = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    let handle = start(&mut services, "git.commit-files", &json!({"commit":oid}));
    let files = ready(&mut services, handle);
    assert_eq!(files["files"].as_array().unwrap().len(), 1);
    assert_eq!(files["files"][0]["path"], path);
    assert_eq!(files["files"][0]["original_path"], original);
    let name_status = Command::new("git")
        .args(["diff", "--name-status", "-M", "-z", "HEAD^", "HEAD"])
        .current_dir(&fixture.0)
        .output()
        .unwrap();
    assert!(name_status.status.success());
    let code = name_status.stdout.split(|&byte| byte == 0).next().unwrap();
    assert_eq!(code.len(), 4);
    assert_eq!(code[0], b'R');
    assert_eq!(
        files["files"][0]["status"],
        std::str::from_utf8(code).unwrap()
    );
    assert_eq!(files["files"][0]["additions"], 1);
    assert_eq!(files["files"][0]["deletions"], 1);
    let requested = format!("./{path}");
    let commit_patch = services.call(
        "git.commit-diff",
        &json!({"commit":oid, "path":requested, "original_path":format!("./{original}")}),
    );
    let text = commit_patch["text"].as_str().unwrap();
    assert_eq!(commit_patch["path"], requested);
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("rename "))
            .collect::<Vec<_>>(),
        [
            "rename from \"old\\tname\\n.txt\"",
            "rename to \"new\\tname\\n.txt\""
        ],
    );
    assert_eq!(
        hunk_lines(text),
        [
            "@@ -1,4 +1,4 @@",
            "-old",
            "+new",
            " keep1",
            " keep2",
            " keep3"
        ]
    );
}

#[test]
fn commit_line_counts_follow_git_when_the_rename_limit_splits_moves_into_adds_and_deletes() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    git(&fixture.0, &["config", "diff.renameLimit", "1"]);
    for name in ["a", "b"] {
        fs::write(fixture.0.join(name), format!("{name}\nkeep\nkeep\n")).unwrap();
    }
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "base"]);
    for (old, new) in [("a", "c"), ("b", "d")] {
        fs::remove_file(fixture.0.join(old)).unwrap();
        fs::write(fixture.0.join(new), format!("{old}\nkeep\nkeep\nnew\n")).unwrap();
    }
    git(&fixture.0, &["add", "--all"]);
    git(&fixture.0, &["commit", "--quiet", "-m", "moves"]);

    let mut services = fixture.services();
    let oid = services.call("git.log", &json!({}))["commits"][0]["oid"].clone();
    let files = services.call("git.commit-files", &json!({"commit":oid}));
    assert_eq!(
        files["files"],
        json!([
            {"path":"a","status":"D","original_path":null,"additions":0,"deletions":3},
            {"path":"b","status":"D","original_path":null,"additions":0,"deletions":3},
            {"path":"c","status":"A","original_path":null,"additions":4,"deletions":0},
            {"path":"d","status":"A","original_path":null,"additions":4,"deletions":0},
        ]),
        "{files}"
    );
}

#[test]
fn cancelling_a_historical_diff_keeps_other_commit_results_independent() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "old\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "old"]);
    fs::write(fixture.0.join("note.txt"), "new\n").unwrap();
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "new"]);
    let mut services = fixture.services();
    let log = services.call("git.log", &json!({}));
    let older = log["commits"][1]["oid"].as_str().unwrap();
    let newer = log["commits"][0]["oid"].as_str().unwrap();
    let old = services
        .start_query(super::QueryRequest::CommitDiff {
            commit: older.into(),
            path: "note.txt".into(),
            original_path: None,
        })
        .unwrap();
    drop(old);
    fs::remove_file(fixture.0.join("note.txt")).unwrap();
    let new = services
        .start_query(super::QueryRequest::CommitDiff {
            commit: newer.into(),
            path: "note.txt".into(),
            original_path: None,
        })
        .unwrap();
    assert_eq!(
        services.call("service.stats", &json!({}))["watched_paths"],
        0
    );
    let patch = ready_native_value(&mut services, new);
    assert_eq!(patch["path"], "note.txt");
    assert_eq!(
        hunk_lines(patch["text"].as_str().unwrap()),
        ["@@ -1 +1 @@", "-old", "+new"]
    );
}

#[test]
fn merge_changes_compare_against_the_first_parent() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet", "-b", "main"]);
    fs::write(fixture.0.join("base.txt"), "base").unwrap();
    git(&fixture.0, &["add", "base.txt"]);
    git(&fixture.0, &["commit", "--quiet", "-m", "base"]);
    git(&fixture.0, &["checkout", "--quiet", "-b", "other"]);
    fs::write(fixture.0.join("other.txt"), "other").unwrap();
    git(&fixture.0, &["add", "other.txt"]);
    git(&fixture.0, &["commit", "--quiet", "-m", "other"]);
    git(&fixture.0, &["checkout", "--quiet", "main"]);
    fs::write(fixture.0.join("main.txt"), "main").unwrap();
    git(&fixture.0, &["add", "main.txt"]);
    git(&fixture.0, &["commit", "--quiet", "-m", "main"]);
    git(
        &fixture.0,
        &["merge", "--quiet", "--no-ff", "other", "-m", "merge"],
    );
    let mut services = fixture.services();
    let log = services.call("git.log", &json!({}));
    let oid = log["commits"][0]["oid"].as_str().unwrap();
    let files = services.call("git.commit-files", &json!({"commit":oid}));
    assert_eq!(files["files"].as_array().unwrap().len(), 1, "{files}");
    assert_eq!(files["files"][0]["path"], "other.txt");
    assert_eq!(files["files"][0]["status"], "A");
    assert_eq!(files["files"][0]["additions"], 1);
    assert_eq!(files["files"][0]["deletions"], 0);
    let patch = services.call(
        "git.commit-diff",
        &json!({"commit":oid, "path":"other.txt"}),
    );
    let text = patch["text"].as_str().unwrap();
    assert_eq!(patch["path"], "other.txt");
    assert_eq!(
        hunk_lines(text),
        ["@@ -0,0 +1 @@", "+other", "\\ No newline at end of file"]
    );
}
