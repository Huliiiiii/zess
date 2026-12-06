use std::fs::Metadata;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use zess_git::{DiffSide, DiffTarget};
use zess_platform::{
    DirectoryEntry, FileSystem, NativeFileSystem, NativeWatchBackend, SystemProcessRunner,
    WalkOptions,
};
use zess_protocol::document::{DocumentChange, DocumentEvent, DocumentRequest};
use zess_protocol::resource::{GitComparisonOutcome, ResourceEvent, ResourceUpdateKind};
use zess_services::NativeServices;

use super::*;

#[derive(Default)]
struct ComparisonReadGate {
    read: Mutex<Option<(Sender<()>, Receiver<()>)>>,
}

impl FileSystem for ComparisonReadGate {
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        NativeFileSystem.read(path)
    }

    fn open_read(&self, path: &Path) -> io::Result<Box<dyn Read + Send>> {
        let file = NativeFileSystem.open_read(path)?;
        if path.file_name().is_some_and(|name| name == "changed.txt") {
            let gate = self.read.lock().unwrap().take();
            if let Some((started, release)) = gate
                && started.send(()).is_ok()
            {
                let _ = release.recv();
            }
        }
        Ok(file)
    }

    fn create_new(&self, path: &Path) -> io::Result<()> {
        NativeFileSystem.create_new(path)
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        NativeFileSystem.write(path, bytes)
    }

    fn save_file(
        &self,
        path: &Path,
        previous: Option<(&Path, &[u8])>,
        bytes: &[u8],
    ) -> io::Result<PathBuf> {
        NativeFileSystem.save_file(path, previous, bytes)
    }

    fn append(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        NativeFileSystem.append(path, bytes)
    }

    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        NativeFileSystem.metadata(path)
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<Metadata> {
        NativeFileSystem.symlink_metadata(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirectoryEntry>> {
        NativeFileSystem.read_dir(path)
    }

    fn walk_directory(&self, path: &Path, options: WalkOptions) -> Result<Vec<PathBuf>> {
        NativeFileSystem.walk_directory(path, options)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        NativeFileSystem.canonicalize(path)
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        NativeFileSystem.create_dir(path)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        NativeFileSystem.create_dir_all(path)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        NativeFileSystem.remove_file(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        NativeFileSystem.remove_dir(path)
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        NativeFileSystem.remove_dir_all(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        NativeFileSystem.rename(from, to)
    }

    fn copy(&self, from: &Path, to: &Path) -> io::Result<u64> {
        NativeFileSystem.copy(from, to)
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        NativeFileSystem.read_link(path)
    }
}

#[test]
fn a_pending_worktree_read_allows_edits_and_reuses_the_edited_document() {
    use super::super::documents::event;
    use cache::{git, page_input};

    let filesystem = Arc::new(ComparisonReadGate::default());
    let session_filesystem = filesystem.clone();
    let server = Server::start_with("keep", move |workspace, config| {
        let services = NativeServices::with_backends(
            &workspace,
            session_filesystem,
            Arc::new(SystemProcessRunner),
            Arc::new(NativeWatchBackend),
        )?;
        Session::with_services(workspace, &[], Some(config), services)
    });
    git(&server, &["init", "--quiet"]);
    let path = server.root.join("changed.txt");
    fs::write(&path, "index\n").unwrap();
    git(&server, &["add", "changed.txt"]);
    git(&server, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(&path, "worktree\n").unwrap();

    let (mut client, _) = Client::attach(&server, "editor");
    let sidebar = PageId {
        context_epoch: client.epoch,
        sequence: 1,
    };
    client.subscribe(1, sidebar, "git-sidebar", "file:changed.txt");
    let (started, reading) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    *filesystem.read.lock().unwrap() = Some((started, wait));
    client.send(&ClientMessage::Resource {
        request: ResourceRequest::Update {
            subscription_id: 1,
            input: page_input(1, "file:changed.txt"),
            event: ResourceEvent::OpenGitComparison {
                side: DiffSide::Unstaged,
                target: DiffTarget {
                    path: "changed.txt".into(),
                    original_path: None,
                },
            },
        },
    });
    reading.recv_timeout(Duration::from_secs(5)).unwrap();

    client.command(1, CommandAction::OpenDocument { path: None });
    assert!(matches!(
        client.result(1),
        OperationResult::Completed {
            outcome: CommandOutcome::DocumentOpened { .. },
            ..
        }
    ));
    client.command(
        2,
        CommandAction::OpenDocument {
            path: Some("changed.txt".into()),
        },
    );
    let OperationResult::Completed {
        outcome: CommandOutcome::DocumentOpened { buffer_id },
        ..
    } = client.result(2)
    else {
        panic!("ordinary open should complete during the comparison read");
    };
    client.send(&ClientMessage::Document(DocumentRequest::Read {
        buffer_id,
    }));
    let DocumentEvent::Snapshot(opened) = event(&mut client.reader) else {
        panic!("expected the open document");
    };
    assert_eq!(opened.text, "worktree\n");
    client.send(&ClientMessage::Document(DocumentRequest::Edit {
        buffer_id,
        sequence: 1,
        base_version: opened.version,
        origin: None,
        changes: vec![DocumentChange {
            start: 0,
            end: 8,
            insert: "live edit".into(),
        }],
    }));
    let DocumentEvent::Applied { version, .. } = event(&mut client.reader) else {
        panic!("edit should complete before releasing the comparison read");
    };
    drop(release);

    loop {
        if let ServerMessage::Resource { update } = receive(&mut client.reader)
            && update.subscription_id == 1
            && let ResourceUpdateKind::GitComparison(outcome) = update.kind
        {
            let GitComparisonOutcome::Document(comparison) = outcome else {
                panic!("expected the worktree comparison document");
            };
            assert_eq!(comparison.buffer_id, buffer_id);
            break;
        }
    }
    client.send(&ClientMessage::Document(DocumentRequest::Read {
        buffer_id,
    }));
    let DocumentEvent::Snapshot(reused) = event(&mut client.reader) else {
        panic!("expected the same document after comparison publication");
    };
    assert_eq!(reused.version, version);
    assert_eq!(reused.text, "live edit\n");
    client.detach();
}
