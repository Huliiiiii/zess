use super::*;

#[test]
fn directory_listings_default_non_string_paths_to_the_workspace_root() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "text").unwrap();
    let mut services = fixture.services();

    for argument in [json!({}), json!({"path":null}), json!({"path":false})] {
        let listing = services.call("fs.list", &argument);
        assert_eq!(listing["path"], "");
        assert_eq!(names(&listing), ["note.txt"]);
        let handle = start(&mut services, "fs.list", &argument);
        let listing = ready(&mut services, handle);
        assert_eq!(listing["path"], "");
        assert_eq!(names(&listing), ["note.txt"]);
    }
}

#[test]
fn directory_previews_default_non_boolean_ignore_options_to_false() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join(".gitignore"), "ignored.txt\n").unwrap();
    fs::write(fixture.0.join("ignored.txt"), "hidden").unwrap();
    let mut services = fixture.services();

    for argument in [
        json!({"path":""}),
        json!({"path":"", "show_ignored":null}),
        json!({"path":"", "show_ignored":"true"}),
    ] {
        let preview = services.call("fs.preview", &argument);
        assert_eq!(names(&preview), [".gitignore"]);
        let handle = start(&mut services, "fs.preview", &argument);
        let preview = ready(&mut services, handle);
        assert_eq!(names(&preview), [".gitignore"]);
    }
}

#[test]
fn named_jobs_reject_native_only_document_reads() {
    let fixture = Fixture::new();
    let mut services = fixture.services();
    for operation in [
        "text.read-file",
        "git.read-comparison-file",
        "git.index-document",
        "git.staged-document",
    ] {
        let result = services.call(
            "job.start",
            &json!({"operation":operation,"argument":{"path":"note.txt","target":{"path":"note.txt"}}}),
        );
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|error| error.contains("native editor API")),
            "{operation}: {result}"
        );
    }
}

#[test]
fn directory_listings_keep_directories_first_and_preserve_entry_kinds() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("z-directory")).unwrap();
    fs::write(fixture.0.join("a-file"), "text").unwrap();
    std::os::unix::fs::symlink("a-file", fixture.0.join("m-link")).unwrap();
    let listing = fixture.services().call("fs.list", &json!({}));

    assert_eq!(names(&listing), ["z-directory", "a-file", "m-link"]);
    let kinds = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["kind"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(kinds, ["directory", "file", "symlink"]);
}

#[test]
fn file_changes_invalidate_only_their_own_cached_previews() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("first.txt"), "old").unwrap();
    fs::write(fixture.0.join("second.txt"), "retained").unwrap();
    let mut services = fixture.services();
    let probe = ReadProbe::install(&mut services, 0);
    let mut first = observe(&mut services, "fs.preview", &json!({"path":"first.txt"}));
    let mut second = observe(&mut services, "fs.preview", &json!({"path":"second.txt"}));
    services.call("fs.preview", &json!({"path":"first.txt"}));
    services.call("fs.preview", &json!({"path":"second.txt"}));
    assert_eq!(probe.count(), 2);
    let unpolled = start(&mut services, "fs.preview", &json!({"path":"first.txt"}));

    fs::write(fixture.0.join("first.txt"), "new").unwrap();
    wait_for_change(&mut services, &mut first);
    assert!(!second.changed());
    assert_eq!(services.fs_revision(), 0);
    assert_eq!(
        services.call("service.stats", &json!({}))["cached_paths"],
        1
    );
    assert_eq!(
        services.call("fs.preview", &json!({"path":"second.txt"}))["text"],
        "retained"
    );
    assert_eq!(probe.count(), 2);
    assert_eq!(ready(&mut services, unpolled)["text"], "new");
    assert_eq!(
        services.call("fs.preview", &json!({"path":"first.txt"}))["text"],
        "new"
    );
    assert_eq!(
        services.call("fs.preview", &json!({"path":"second.txt"}))["text"],
        "retained"
    );
    assert_eq!(
        probe
            .entered
            .try_iter()
            .filter(|path| path == "second.txt")
            .count(),
        1
    );
}

