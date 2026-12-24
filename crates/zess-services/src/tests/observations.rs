use zess_git::{
    SelectedPath,
    ignore::{IgnoreDestination, IgnoreRequest},
};

use super::*;

#[test]
fn a_failed_watch_registration_keeps_its_io_cause_for_both_pollers() {
    struct DeniedWatch;

    impl WatchBackend for DeniedWatch {
        fn create(
            &self,
            _callback: Box<dyn Fn(anyhow::Result<WatchEvent>) + Send>,
        ) -> anyhow::Result<Box<dyn WatchHandle>> {
            Ok(Box::new(Self))
        }
    }

    impl WatchHandle for DeniedWatch {
        fn watch(&mut self, _path: &Path, _recursive: bool) -> anyhow::Result<()> {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "watch denied").into())
        }

        fn unwatch(&mut self, _path: &Path) -> anyhow::Result<()> {
            unreachable!("no watch was registered")
        }
    }

    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "text").unwrap();
    let mut services = NativeServices::with_backends(
        &fixture.0,
        Arc::new(NativeFileSystem),
        Arc::new(SystemProcessRunner),
        Arc::new(DeniedWatch),
    )
    .unwrap();
    let mut handle = services
        .start_query(QueryRequest::Preview {
            path: "note.txt".into(),
            show_ignored: false,
        })
        .unwrap();

    let deadline = Instant::now() + TIMEOUT;
    let registration_error = loop {
        if let Err(error) = services.poll_changes() {
            break error;
        }
        assert!(Instant::now() < deadline, "watch failure was not reported");
        thread::yield_now();
    };
    let crate::QueryPoll::Ready(Err(query_error)) = services.poll_query(&mut handle).unwrap()
    else {
        panic!("the preview query did not report the watch failure");
    };
    for error in [registration_error, query_error] {
        let cause = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>());
        assert_eq!(
            cause.map(std::io::Error::kind),
            Some(std::io::ErrorKind::PermissionDenied)
        );
    }
}

#[test]
fn linked_worktree_previews_follow_local_ignore_rules() {
    let fixture = Fixture::new();
    let repository = fixture.0.join("repository");
    let linked = fixture.0.join("linked");
    fs::create_dir(&repository).unwrap();
    git(&repository, &["init", "--quiet"]);
    git(
        &repository,
        &["commit", "--quiet", "--allow-empty", "-m", "initial"],
    );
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
    let directory = linked.join("nested");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("local.txt"), "generated").unwrap();
    fs::write(directory.join("visible.txt"), "visible").unwrap();
    let mut services = NativeServices::new(&directory).unwrap();
    let args = json!({"path":""});
    let mut preview = observe(&mut services, "fs.preview", &args);
    assert_eq!(
        names(&services.call("fs.preview", &args)),
        ["local.txt", "visible.txt"]
    );

    let mut ignore = services
        .start_ignore(IgnoreRequest {
            destination: IgnoreDestination::Local,
            paths: vec![SelectedPath {
                path: "local.txt".into(),
                directory: false,
            }],
        })
        .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(result) = ignore.poll() {
            result.as_ref().unwrap();
            break;
        }
        assert!(Instant::now() < deadline, "local exclude update timed out");
        thread::sleep(Duration::from_millis(1));
    }

    wait_for_change(&mut services, &mut preview);
    assert_eq!(names(&services.call("fs.preview", &args)), ["visible.txt"]);
    let listing = services.call("fs.list", &args);
    assert_eq!(names(&listing), ["local.txt", "visible.txt"]);
    assert_eq!(listing["entries"][0]["ignored"], true);
}

