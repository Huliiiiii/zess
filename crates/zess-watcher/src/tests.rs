use std::fs;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use super::{NativeWatchBackend, Watch, WatchRegistry};

#[test]
fn narrowing_a_tree_rechecks_only_subscriptions_that_lost_coverage() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let project = root.join("project");
    let src = project.join("src");
    fs::create_dir_all(&src).unwrap();

    let registry = WatchRegistry::new(Arc::new(NativeWatchBackend));
    let tree = registry
        .subscribe(vec![Watch::Tree(project)], |_, _| {})
        .unwrap();
    let (rescan_tx, rescan_rx) = mpsc::channel();
    let _files = registry
        .subscribe(
            vec![
                Watch::Exact(src.join("note.txt")),
                Watch::Exact(root.join("other.txt")),
            ],
            move |event, watch| {
                if event.rescan
                    && let Watch::Exact(path) = watch
                {
                    rescan_tx.send(path.clone()).unwrap();
                }
            },
        )
        .unwrap();

    drop(tree);
    registry.reconcile().unwrap();
    assert_eq!(
        rescan_rx.try_iter().collect::<Vec<_>>(),
        [src.join("note.txt")]
    );
}

#[test]
fn a_failed_registration_leaves_other_files_observable() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let file = root.join("note.txt");
    fs::write(&file, "original").unwrap();
    let registry = WatchRegistry::new(Arc::new(NativeWatchBackend));
    let (changed_tx, changed_rx) = mpsc::channel();
    let _watch = registry
        .subscribe(vec![Watch::Exact(file.clone())], move |event, _| {
            if !event.rescan {
                let _ = changed_tx.send(());
            }
        })
        .unwrap();

    assert!(
        registry
            .subscribe(vec![Watch::Directory(root.join("missing"))], |_, _| {})
            .is_err()
    );
    fs::write(file, "updated").unwrap();
    changed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
}