#[test]
fn directory_entries_use_workspace_relative_paths() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.0.join("nested/deeper")).unwrap();
    fs::write(fixture.0.join("nested/deeper/file"), "").unwrap();
    let mut services = fixture.services();
    let result = services.call("fs.list", &json!({"path": "nested/deeper"}));
    assert_eq!(result["entries"][0]["path"], "nested/deeper/file");
    for (path, expected) in [
        ("nested/deeper/", "nested/deeper/file"),
        ("./nested/deeper", "./nested/deeper/file"),
    ] {
        let result = services.call("fs.list", &json!({"path": path}));
        assert_eq!(result["entries"][0]["path"], expected);
    }
    #[cfg(windows)]
    {
        let result = services.call("fs.list", &json!({"path": "nested\\deeper"}));
        assert_eq!(result["entries"][0]["path"], "nested/deeper/file");
    }
}

#[cfg(unix)]
#[test]
fn directory_listing_reports_omitted_non_utf8_filenames() {
    use std::os::unix::ffi::OsStrExt;

    let fixture = Fixture::new();
    fs::write(fixture.0.join(std::ffi::OsStr::from_bytes(b"\xff")), "").unwrap();
    fs::write(fixture.0.join("note.txt"), "").unwrap();
    let result = fixture.services().call("fs.list", &json!({}));
    assert_eq!(result["entries"].as_array().unwrap().len(), 1);
    assert_eq!(result["entries"][0]["path"], "note.txt");
    assert_eq!(
        result["path_warning"],
        "Skipped 1 directory entry with a non-UTF-8 name"
    );
}

#[cfg(unix)]
#[test]
fn directory_entry_paths_preserve_literal_backslashes() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("nested")).unwrap();
    fs::write(fixture.0.join("nested/a\\b"), "").unwrap();
    let mut services = fixture.services();
    let result = services.call("fs.list", &json!({"path": "nested"}));
    assert_eq!(result["entries"][0]["path"], "nested/a\\b");
}

#[test]
fn filesystem_reads_reject_stale_snapshots_before_changes_are_polled() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "old").unwrap();
    let mut services = fixture.services();
    let request = QueryRequest::Preview {
        path: "note.txt".into(),
        show_ignored: false,
    };
    let argument = json!({"path":"note.txt"});
    let _observation = observe(&mut services, "fs.preview", &argument);
    let probe = ReadProbe::install(&mut services, 0);
    assert_eq!(services.call("fs.preview", &argument)["text"], "old");
    assert!(services.cached_query(&request).unwrap().is_some());
    let ready_before_change = services.start_query(request.clone()).unwrap();

    let change = |services: &mut NativeServices, text| {
        fs::write(fixture.0.join("note.txt"), text).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        while services.cached_query(&request).unwrap().is_some() {
            assert!(
                Instant::now() < deadline,
                "change was not delivered to the watcher"
            );
            thread::sleep(Duration::from_millis(1));
        }
    };

    change(&mut services, "new");
    assert_eq!(services.filesystem.len(), 1);
    assert_eq!(probe.count(), 1);
    assert_eq!(
        ready_native_value(&mut services, ready_before_change)["text"],
        "new"
    );

    change(&mut services, "newer");
    let started_after_change = services.start_query(request.clone()).unwrap();
    assert_eq!(
        ready_native_value(&mut services, started_after_change)["text"],
        "newer"
    );

    change(&mut services, "latest");
    assert_eq!(services.call("fs.preview", &argument)["text"], "latest");
}

#[test]
fn filesystem_poll_releases_cached_previews_after_the_last_observer_is_dropped() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "old").unwrap();
    let mut services = fixture.services();
    let request = QueryRequest::Preview {
        path: "note.txt".into(),
        show_ignored: false,
    };
    let argument = json!({"path":"note.txt"});
    let first = observe(&mut services, "fs.preview", &argument);
    let last = observe(&mut services, "fs.preview", &argument);
    assert_eq!(services.call("fs.preview", &argument)["text"], "old");

    drop(first);
    services.poll_changes().unwrap();
    assert_eq!(services.filesystem.len(), 1);
    assert!(services.cached_query(&request).unwrap().is_some());

    drop(last);
    assert!(services.cached_query(&request).unwrap().is_none());
    services.poll_changes().unwrap();
    assert_eq!(services.queries.watched_paths(), 0);
    assert_eq!(services.filesystem.len(), 0);
    assert_eq!(services.queries.len(), 0);
}

