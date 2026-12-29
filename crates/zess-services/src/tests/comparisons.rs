use zess_git::ComparisonContent;
use zess_watcher::WatchEventKind::ModifyData;

use super::*;
use crate::{ComparisonFile, FileRead, IndexDocument};

fn comparison_text(services: &mut NativeServices, task: &mut QueryTask) -> String {
    let QueryResult::ComparisonFile(ComparisonFile::Text(text)) = ready_query(services, task)
    else {
        panic!("expected a text comparison");
    };
    text.to_string()
}

#[test]
fn comparison_read_survives_one_subscriber_leaving_and_reuses_the_result() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "first").unwrap();
    let mut services = fixture.services_without_watch_events();
    let mut probe = ReadProbe::install(&mut services, 1);
    let request = QueryRequest::ReadComparisonFile { path: path.clone() };
    let mut first = services.start_query(request.clone()).unwrap();
    probe.wait_for_task(&mut services, &mut first);
    let mut second = services.start_query(request.clone()).unwrap();
    assert!(matches!(
        services.poll_query(&mut second).unwrap(),
        QueryPoll::Pending
    ));
    drop(first);
    probe.release();
    assert_eq!(comparison_text(&mut services, &mut second), "first");
    let mut cached = services.start_query(request.clone()).unwrap();
    assert_eq!(comparison_text(&mut services, &mut cached), "first");
    assert_eq!(probe.count(), 1);

    let mut file = services
        .start_query(QueryRequest::ReadFile { path: path.clone() })
        .unwrap();
    let QueryResult::FileRead {
        file: FileRead::Present { target, text },
    } = ready_query(&mut services, &mut file)
    else {
        panic!("opening the same path should return a regular file read");
    };
    assert_eq!(target, path);
    assert_eq!(text, "first");

    fs::write(&path, "second").unwrap();
    services.invalidate_fs();
    let mut changed = services.start_query(request).unwrap();
    assert_eq!(comparison_text(&mut services, &mut changed), "second");
}

#[test]
fn a_shared_comparison_failure_does_not_prevent_a_fresh_read() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::create_dir(&path).unwrap();
    let mut services = fixture.services_without_watch_events();
    let request = QueryRequest::ReadComparisonFile { path: path.clone() };
    let mut first = services.start_query(request.clone()).unwrap();
    let mut second = services.start_query(request.clone()).unwrap();
    let check_failure = |services: &mut NativeServices, task: &mut QueryTask| {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let QueryPoll::Ready(result) = services.poll_query(task).unwrap() {
                let error = result.unwrap_err();
                let cause = error
                    .chain()
                    .find_map(|cause| cause.downcast_ref::<std::io::Error>());
                assert_eq!(
                    cause.map(std::io::Error::kind),
                    Some(std::io::ErrorKind::InvalidInput)
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "comparison failure should reach the subscriber"
            );
            thread::yield_now();
        }
    };
    check_failure(&mut services, &mut first);
    fs::remove_dir(&path).unwrap();
    fs::write(&path, "available").unwrap();
    let mut retry = services.start_query(request).unwrap();
    assert_eq!(comparison_text(&mut services, &mut retry), "available");
    check_failure(&mut services, &mut second);
}

#[test]
fn file_change_during_a_shared_read_discards_the_old_result_for_both_subscribers() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "before").unwrap();
    let watches = Arc::new(ManualWatches::default());
    let mut services = NativeServices::with_backends(
        &fixture.0,
        Arc::new(NativeFileSystem),
        Arc::new(SystemProcessRunner),
        watches.clone(),
    )
    .unwrap();
    let mut probe = ReadProbe::install(&mut services, 1);
    let request = QueryRequest::ReadComparisonFile { path: path.clone() };
    let mut first = services.start_query(request.clone()).unwrap();
    probe.wait_for_task(&mut services, &mut first);
    let mut second = services.start_query(request).unwrap();
    fs::write(&path, "after").unwrap();
    watches.file_event(path, ModifyData);
    probe.release();
    assert_eq!(comparison_text(&mut services, &mut first), "after");
    assert_eq!(comparison_text(&mut services, &mut second), "after");
    assert_eq!(probe.count(), 2);
}

#[test]
fn staged_comparisons_distinguish_original_paths_and_follow_index_changes() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("old.txt"), "baseline\n").unwrap();
    git(&fixture.0, &["add", "old.txt"]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    let path = fixture.0.join("new.txt");
    fs::write(&path, "staged\n").unwrap();
    git(&fixture.0, &["add", "new.txt"]);
    let watches = Arc::new(ManualWatches::default());
    let mut services = NativeServices::with_backends(
        &fixture.0,
        Arc::new(NativeFileSystem),
        Arc::new(SystemProcessRunner),
        watches.clone(),
    )
    .unwrap();
    let probe = ReadProbe::install(&mut services, 0);
    for _ in 0..2 {
        assert_eq!(
            staged_text(&mut services, "new.txt", Some("old.txt".into())),
            ("baseline\n".into(), "staged\n".into())
        );
        assert_eq!(
            staged_text(&mut services, "new.txt", None),
            (String::new(), "staged\n".into())
        );
    }
    assert_eq!(probe.count(), 2);
    fs::write(&path, "updated\n").unwrap();
    git(&fixture.0, &["add", "new.txt"]);
    watches.file_event(fixture.0.join(".git/index"), ModifyData);
    assert_eq!(
        staged_text(&mut services, "new.txt", Some("old.txt".into())),
        ("baseline\n".into(), "updated\n".into())
    );
}

#[test]
fn index_text_is_shared_only_while_subscribers_are_reading() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    let path = fixture.0.join("note.txt");
    fs::write(&path, "first\n").unwrap();
    git(&fixture.0, &["add", "note.txt"]);
    let mut services = fixture.services_without_watch_events();
    let probe = ReadProbe::install(&mut services, 0);
    let request = QueryRequest::IndexDocument {
        target: zess_git::DiffTarget {
            path: "note.txt".into(),
            original_path: None,
        },
    };
    let index_text = |services: &mut NativeServices, task: &mut QueryTask| {
        let QueryResult::IndexDocument(IndexDocument::Present(ComparisonContent::Text(snapshot))) =
            ready_query(services, task)
        else {
            panic!("expected a text index snapshot");
        };
        snapshot.text
    };
    let mut first = services.start_query(request.clone()).unwrap();
    let mut second = services.start_query(request.clone()).unwrap();
    assert_eq!(index_text(&mut services, &mut first), "first\n");
    assert_eq!(index_text(&mut services, &mut second), "first\n");
    assert_eq!(probe.count(), 1);

    fs::write(&path, "second\n").unwrap();
    git(&fixture.0, &["add", "note.txt"]);
    let mut current = services.start_query(request).unwrap();
    assert_eq!(index_text(&mut services, &mut current), "second\n");
}