#[test]
fn external_ignore_rules_refresh_status_and_directory_previews() {
    const CONFIG_FIXTURE: &str = "ZESS_TEST_GLOBAL_IGNORE_DIRECTORY";

    let Some(directory) = std::env::var_os(CONFIG_FIXTURE).map(PathBuf::from) else {
        let fixture = Fixture::new();
        let config = fixture.0.join("custom.conf");
        let rules = fixture.0.join("external rules");
        fs::write(&rules, "").unwrap();
        git(
            &fixture.0,
            &[
                "config",
                "--file",
                config.to_str().unwrap(),
                "core.excludesFile",
                rules.to_str().unwrap(),
            ],
        );
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::observations::external_ignore_rules_refresh_status_and_directory_previews",
                "--nocapture",
            ])
            .env(CONFIG_FIXTURE, &fixture.0)
            .env("GIT_CONFIG_GLOBAL", &config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };

    let repository = directory.join("repository");
    let nested = repository.join("nested");
    fs::create_dir_all(&nested).unwrap();
    git(&repository, &["init", "--quiet"]);
    fs::write(
        repository.join(".git/info/exclude"),
        "!/nested/local-override.txt\n",
    )
    .unwrap();
    fs::write(nested.join(".gitignore"), "!/directory-override.txt\n").unwrap();
    for file in [
        "ignored.txt",
        "local-override.txt",
        "directory-override.txt",
    ] {
        fs::write(nested.join(file), "contents").unwrap();
    }
    let mut services = NativeServices::new(&nested).unwrap();
    let mut preview = observe(&mut services, "fs.preview", &json!({"path":""}));
    let mut status = observe(&mut services, "git.status", &json!({}));
    assert_eq!(
        names(&services.call("fs.preview", &json!({"path":""}))),
        [
            ".gitignore",
            "directory-override.txt",
            "ignored.txt",
            "local-override.txt"
        ]
    );

    fs::write(
        directory.join("external rules"),
        b"/nested/ignored.txt\n/nested/local-override.txt\n/nested/directory-override.txt\n# Non-UTF-8 comment: \xff\n",
    )
    .unwrap();
    wait_for_change(&mut services, &mut preview);
    wait_for_change(&mut services, &mut status);
    let expected = [".gitignore", "directory-override.txt", "local-override.txt"];
    assert_eq!(
        names(&services.call("fs.preview", &json!({"path":""}))),
        expected
    );
    let result = services.call("git.status", &json!({}));
    let paths = result["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(paths, expected);
}

#[test]
fn git_history_refreshes_on_commits_without_refreshing_on_index_only_changes() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "tracked").unwrap();
    git(&fixture.0, &["add", "note.txt"]);
    git(&fixture.0, &["commit", "--quiet", "-m", "initial"]);
    let mut services = fixture.services();
    let mut log = observe(&mut services, "git.log", &json!({}));
    let mut status = observe(&mut services, "git.status", &json!({}));

    git(&fixture.0, &["update-index", "--force-remove", "note.txt"]);
    wait_for_change(&mut services, &mut status);
    let deadline = Instant::now() + Duration::from_millis(150);
    while Instant::now() < deadline {
        services.poll_changes().unwrap();
        assert!(!log.changed());
        thread::sleep(Duration::from_millis(5));
    }

    git(&fixture.0, &["commit", "--quiet", "-m", "remove note"]);
    wait_for_change(&mut services, &mut log);
    let result = services.call("git.log", &json!({}));
    assert_eq!(result["commits"].as_array().unwrap().len(), 2, "{result}");
}

#[cfg(unix)]
#[test]
fn a_live_preview_observation_recovers_from_a_broken_symbolic_link() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    let target = fixture.0.join("target.txt");
    fs::write(&target, "original").unwrap();
    std::os::unix::fs::symlink("target.txt", &path).unwrap();
    let mut services = fixture.services();
    let args = json!({"path":"note.txt"});
    let mut preview = observe(&mut services, "fs.preview", &args);
    assert_eq!(services.call("fs.preview", &args)["text"], "original");

    fs::remove_file(&target).unwrap();
    wait_for_change(&mut services, &mut preview);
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
        assert!(Instant::now() < deadline, "broken link was not reported");
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(error, "broken symbolic link in workspace path");

    let replacement = fixture.0.join("replacement.txt");
    fs::write(&replacement, "recovered").unwrap();
    fs::rename(&replacement, &path).unwrap();
    wait_for_change(&mut services, &mut preview);
    assert_eq!(services.call("fs.preview", &args)["text"], "recovered");
    match services.poll_query(&mut failed).unwrap() {
        crate::QueryPoll::Ready(Err(failure)) => assert_eq!(failure.to_string(), error),
        _ => panic!("the original preview did not keep its broken-link error"),
    }
}

#[test]
fn observations_preserve_their_permissive_argument_defaults() {
    let fixture = Fixture::new();
    let mut services = fixture.services();
    let _listing = observe(&mut services, "fs.list", &json!({"path":false}));
    let _preview = observe(
        &mut services,
        "fs.preview",
        &json!({"path":".", "show_ignored":"true"}),
    );
    assert_eq!(
        services.call("service.stats", &json!({}))["observed_queries"],
        1
    );
}

#[test]
fn git_object_observations_keep_commit_file_lists_and_blobs_distinct() {
    let fixture = Fixture::new();
    let mut services = fixture.services();
    let _files = observe(&mut services, "git.commit-files", &json!({"commit":"HEAD"}));
    let _blob = observe(&mut services, "git.blob", &json!({"commit":"HEAD"}));
    assert_eq!(
        services.call("service.stats", &json!({}))["observed_queries"],
        2
    );
}