#[test]
fn unobserved_previews_release_their_snapshots_after_completion() {
    let fixture = Fixture::new();
    for path in ["synchronous.txt", "background.txt"] {
        fs::write(fixture.0.join(path), path).unwrap();
    }
    let mut services = fixture.services();

    let result = services.call("fs.preview", &json!({"path":"synchronous.txt"}));
    assert_eq!(result["text"], "synchronous.txt");
    assert_eq!(
        services.call("service.stats", &json!({}))["cached_paths"],
        0
    );

    let handle = start(
        &mut services,
        "fs.preview",
        &json!({"path":"background.txt"}),
    );
    assert_eq!(ready(&mut services, handle)["text"], "background.txt");
    assert_eq!(
        services.call("service.stats", &json!({}))["cached_paths"],
        0
    );
}

#[test]
fn git_jobs_retry_if_their_snapshot_predates_an_observed_change() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "old").unwrap();
    git(&fixture.0, &["init", "--quiet"]);
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("note.txt"), "modified\n").unwrap();
    let mut services = fixture.services();
    let mut probe = ReadProbe::install(&mut services, 1);
    let mut handle = services.start_query(QueryRequest::Status {}).unwrap();
    assert_eq!(
        probe.wait_for_task(&mut services, &mut handle),
        "git.status"
    );
    let original = services.status_progress(&handle).unwrap().unwrap();
    let mut observation = observe(&mut services, "git.status", &json!({}));
    let query = services.acquire_query(&QueryRequest::Status {}).unwrap();
    let registration = query.registration();
    fs::write(fixture.0.join("note.txt"), "new\nextra\n").unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while query.cache_is_current(&registration) {
        assert!(
            Instant::now() < deadline,
            "watcher did not receive the change"
        );
        thread::sleep(Duration::from_millis(1));
    }
    drop(query);
    assert!(!observation.changed());
    assert!(services.status_progress(&handle).unwrap().is_none());
    probe.release();

    let (replacement, result) = ready_status(&mut services, handle);
    assert_ne!(replacement, original.scan);
    assert_eq!(original.entries[0].status.porcelain_codes().1, "M");
    assert!(observation.changed());
    assert_eq!(result["entries"].as_array().unwrap().len(), 1);
    assert_eq!(result["entries"][0]["path"], "note.txt");
    assert_eq!(result["entries"][0]["worktree"], "M");
    assert_eq!(
        result["entries"][0]["line_stats"],
        json!({"additions":2,"deletions":1})
    );
    assert!(probe.count() >= 2);
    assert_eq!(
        services.call("service.stats", &json!({}))["observed_queries"],
        1
    );
    drop(observation);
    assert_eq!(
        services.call("service.stats", &json!({}))["watched_paths"],
        0
    );
}

#[test]
fn external_changes_replace_inflight_previews_without_publishing_old_contents() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "old").unwrap();
    let mut services = fixture.services();
    let mut probe = ReadProbe::install(&mut services, 1);
    let request = QueryRequest::Preview {
        path: "note.txt".into(),
        show_ignored: false,
    };
    let mut original = services.start_query(request.clone()).unwrap();
    probe.wait_for_task(&mut services, &mut original);
    let mut observation = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    let query = services.acquire_query(&request).unwrap();
    let registration = query.registration();

    fs::write(fixture.0.join("note.txt"), "new").unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while query.cache_is_current(&registration) {
        assert!(
            Instant::now() < deadline,
            "change was not delivered to the watcher"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert!(!observation.changed());
    let fresh = services.start_query(request).unwrap();
    assert_eq!(ready_native_value(&mut services, fresh)["text"], "new");
    probe.release();
    probe.resumed.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(ready_native_value(&mut services, original)["text"], "new");
    assert_eq!(
        services.call("fs.preview", &json!({"path":"note.txt"}))["text"],
        "new"
    );
    assert!(probe.count() >= 2);
}

#[test]
fn external_changes_to_workspace_lock_files_refresh_cached_previews() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("Cargo.lock"), "old").unwrap();
    git(&fixture.0, &["init", "--quiet"]);
    let mut services = fixture.services();
    let mut observation = observe(&mut services, "fs.preview", &json!({"path":"Cargo.lock"}));
    assert_eq!(
        services.call("fs.preview", &json!({"path":"Cargo.lock"}))["text"],
        "old"
    );

    fs::write(fixture.0.join("Cargo.lock"), "new").unwrap();
    wait_for_change(&mut services, &mut observation);
    assert_eq!(
        services.call("fs.preview", &json!({"path":"Cargo.lock"}))["text"],
        "new"
    );
}

