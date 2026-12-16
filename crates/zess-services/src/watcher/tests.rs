#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use zess_platform::{NativeFileSystem, SystemProcessRunner};
use zess_watcher::{WatchEvent, WatchEventKind};

use super::Observation;
use crate::tests::{ManualWatches, wait_for_change};

struct Directory(PathBuf);

impl Directory {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("zess-watch-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn rescans_recover_missed_symbolic_link_changes_and_observe_the_new_target() {
    let directory = Directory::new("rescan-link");
    for (name, text) in [("first", "old"), ("second", "new")] {
        fs::create_dir(directory.0.join(name)).unwrap();
        fs::write(directory.0.join(name).join("note.txt"), text).unwrap();
    }
    std::os::unix::fs::symlink("first", directory.0.join("alias")).unwrap();
    let watches = Arc::new(ManualWatches::default());
    let mut services = crate::NativeServices::with_backends(
        &directory.0,
        Arc::new(NativeFileSystem),
        Arc::new(SystemProcessRunner),
        watches.clone(),
    )
    .unwrap();
    let request = crate::QueryRequest::Preview {
        path: "alias/note.txt".into(),
        show_ignored: false,
    };
    let query = services.acquire_query(&request).unwrap();
    services.wait_for_registration(&query).unwrap();
    let mut observation = Observation::new(query.clone());

    std::os::unix::fs::symlink("second", directory.0.join("next-alias")).unwrap();
    fs::rename(directory.0.join("next-alias"), directory.0.join("alias")).unwrap();
    watches.emit(WatchEvent {
        paths: Vec::new(),
        kind: WatchEventKind::Other,
        rescan: true,
    });
    wait_for_change(&mut services, &mut observation);
    services.wait_for_registration(&query).unwrap();
    assert_eq!(
        services.call("fs.preview", &serde_json::json!({"path":"alias/note.txt"}))["text"],
        "new"
    );

    let target = directory.0.join("second/note.txt");
    fs::write(&target, "updated").unwrap();
    watches.file_event(target, WatchEventKind::ModifyData);
    wait_for_change(&mut services, &mut observation);
    assert_eq!(
        services.call("fs.preview", &serde_json::json!({"path":"alias/note.txt"}))["text"],
        "updated"
    );
}