#[cfg(unix)]
#[test]
fn observations_share_query_watches_and_release_them_with_the_last_consumer() {
    let fixture = Fixture::new();
    let mut services = fixture.services();
    let stats = services.call("service.stats", &json!({}));
    assert_eq!(stats["observed_queries"], 0);
    assert_eq!(stats["watched_paths"], 0);

    services.call("fs.preview", &json!({"path":""}));
    let stats = services.call("service.stats", &json!({}));
    assert_eq!(stats["observed_queries"], 0);
    assert_eq!(stats["watched_paths"], 0);
    let listing = observe(&mut services, "fs.list", &json!({"path":"."}));
    let stats = services.call("service.stats", &json!({}));
    assert_eq!(stats["observed_queries"], 1);
    assert!(stats["watched_paths"].as_u64().unwrap() > 0);
    let preview = observe(&mut services, "fs.preview", &json!({"path":"./"}));
    let shared = services.call("service.stats", &json!({}));
    assert_eq!(shared["observed_queries"], 1);
    assert_eq!(shared["watched_paths"], stats["watched_paths"]);
    drop(listing);
    assert_eq!(
        services.call("service.stats", &json!({}))["watched_paths"],
        stats["watched_paths"]
    );
    drop(preview);
    let stats = services.call("service.stats", &json!({}));
    assert_eq!(stats["observed_queries"], 0);
    assert_eq!(stats["watched_paths"], 0);
}

#[test]
fn consumers_acknowledge_changes_independently_without_losing_newer_changes() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "first").unwrap();
    let mut services = fixture.services();
    let mut first = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    let mut second = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    fs::write(fixture.0.join("note.txt"), "second").unwrap();
    wait_for_change(&mut services, &mut second);
    assert!(first.changed());
    assert!(first.changed());
    assert!(!second.changed());

    fs::write(fixture.0.join("note.txt"), "third").unwrap();
    wait_for_change(&mut services, &mut second);
    first.acknowledge();
    assert!(first.changed());
    first.acknowledge();
    assert!(!first.changed());
}

#[test]
fn new_consumers_receive_only_changes_after_they_subscribe() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "first").unwrap();
    let mut services = fixture.services();
    let mut original = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    fs::write(fixture.0.join("note.txt"), "second").unwrap();
    wait_for_change(&mut services, &mut original);

    let mut new = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    assert!(!new.changed());
    fs::write(fixture.0.join("note.txt"), "third").unwrap();
    wait_for_change(&mut services, &mut original);
    assert!(new.changed());
    new.acknowledge();
    assert!(!new.changed());
}

#[test]
fn cached_queries_reuse_live_snapshots_without_starting_work() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "cached").unwrap();
    let mut services = fixture.services();
    let request = QueryRequest::Preview {
        path: "note.txt".into(),
        show_ignored: false,
    };
    assert!(services.cached_query(&request).unwrap().is_none());
    assert!(
        services
            .cached_query(&QueryRequest::Status {})
            .unwrap()
            .is_none()
    );
    assert!(services.scheduler.is_none());
    let probe = ReadProbe::install(&mut services, 0);
    let _observation = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    let handle = services.start_query(request.clone()).unwrap();
    assert_eq!(ready_native_value(&mut services, handle)["text"], "cached");
    let before = services.call("service.stats", &json!({}));

    for _ in 0..3 {
        let result = services
            .cached_query(&request)
            .unwrap()
            .unwrap()
            .into_value(0)
            .unwrap();
        assert_eq!(result["text"], "cached");
        assert_eq!(result["path"], "note.txt");
    }

    let after = services.call("service.stats", &json!({}));
    for key in ["jobs", "observed_queries", "watched_paths", "cached_paths"] {
        assert_eq!(after[key], before[key]);
    }
    assert_eq!(probe.count(), 1);
    services.invalidate_fs();
    assert!(services.cached_query(&request).unwrap().is_none());
    assert_eq!(services.filesystem.jobs(), 0);
    assert_eq!(probe.count(), 1);
}

#[test]
fn cached_directory_queries_preserve_each_requests_filter_and_path() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join(".gitignore"), "*.tmp\n").unwrap();
    fs::write(fixture.0.join("hidden.tmp"), "ignored").unwrap();
    fs::write(fixture.0.join("visible.txt"), "visible").unwrap();
    let mut services = fixture.services();
    let _observation = observe(&mut services, "fs.list", &json!({"path":""}));
    let probe = ReadProbe::install(&mut services, 0);
    assert_eq!(services.call("fs.list", &json!({}))["kind"], "directory");

    for (request, path, expected) in [
        (
            QueryRequest::List {
                path: String::new(),
            },
            "",
            vec![".gitignore", "hidden.tmp", "visible.txt"],
        ),
        (
            QueryRequest::Preview {
                path: ".".into(),
                show_ignored: false,
            },
            ".",
            vec![".gitignore", "visible.txt"],
        ),
        (
            QueryRequest::Preview {
                path: "./".into(),
                show_ignored: true,
            },
            "./",
            vec![".gitignore", "hidden.tmp", "visible.txt"],
        ),
    ] {
        let result = services
            .cached_query(&request)
            .unwrap()
            .unwrap()
            .into_value(0)
            .unwrap();
        assert_eq!(names(&result), expected);
        assert_eq!(result["path"], path);
    }
    assert_eq!(probe.count(), 1);
}