#[test]
fn ancestor_ignore_changes_refresh_directory_previews() {
    let fixture = Fixture::new();
    let directory = fixture.0.join("subdir");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("ignored-later.txt"), "generated").unwrap();
    fs::write(directory.join("visible.txt"), "visible").unwrap();
    git(&fixture.0, &["init", "--quiet"]);
    let mut services = NativeServices::new(&directory).unwrap();
    let mut observation = observe(&mut services, "fs.preview", &json!({"path":""}));
    let preview = |services: &mut NativeServices| services.call("fs.preview", &json!({"path":""}));
    assert_eq!(
        names(&preview(&mut services)),
        ["ignored-later.txt", "visible.txt"]
    );

    fs::write(fixture.0.join("unrelated.txt"), "unrelated").unwrap();
    let deadline = Instant::now() + Duration::from_millis(150);
    while Instant::now() < deadline {
        services.poll_changes().unwrap();
        assert!(!observation.changed());
        thread::sleep(Duration::from_millis(5));
    }

    fs::write(fixture.0.join(".gitignore"), "ignored-later.txt\n").unwrap();
    wait_for_query_result(&mut services, &mut observation, preview, |result| {
        names(result) == ["visible.txt"]
    });

    fs::write(fixture.0.join(".gitignore"), "").unwrap();
    wait_for_query_result(&mut services, &mut observation, preview, |result| {
        names(result) == ["ignored-later.txt", "visible.txt"]
    });

    fs::write(fixture.0.join("next-ignore"), "ignored-later.txt\n").unwrap();
    fs::rename(fixture.0.join("next-ignore"), fixture.0.join(".gitignore")).unwrap();
    wait_for_query_result(&mut services, &mut observation, preview, |result| {
        names(result) == ["visible.txt"]
    });

    fs::remove_file(fixture.0.join(".gitignore")).unwrap();
    wait_for_query_result(&mut services, &mut observation, preview, |result| {
        names(result) == ["ignored-later.txt", "visible.txt"]
    });
}

#[test]
fn directory_previews_do_not_remove_ignored_entries_from_listings() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("folder")).unwrap();
    fs::write(fixture.0.join(".gitignore"), "*.tmp\n").unwrap();
    fs::write(fixture.0.join("visible.txt"), "visible").unwrap();
    fs::write(fixture.0.join("hidden.tmp"), "ignored").unwrap();
    let mut services = fixture.services();
    let preview = services.call("fs.preview", &json!({"path":""}));
    assert_eq!(preview["kind"], "directory");
    assert_eq!(names(&preview), ["folder", ".gitignore", "visible.txt"]);
    let listing = services.call("fs.list", &json!({"path":""}));
    assert_eq!(
        names(&listing),
        ["folder", ".gitignore", "hidden.tmp", "visible.txt"]
    );
    let visible = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "visible.txt")
        .unwrap();
    assert_eq!(visible["size"], 7);
    let preview = services.call("fs.preview", &json!({"path":"", "show_ignored":true}));
    assert_eq!(preview["entries"], listing["entries"]);
}

#[test]
fn bounded_previews_preserve_utf8_and_report_unsupported_content() {
    let fixture = Fixture::new();
    let mut text = "a".repeat(1024 * 1024 - 1);
    text.push('中');
    fs::write(fixture.0.join("large.txt"), text).unwrap();
    fs::write(fixture.0.join("binary.bin"), b"a\0b").unwrap();
    fs::write(fixture.0.join("image.svg"), "<svg/>").unwrap();
    let mut services = fixture.services();
    let result = services.call("fs.preview", &json!({"path":"large.txt"}));
    assert_eq!(result["kind"], "text");
    assert_eq!(result["text"].as_str().unwrap().len(), 1024 * 1024 - 1);
    assert_eq!(result["truncated"], true);
    for path in ["binary.bin", "image.svg"] {
        let result = services.call("fs.preview", &json!({"path":path}));
        assert_eq!(result["kind"], "unsupported");
    }
}