#[test]
fn cached_queries_preserve_filesystem_request_errors() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "text").unwrap();
    let mut services = fixture.services();
    let _observation = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    services.call("fs.preview", &json!({"path":"note.txt"}));
    for request in [
        QueryRequest::List {
            path: "note.txt".into(),
        },
        QueryRequest::Preview {
            path: "note.txt/".into(),
            show_ignored: false,
        },
        QueryRequest::List { path: "../".into() },
    ] {
        assert!(services.cached_query(&request).is_err());
    }
}

#[test]
fn cached_queries_leave_pending_registrations_and_other_consumers_intact() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "new").unwrap();
    for index in 0..4 {
        fs::write(fixture.0.join(format!("{index}.txt")), index.to_string()).unwrap();
    }
    let mut services = fixture.services();
    let request = QueryRequest::Preview {
        path: "note.txt".into(),
        show_ignored: false,
    };
    let mut probe = ReadProbe::install(&mut services, 4);
    let mut handles = Vec::new();
    let mut observations = Vec::new();
    for index in 0..4 {
        let argument = json!({"path":format!("{index}.txt")});
        observations.push(observe(&mut services, "fs.preview", &argument));
        let handle = start(&mut services, "fs.preview", &argument);
        probe.wait_for_read(&mut services, handle);
        handles.push(handle);
    }

    let _observation = services
        .observe("fs.preview", &json!({"path":"note.txt"}))
        .unwrap();
    let cancelled = services.start_query(request.clone()).unwrap();
    let retained = services.start_query(request.clone()).unwrap();
    drop(cancelled);
    let query = services.acquire_query(&request).unwrap();
    let registration = query.registration();
    assert!(matches!(registration.ready(), Ok(false)));
    let before = services.call("service.stats", &json!({}));

    assert!(services.cached_query(&request).unwrap().is_none());
    assert!(Arc::ptr_eq(&registration, &query.registration()));
    assert!(matches!(registration.ready(), Ok(false)));
    let after = services.call("service.stats", &json!({}));
    for key in ["jobs", "observed_queries", "watched_paths", "cached_paths"] {
        assert_eq!(after[key], before[key]);
    }
    assert_eq!(probe.count(), 4);

    probe.release();
    for (index, handle) in handles.into_iter().enumerate() {
        assert_eq!(ready(&mut services, handle)["text"], index.to_string());
    }
    assert_eq!(ready_native_value(&mut services, retained)["text"], "new");
    assert_eq!(probe.count(), 5);
    drop(observations);
}

#[test]
fn resubscribing_refreshes_caches_changed_while_the_query_was_unobserved() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "old").unwrap();
    let mut services = fixture.services();
    let observation = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    assert_eq!(
        services.call("fs.preview", &json!({"path":"note.txt"}))["text"],
        "old"
    );
    drop(observation);
    assert_eq!(
        services.call("service.stats", &json!({}))["watched_paths"],
        0
    );
    fs::write(fixture.0.join("note.txt"), "new").unwrap();

    let _observation = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    assert_eq!(
        services.call("fs.preview", &json!({"path":"note.txt"}))["text"],
        "new"
    );
}

#[test]
fn directory_observations_follow_recreated_directories() {
    let fixture = Fixture::new();
    let directory = fixture.0.join("folder");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("old.txt"), "old").unwrap();
    let mut services = fixture.services();
    let mut observation = observe(&mut services, "fs.list", &json!({"path":"folder"}));
    assert_eq!(
        names(&services.call("fs.list", &json!({"path":"folder"}))),
        ["old.txt"]
    );

    fs::remove_dir_all(&directory).unwrap();
    wait_for_change(&mut services, &mut observation);
    assert!(services.call("fs.list", &json!({"path":"folder"}))["error"].is_string());
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("new.txt"), "new").unwrap();
    wait_for_change(&mut services, &mut observation);
    assert_eq!(
        names(&services.call("fs.list", &json!({"path":"folder"}))),
        ["new.txt"]
    );

    fs::write(directory.join("new.txt"), "updated").unwrap();
    wait_for_query_result(
        &mut services,
        &mut observation,
        |services| services.call("fs.list", &json!({"path":"folder"})),
        |listing| listing["entries"][0]["size"] == 7,
    );
}

#[test]
fn file_observations_follow_replaced_parent_directories() {
    let fixture = Fixture::new();
    let directory = fixture.0.join("folder");
    let replacement = fixture.0.join("replacement");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("note.txt"), "old").unwrap();
    let mut services = fixture.services();
    let mut observation = observe(
        &mut services,
        "fs.preview",
        &json!({"path":"folder/note.txt"}),
    );
    assert_eq!(
        services.call("fs.preview", &json!({"path":"folder/note.txt"}))["text"],
        "old"
    );

    fs::create_dir(&replacement).unwrap();
    fs::write(replacement.join("note.txt"), "new").unwrap();
    fs::rename(&directory, fixture.0.join("previous")).unwrap();
    fs::rename(&replacement, &directory).unwrap();
    wait_for_change(&mut services, &mut observation);
    assert_eq!(
        services.call("fs.preview", &json!({"path":"folder/note.txt"}))["text"],
        "new"
    );

    fs::write(directory.join("note.txt"), "updated").unwrap();
    wait_for_change(&mut services, &mut observation);
    assert_eq!(
        services.call("fs.preview", &json!({"path":"folder/note.txt"}))["text"],
        "updated"
    );
}

#[cfg(unix)]
#[test]
fn file_observations_follow_retargeted_symbolic_link_directories() {
    let fixture = Fixture::new();
    for (directory, text) in [("first", "old"), ("second", "new")] {
        fs::create_dir(fixture.0.join(directory)).unwrap();
        fs::write(fixture.0.join(directory).join("note.txt"), text).unwrap();
    }
    std::os::unix::fs::symlink("first", fixture.0.join("alias")).unwrap();
    let mut services = fixture.services();
    let mut observation = observe(
        &mut services,
        "fs.preview",
        &json!({"path":"alias/note.txt"}),
    );
    assert_eq!(
        services.call("fs.preview", &json!({"path":"alias/note.txt"}))["text"],
        "old"
    );

    std::os::unix::fs::symlink("second", fixture.0.join("next-alias")).unwrap();
    fs::rename(fixture.0.join("next-alias"), fixture.0.join("alias")).unwrap();
    wait_for_change(&mut services, &mut observation);
    assert_eq!(
        services.call("fs.preview", &json!({"path":"alias/note.txt"}))["text"],
        "new"
    );

    fs::write(fixture.0.join("second/note.txt"), "updated").unwrap();
    wait_for_change(&mut services, &mut observation);
    assert_eq!(
        services.call("fs.preview", &json!({"path":"alias/note.txt"}))["text"],
        "updated"
    );
}

#[cfg(unix)]
#[test]
fn directory_observations_follow_retargeted_symbolic_links() {
    let fixture = Fixture::new();
    for directory in ["first", "second"] {
        fs::create_dir(fixture.0.join(directory)).unwrap();
    }
    fs::write(fixture.0.join("first/old.txt"), "old").unwrap();
    fs::write(fixture.0.join("second/new.txt"), "new").unwrap();
    std::os::unix::fs::symlink("first", fixture.0.join("alias")).unwrap();
    let mut services = fixture.services();
    let mut observation = observe(&mut services, "fs.list", &json!({"path":"alias"}));
    assert_eq!(
        names(&services.call("fs.list", &json!({"path":"alias"}))),
        ["old.txt"]
    );

    std::os::unix::fs::symlink("second", fixture.0.join("next-alias")).unwrap();
    fs::rename(fixture.0.join("next-alias"), fixture.0.join("alias")).unwrap();
    wait_for_change(&mut services, &mut observation);
    assert_eq!(
        names(&services.call("fs.list", &json!({"path":"alias"}))),
        ["new.txt"]
    );

    fs::write(fixture.0.join("second/later.txt"), "later").unwrap();
    wait_for_change(&mut services, &mut observation);
    assert_eq!(
        names(&services.call("fs.list", &json!({"path":"alias"}))),
        ["later.txt", "new.txt"]
    );
}

#[cfg(unix)]
#[test]
fn file_observations_follow_retargeted_intermediate_symbolic_links() {
    let fixture = Fixture::new();
    for (directory, text) in [("first", "old"), ("second", "new")] {
        fs::create_dir(fixture.0.join(directory)).unwrap();
        fs::write(fixture.0.join(directory).join("note.txt"), text).unwrap();
    }
    fs::create_dir(fixture.0.join("links")).unwrap();
    std::os::unix::fs::symlink("../first", fixture.0.join("links/current")).unwrap();
    std::os::unix::fs::symlink("links/current", fixture.0.join("alias")).unwrap();
    let mut services = fixture.services();
    let mut observation = observe(
        &mut services,
        "fs.preview",
        &json!({"path":"alias/note.txt"}),
    );
    assert_eq!(
        services.call("fs.preview", &json!({"path":"alias/note.txt"}))["text"],
        "old"
    );

    std::os::unix::fs::symlink("../second", fixture.0.join("links/next")).unwrap();
    fs::rename(
        fixture.0.join("links/next"),
        fixture.0.join("links/current"),
    )
    .unwrap();
    wait_for_change(&mut services, &mut observation);
    assert_eq!(
        services.call("fs.preview", &json!({"path":"alias/note.txt"}))["text"],
        "new"
    );
}