#[test]
fn applying_a_queued_file_deletion_preserves_a_directory_that_replaced_it() {
    let fixture = Fixture::new();
    let path = fixture.0.join("selected");
    let other = fixture.0.join("other");
    fs::write(&path, "selected file").unwrap();
    fs::write(&other, "other file").unwrap();
    let mut services = fixture.services();
    let request = json!({"operations":[
        {"kind":"delete", "path":"other"},
        {"kind":"delete", "path":"selected", "directory":false},
    ]});
    assert_eq!(services.call("fs.validate", &request)["valid"], true);

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    fs::write(path.join("unselected"), "keep").unwrap();
    let result = services.call("fs.apply", &request);

    assert_eq!(result["error"], "path kind changed: selected");
    assert_eq!(fs::read_to_string(&other).unwrap(), "other file");
    assert_eq!(fs::read_to_string(path.join("unselected")).unwrap(), "keep");

    let applied = services.call(
        "fs.apply",
        &json!({"operations":[{"kind":"delete", "path":"selected", "directory":true}]}),
    );
    assert_eq!(applied["remaining"], json!([]));
    assert!(!path.exists());
}

#[test]
fn applying_a_queued_file_rename_preserves_a_directory_that_replaced_it() {
    let fixture = Fixture::new();
    let path = fixture.0.join("selected");
    fs::write(&path, "selected file").unwrap();
    let mut services = fixture.services();
    let request = json!({"operations":[
        {"kind":"rename", "path":"selected", "to":"renamed", "directory":false},
    ]});
    assert_eq!(services.call("fs.validate", &request)["valid"], true);

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    fs::write(path.join("unselected"), "keep").unwrap();
    let result = services.call("fs.apply", &request);

    assert_eq!(result["error"], "path kind changed: selected");
    assert_eq!(fs::read_to_string(path.join("unselected")).unwrap(), "keep");
    assert!(!fixture.0.join("renamed").exists());
}

#[test]
fn applying_a_directory_rename_refreshes_previews_and_listing_metadata() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("before")).unwrap();
    fs::write(fixture.0.join("before/note.txt"), "old").unwrap();
    let mut services = fixture.services();
    assert_eq!(
        names(&services.call("fs.list", &json!({"path":""}))),
        ["before"]
    );
    assert_eq!(
        services.call("fs.list", &json!({"path":"before"}))["entries"][0]["size"],
        3
    );
    assert_eq!(
        services.call("fs.preview", &json!({"path":"before/note.txt"}))["text"],
        "old"
    );
    fs::write(fixture.0.join("before/note.txt"), "updated text").unwrap();
    let applied = services.call(
        "fs.apply",
        &json!({"operations":[{"kind":"rename", "path":"before", "to":"after"}]}),
    );
    assert_eq!(applied["remaining"], json!([]));
    assert_eq!(applied["applied"].as_array().unwrap().len(), 1);

    let root = services.call("fs.list", &json!({"path":""}));
    assert_eq!(names(&root), ["after"]);
    assert_eq!(root["entries"][0]["kind"], "directory");
    let directory = services.call("fs.preview", &json!({"path":"after"}));
    assert_eq!(directory["entries"][0]["path"], "after/note.txt");
    assert_eq!(directory["entries"][0]["size"], 12);
    assert_eq!(
        services.call("fs.preview", &json!({"path":"after/note.txt"}))["text"],
        "updated text"
    );
    assert!(services.call("fs.preview", &json!({"path":"before/note.txt"}))["error"].is_string());
}