#[test]
fn diff_files_observations_distinguish_source_order_and_rename_identity() {
    use zess_git::{DiffSide, DiffSource, DiffTarget};

    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    let mut services = fixture.services();
    let request = QueryRequest::DiffFiles {
        render: Some(zess_git::DiffRenderOptions::default()),
        source: DiffSource::Changes {
            side: DiffSide::Unstaged,
        },
        files: vec![
            DiffTarget {
                path: "first.txt".into(),
                original_path: None,
            },
            DiffTarget {
                path: "second.txt".into(),
                original_path: None,
            },
        ],
    };
    let original = services.acquire_query(&request).unwrap();
    assert!(Arc::ptr_eq(
        &original,
        &services.acquire_query(&request).unwrap()
    ));
    let QueryRequest::DiffFiles { source, files, .. } = request else {
        unreachable!();
    };
    let mut reversed = files.clone();
    reversed.reverse();
    let mut renamed = files.clone();
    renamed[0].original_path = Some("old.txt".into());
    for request in [
        QueryRequest::DiffFiles {
            render: Some(zess_git::DiffRenderOptions::default()),
            source: DiffSource::Changes {
                side: DiffSide::Staged,
            },
            files: files.clone(),
        },
        QueryRequest::DiffFiles {
            render: Some(zess_git::DiffRenderOptions::default()),
            source: DiffSource::Commit {
                commit: "a".repeat(40),
            },
            files,
        },
        QueryRequest::DiffFiles {
            render: Some(zess_git::DiffRenderOptions::default()),
            source: source.clone(),
            files: reversed,
        },
        QueryRequest::DiffFiles {
            render: Some(zess_git::DiffRenderOptions::default()),
            source,
            files: renamed,
        },
    ] {
        assert!(!Arc::ptr_eq(
            &original,
            &services.acquire_query(&request).unwrap()
        ));
    }
}

#[test]
fn diff_file_observations_share_filesystem_watches_across_display_widths() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    let mut services = fixture.services();
    let mut request = QueryRequest::DiffFiles {
        source: zess_git::DiffSource::Changes {
            side: zess_git::DiffSide::Unstaged,
        },
        files: vec![zess_git::DiffTarget {
            path: "note.txt".into(),
            original_path: None,
        }],
        render: Some(zess_git::DiffRenderOptions {
            file_header: false,
            width: Some(44),
            pager: None,
        }),
    };
    let original = services.acquire_query(&request).unwrap();
    let QueryRequest::DiffFiles { render, .. } = &mut request else {
        unreachable!();
    };
    render.as_mut().unwrap().width = Some(120);
    assert!(Arc::ptr_eq(
        &original,
        &services.acquire_query(&request).unwrap()
    ));
}

#[test]
fn diff_observations_ignore_other_files_and_keep_watching_after_status_is_released() {
    let fixture = Fixture::new();
    let nested = fixture.0.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("note.txt"), "old\n").unwrap();
    fs::write(nested.join("other.txt"), "old\n").unwrap();
    git(&fixture.0, &["init", "--quiet"]);
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    let mut services = fixture.services();
    let args = json!({"path":"nested/note.txt"});
    let mut diff = observe(&mut services, "git.diff", &args);
    let mut status = observe(&mut services, "git.status", &json!({}));
    fs::write(nested.join("other.txt"), "changed\n").unwrap();
    wait_for_change(&mut services, &mut status);
    assert!(!diff.changed());
    drop(status);

    fs::write(nested.join("replacement.txt"), "new\n").unwrap();
    fs::rename(nested.join("replacement.txt"), nested.join("note.txt")).unwrap();
    wait_for_change(&mut services, &mut diff);
    let result = services.call("git.diff", &args);
    assert_eq!(result["path"], "nested/note.txt");
    assert_eq!(
        hunk_lines(result["text"].as_str().unwrap()),
        ["@@ -1 +1 @@", "-old", "+new"]
    );

    fs::write(nested.join("note.txt"), "updated\n").unwrap();
    wait_for_change(&mut services, &mut diff);
    let result = services.call("git.diff", &args);
    assert_eq!(result["path"], "nested/note.txt");
    assert_eq!(
        hunk_lines(result["text"].as_str().unwrap()),
        ["@@ -1 +1 @@", "-old", "+updated"]
    );
    drop(diff);
    assert_eq!(
        services.call("service.stats", &json!({}))["watched_paths"],
        0
    );
}

#[test]
fn concurrent_listings_and_previews_share_a_read_and_keep_their_own_display_options() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join(".gitignore"), "*.tmp\n").unwrap();
    fs::write(fixture.0.join("hidden.tmp"), "ignored").unwrap();
    fs::write(fixture.0.join("visible.txt"), "visible").unwrap();
    let mut services = fixture.services();
    let mut probe = ReadProbe::install(&mut services, 1);
    let listing = start(&mut services, "fs.list", &json!({"path":""}));
    assert_eq!(probe.wait_for_read(&mut services, listing), "");
    let preview = start(&mut services, "fs.preview", &json!({"path":"."}));
    let unfiltered = start(
        &mut services,
        "fs.preview",
        &json!({"path":"./", "show_ignored":true}),
    );
    probe.release();

    let listing_result = ready(&mut services, listing);
    let preview_result = ready(&mut services, preview);
    let unfiltered_result = ready(&mut services, unfiltered);
    assert_eq!(
        names(&listing_result),
        [".gitignore", "hidden.tmp", "visible.txt"]
    );
    assert_eq!(names(&preview_result), [".gitignore", "visible.txt"]);
    assert_eq!(names(&unfiltered_result), names(&listing_result));
    for (result, handle, path) in [
        (&listing_result, listing, ""),
        (&preview_result, preview, "."),
        (&unfiltered_result, unfiltered, "./"),
    ] {
        assert_eq!(result["handle"], handle);
        assert_eq!(result["path"], path);
    }
    assert_eq!(probe.count(), 1);
}

#[test]
fn cancelling_one_subscriber_preserves_the_other_subscribers_read() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "shared").unwrap();
    let mut services = fixture.services();
    let mut probe = ReadProbe::install(&mut services, 1);
    let cancelled = start(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    assert_eq!(probe.wait_for_read(&mut services, cancelled), "note.txt");
    let retained = start(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    assert_eq!(
        services.call("job.cancel", &json!({"handle":cancelled}))["status"],
        "cancelled"
    );
    probe.release();

    let result = ready(&mut services, retained);
    assert_eq!(result["text"], "shared");
    assert_eq!(result["handle"], retained);
    assert!(services.call("job.poll", &json!({"handle":cancelled}))["error"].is_string());
    assert_eq!(probe.count(), 1);
}

#[test]
fn subscribing_after_the_last_query_is_dropped_starts_a_fresh_read() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "old").unwrap();
    let mut services = fixture.services_without_watch_events();
    let mut probe = ReadProbe::install(&mut services, 1);
    let _observation = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    let request = QueryRequest::Preview {
        path: "note.txt".into(),
        show_ignored: false,
    };
    let mut cancelled = services.start_query(request.clone()).unwrap();
    probe.wait_for_task(&mut services, &mut cancelled);
    drop(cancelled);
    fs::write(fixture.0.join("note.txt"), "new").unwrap();

    let fresh = services.start_query(request).unwrap();
    assert_eq!(ready_native_value(&mut services, fresh)["text"], "new");
    probe.release();
    probe.resumed.recv_timeout(TIMEOUT).unwrap();
    let cached = start(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    assert_eq!(ready(&mut services, cached)["text"], "new");
    assert_eq!(probe.count(), 2);
}

#[test]
fn a_released_directory_read_fills_the_cache_without_a_subscriber() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("folder")).unwrap();
    fs::write(fixture.0.join("folder/child.txt"), "child").unwrap();
    fs::write(fixture.0.join("selected.txt"), "selected").unwrap();
    let mut services = fixture.services_without_watch_events();
    let mut probe = ReadProbe::install(&mut services, 1);
    let directory = QueryRequest::List {
        path: "folder".into(),
    };
    let mut released = services
        .start_retained_filesystem_read(directory.clone())
        .unwrap();
    assert_eq!(probe.wait_for_task(&mut services, &mut released), "folder");
    drop(released);
    assert!(services.cached_query(&directory).unwrap().is_none());

    let selected = start(&mut services, "fs.preview", &json!({"path":"selected.txt"}));
    assert_eq!(ready(&mut services, selected)["text"], "selected");
    probe.release();

    let deadline = Instant::now() + TIMEOUT;
    let result = loop {
        services.poll_changes().unwrap();
        if let Some(result) = services.cached_query(&directory).unwrap() {
            break result;
        }
        assert!(
            Instant::now() < deadline,
            "released read did not populate the cache"
        );
        thread::sleep(Duration::from_millis(1));
    };
    let QueryResult::Directory { entries, .. } = result else {
        panic!("cached listing did not contain a directory");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, "folder/child.txt");
    assert_eq!(probe.count(), 2);

    services.invalidate_fs();
    assert!(services.cached_query(&directory).unwrap().is_none());
}