#[test]
fn filesystem_subscriptions_retry_when_the_worker_queue_is_full() {
    let fixture = Fixture::new();
    for index in 0..44 {
        fs::write(fixture.0.join(format!("{index}.txt")), index.to_string()).unwrap();
    }
    let mut services = fixture.services();
    let mut probe = ReadProbe::install(&mut services, 4);
    let _observations = (0..44)
        .map(|index| {
            observe(
                &mut services,
                "fs.preview",
                &json!({"path":format!("{index}.txt")}),
            )
        })
        .collect::<Vec<_>>();
    let mut handles = Vec::new();
    for index in 0..4 {
        handles.push(start(
            &mut services,
            "fs.preview",
            &json!({"path":format!("{index}.txt")}),
        ));
        probe.wait_for_read(&mut services, *handles.last().unwrap());
    }
    for index in 4..44 {
        handles.push(start(
            &mut services,
            "fs.preview",
            &json!({"path":format!("{index}.txt")}),
        ));
    }
    assert_eq!(
        services.call("job.poll", &json!({"handle":handles.last().unwrap()}))["status"],
        "pending"
    );
    probe.release();

    for (index, handle) in handles.into_iter().enumerate() {
        let result = ready(&mut services, handle);
        assert_eq!(result["text"], index.to_string());
        assert_eq!(result["handle"], handle);
    }
    assert_eq!(probe.count(), 44);
}

#[test]
fn git_queries_wait_for_worker_capacity_without_publishing_progress() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    for index in 0..36 {
        fs::write(fixture.0.join(format!("{index}.txt")), "text").unwrap();
    }
    let mut services = fixture.services();
    let mut probe = ReadProbe::install(&mut services, 4);
    let _git = observe(&mut services, "git.status", &json!({}));
    let _files = (0..36)
        .map(|index| {
            observe(
                &mut services,
                "fs.preview",
                &json!({"path":format!("{index}.txt")}),
            )
        })
        .collect::<Vec<_>>();
    for index in 0..36 {
        let handle = start(
            &mut services,
            "fs.preview",
            &json!({"path":format!("{index}.txt")}),
        );
        if index < 4 {
            probe.wait_for_read(&mut services, handle);
        }
    }
    let mut handle = services.start_query(QueryRequest::Status {}).unwrap();
    assert!(matches!(
        services.poll_query(&mut handle).unwrap(),
        super::QueryPoll::Pending
    ));
    assert!(services.status_progress(&handle).unwrap().is_none());

    probe.release();
    let status = ready_native_value(&mut services, handle);
    assert_eq!(status["entries"].as_array().unwrap().len(), 36);
}

#[test]
fn changes_during_watch_preparation_are_included_in_the_first_snapshot() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "old").unwrap();
    let mut services = fixture.services();
    let _observation = services
        .observe("fs.preview", &json!({"path":"note.txt"}))
        .unwrap();
    let handle = start(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    fs::write(fixture.0.join("note.txt"), "new").unwrap();

    assert_eq!(ready(&mut services, handle)["text"], "new");
}

#[test]
fn failed_watch_registration_is_reported_once_and_explicit_retries_keep_the_original_failure() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join(".git"), "invalid gitfile").unwrap();
    let mut services = fixture.services();
    let observation = services.observe("git.status", &json!({})).unwrap();
    let mut failed = services.start_query(QueryRequest::Status {}).unwrap();
    let expected = format!(
        "invalid Git directory file: {}",
        fixture.0.join(".git").display()
    );
    let deadline = Instant::now() + TIMEOUT;
    let error = loop {
        if let Err(error) = services.poll_changes() {
            break error;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(error.to_string(), expected);
    services.poll_changes().unwrap();

    fs::remove_file(fixture.0.join(".git")).unwrap();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "new\n").unwrap();
    let retry = start(&mut services, "git.status", &json!({}));
    match services.poll_query(&mut failed).unwrap() {
        super::QueryPoll::Ready(Err(error)) => assert_eq!(error.to_string(), expected),
        _ => panic!("the failed registration was replaced by the retry"),
    }
    let status = ready(&mut services, retry);
    assert_eq!(status["entries"][0]["path"], "note.txt");
    assert_eq!(
        status["entries"][0]["line_stats"],
        json!({"additions":1,"deletions":0})
    );
    services.poll_changes().unwrap();
    drop(observation);
    assert_eq!(
        services.call("service.stats", &json!({}))["watched_paths"],
        0
    );
}