#[test]
fn invalidation_keeps_subscribers_and_discards_a_late_old_snapshot() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "old").unwrap();
    let mut services = fixture.services_without_watch_events();
    let mut probe = ReadProbe::install(&mut services, 1);
    let _observation = observe(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    let original = start(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    probe.wait_for_read(&mut services, original);
    fs::write(fixture.0.join("note.txt"), "new").unwrap();
    assert_eq!(services.call("fs.invalidate", &json!({}))["revision"], 1);

    let fresh = start(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    assert_eq!(ready(&mut services, fresh)["text"], "new");
    probe.release();
    probe.resumed.recv_timeout(TIMEOUT).unwrap();
    let result = ready(&mut services, original);
    assert_eq!(result["text"], "new");
    assert_eq!(result["handle"], original);
    assert_eq!(
        services.call("fs.preview", &json!({"path":"note.txt"}))["text"],
        "new"
    );
    assert_eq!(probe.count(), 2);
}

#[test]
fn invalidation_refreshes_a_completed_subscription_that_has_not_been_polled() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "old").unwrap();
    let mut services = fixture.services_without_watch_events();
    let probe = ReadProbe::install(&mut services, 0);
    let first = start(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    let unpolled = start(&mut services, "fs.preview", &json!({"path":"note.txt"}));
    assert_eq!(ready(&mut services, first)["text"], "old");
    fs::write(fixture.0.join("note.txt"), "new").unwrap();
    services.call("fs.invalidate", &json!({}));

    let result = ready(&mut services, unpolled);
    assert_eq!(result["text"], "new");
    assert_eq!(result["handle"], unpolled);
    assert_eq!(probe.count(), 2);
}

#[test]
fn synchronous_previews_wait_for_the_existing_background_read() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "shared").unwrap();
    thread::scope(|scope| {
        let mut services = fixture.services();
        let mut probe = ReadProbe::install(&mut services, 1);
        let handle = start(&mut services, "fs.preview", &json!({"path":"note.txt"}));
        probe.wait_for_read(&mut services, handle);
        let (started_sender, started) = mpsc::channel();
        let (result_sender, result) = mpsc::channel();
        let reader = scope.spawn(move || {
            started_sender.send(()).unwrap();
            let preview = services.call("fs.preview", &json!({"path":"note.txt"}));
            let _ = result_sender.send(preview);
            services
        });
        started.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(
            result.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        probe.release();
        let synchronous = result.recv_timeout(TIMEOUT).unwrap();
        let mut services = reader.join().unwrap();
        assert_eq!(synchronous["text"], "shared");
        let asynchronous = ready(&mut services, handle);
        assert_eq!(asynchronous["text"], "shared");
        assert_eq!(asynchronous["handle"], handle);
        assert_ne!(synchronous["handle"], asynchronous["handle"]);
        assert_eq!(probe.count(), 1);
    });
}

#[test]
fn cached_previews_preserve_directory_requirements_in_path_aliases() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "text").unwrap();
    fs::create_dir(fixture.0.join("folder")).unwrap();
    fs::write(fixture.0.join("folder/child.txt"), "child").unwrap();
    let mut services = fixture.services();
    assert_eq!(
        services.call("fs.preview", &json!({"path":"note.txt"}))["text"],
        "text"
    );

    for path in ["note.txt/", "note.txt/."] {
        let synchronous = services.call("fs.preview", &json!({"path":path}));
        assert_eq!(synchronous["error"], format!("not a directory: {path}"));
        let handle = start(&mut services, "fs.preview", &json!({"path":path}));
        let deadline = Instant::now() + TIMEOUT;
        let asynchronous = loop {
            let result = services.call("job.poll", &json!({"handle":handle}));
            if result["status"] == "ready" {
                break result["result"].clone();
            }
            assert_eq!(result["status"], "pending", "{result}");
            assert!(Instant::now() < deadline, "job {handle} timed out");
            thread::yield_now();
        };
        assert_eq!(asynchronous["error"], format!("not a directory: {path}"));
    }

    assert_eq!(
        services.call("fs.preview", &json!({"path":"./note.txt"}))["text"],
        "text"
    );
    let file = start(&mut services, "fs.preview", &json!({"path":"./note.txt"}));
    assert_eq!(ready(&mut services, file)["text"], "text");
    for path in ["folder/", "folder/."] {
        let synchronous = services.call("fs.preview", &json!({"path":path}));
        assert_eq!(synchronous["kind"], "directory");
        assert_eq!(names(&synchronous), ["child.txt"]);
        let handle = start(&mut services, "fs.preview", &json!({"path":path}));
        let asynchronous = ready(&mut services, handle);
        assert_eq!(asynchronous["kind"], "directory");
        assert_eq!(names(&asynchronous), ["child.txt"]);
    }
}