#[test]
fn released_subscriptions_do_not_install_queued_watches() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    for index in 0..4 {
        fs::write(fixture.0.join(format!("{index}.txt")), index.to_string()).unwrap();
    }
    let mut services = fixture.services();
    let mut probe = ReadProbe::install(&mut services, 4);
    let observations = (0..4)
        .map(|index| {
            observe(
                &mut services,
                "fs.preview",
                &json!({"path":format!("{index}.txt")}),
            )
        })
        .collect::<Vec<_>>();
    let mut handles = Vec::new();
    for index in 0..4 {
        let handle = start(
            &mut services,
            "fs.preview",
            &json!({"path":format!("{index}.txt")}),
        );
        probe.wait_for_read(&mut services, handle);
        handles.push(handle);
    }
    let watched = services.call("service.stats", &json!({}))["watched_paths"].clone();
    let pending = services.observe("git.status", &json!({})).unwrap();
    let cancelled = start(&mut services, "git.status", &json!({}));
    services.call("job.cancel", &json!({"handle": cancelled}));
    drop(pending);
    services.poll_changes().unwrap();
    probe.release();
    for (index, handle) in handles.into_iter().enumerate() {
        assert_eq!(ready(&mut services, handle)["text"], index.to_string());
    }
    services.poll_changes().unwrap();
    let stats = services.call("service.stats", &json!({}));
    assert_eq!(stats["observed_queries"], 4);
    assert_eq!(stats["watched_paths"], watched);
    assert!(services.call("job.poll", &json!({"handle": cancelled}))["error"].is_string());
    drop(observations);
    assert_eq!(
        services.call("service.stats", &json!({}))["watched_paths"],
        0
    );
}

#[cfg(unix)]
#[test]
fn successful_preview_retries_preserve_the_original_registration_failure() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    std::os::unix::fs::symlink("missing.txt", &path).unwrap();
    let mut services = fixture.services();
    let mut failed = services
        .start_query(QueryRequest::Preview {
            path: "note.txt".into(),
            show_ignored: false,
        })
        .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    let error = loop {
        if let Err(error) = services.poll_changes() {
            break error.to_string();
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(error, "broken symbolic link in workspace path");

    fs::remove_file(&path).unwrap();
    fs::write(&path, "recovered").unwrap();
    let retried = services.call("fs.preview", &json!({"path":"note.txt"}));
    assert_eq!(retried["text"], "recovered");
    match services.poll_query(&mut failed).unwrap() {
        super::QueryPoll::Ready(Err(error)) => {
            assert_eq!(error.to_string(), "broken symbolic link in workspace path");
        }
        _ => panic!("the successful retry replaced the original failure"),
    }
}

#[test]
fn initial_watch_registration_does_not_report_unchanged_directory_contents() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "content").unwrap();
    let mut services = fixture.services();
    let mut observation = services.observe("fs.list", &json!({"path":""})).unwrap();
    let handle = start(&mut services, "fs.list", &json!({"path":""}));

    assert_eq!(names(&ready(&mut services, handle)), ["note.txt"]);
    assert!(!observation.changed());
}

#[test]
fn file_changes_are_reported_while_background_workers_are_busy() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "old").unwrap();
    for index in 0..4 {
        fs::write(fixture.0.join(format!("{index}.txt")), index.to_string()).unwrap();
    }
    let mut services = fixture.services();
    let mut probe = ReadProbe::install(&mut services, 4);
    let mut changed = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    let _observations = (0..4)
        .map(|index| {
            observe(
                &mut services,
                "fs.preview",
                &json!({"path":format!("{index}.txt")}),
            )
        })
        .collect::<Vec<_>>();
    let mut handles = Vec::new();
    for index in 0..4 {
        let handle = start(
            &mut services,
            "fs.preview",
            &json!({"path":format!("{index}.txt")}),
        );
        probe.wait_for_read(&mut services, handle);
        handles.push(handle);
    }

    fs::write(fixture.0.join("note.txt"), "new").unwrap();
    wait_for_change(&mut services, &mut changed);
    let refreshed = start(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    assert_eq!(
        services.call("job.poll", &json!({"handle": refreshed}))["status"],
        "pending"
    );
    assert_eq!(probe.count(), 4);

    probe.release();
    for (index, handle) in handles.into_iter().enumerate() {
        assert_eq!(ready(&mut services, handle)["text"], index.to_string());
    }
    assert_eq!(ready(&mut services, refreshed)["text"], "new");
}
