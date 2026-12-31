mod cache;
mod worktree_loading;

use std::fmt::Write as _;

use serde_json::json;
use zess_plugin::{HostRequest, ItemNavigation, ItemSelection};
use zess_protocol::{
    CommandTarget, SessionSnapshot,
    resource::{PageCommandInput, PageId, PageInput, PageSource, ResourceEvent, ResourceRequest},
    workspace_view::{DocumentLayer, DocumentPane, WorkspaceView},
};

use super::*;

struct Client {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    instance: ServerInstanceId,
    session: SessionId,
    epoch: u64,
}

impl Client {
    fn attach(server: &Server, client_id: &str) -> (Self, SessionSnapshot) {
        let AttachedClient {
            stream,
            reader,
            server_instance,
            context_epoch,
            session_id,
            state,
            ..
        } = server.attach(client_id, AttachOptions::default());
        (
            Self {
                stream,
                reader,
                instance: server_instance,
                session: session_id,
                epoch: context_epoch,
            },
            state,
        )
    }

    fn send(&mut self, message: &ClientMessage) {
        framing::write(&mut self.stream, message).unwrap();
    }

    fn subscribe(
        &mut self,
        subscription_id: u64,
        page_id: PageId,
        kind: &str,
        path: &str,
    ) -> PageCommandInput {
        let mut input = PageInput {
            generation: 0,
            mode: "normal".into(),
            selection: ItemSelection::default(),
            register: None,
            filter: None,
            source_buffer: None,
            width: 80,
            active: true,
            preview_width: 39,
            preview_height: 22,
        };
        self.send(&ClientMessage::Resource {
            request: ResourceRequest::Subscribe {
                subscription_id,
                page_id,
                clone_from: None,
                source: PageSource {
                    kind: kind.into(),
                    argument: json!({}),
                },
                input: input.clone(),
            },
        });
        let item_source_revision = loop {
            if let ServerMessage::Resource { update } = receive(&mut self.reader)
                && update.subscription_id == subscription_id
                && (kind != "git-sidebar" || update.output.item_source_revision.is_some())
                && (if kind == "files" {
                    workspace_files_contains(&update, path)
                } else {
                    update
                        .output
                        .display
                        .as_ref()
                        .is_some_and(|display| display.rows.iter().any(|row| row.id == path))
                })
            {
                break update.output.item_source_revision;
            }
        };
        let selection = ItemSelection {
            primary: Some(path.into()),
            anchor: Some(path.into()),
            selected: vec![path.into()],
        };
        if kind == "files" {
            input.generation += 1;
            input.selection = selection.clone();
            self.send(&ClientMessage::Resource {
                request: ResourceRequest::Update {
                    subscription_id,
                    input: input.clone(),
                    event: ResourceEvent::Select {
                        navigation: ItemNavigation::Jump,
                    },
                },
            });
        }
        PageCommandInput {
            generation: input.generation,
            selection,
            item_source_revision,
            register: None,
        }
    }

    fn stack_documents(&mut self, buffers: Vec<u64>) {
        self.send(&ClientMessage::Resource {
            request: ResourceRequest::StackDocuments { buffers },
        });
    }

    fn command(&mut self, id: u64, action: CommandAction) {
        self.send(&ClientMessage::Command {
            request_id: RequestId(id),
            server_instance: self.instance.clone(),
            action,
        });
    }

    fn request_file_layer(&mut self, path: &str) -> PageId {
        let page_id = PageId {
            context_epoch: self.epoch,
            sequence: 1,
        };
        let input = self.subscribe(1, page_id, "files", path);
        self.command(
            1,
            CommandAction::Invoke {
                document: None,
                target: CommandTarget::Page {
                    subscription_id: 1,
                    input,
                },
                name: "files.edit-layer".into(),
                argument: json!({}),
            },
        );
        page_id
    }

    fn result(&mut self, id: u64) -> OperationResult {
        loop {
            if let ServerMessage::CommandResult {
                request_id, result, ..
            } = receive(&mut self.reader)
                && request_id == RequestId(id)
                && result != OperationResult::Pending
            {
                return result;
            }
        }
    }

    fn detach(mut self) {
        self.send(&ClientMessage::Detach);
        self.reader.read_to_end(&mut Vec::new()).unwrap();
    }
}

#[test]
fn force_close_observes_live_entries_before_workspace_checkpoints() {
    use zess_protocol::document::{DocumentChange, DocumentEvent, DocumentRequest};
    use zess_protocol::workspace_view::{Layer, LayerContent};

    let server = Server::start("keep");
    let (mut first, _) = Client::attach(&server, "first");
    let path = server.root.join("shared.txt");
    fs::write(&path, "base").unwrap();
    first.command(
        1,
        CommandAction::OpenDocument {
            path: Some("shared.txt".into()),
        },
    );
    let OperationResult::Completed {
        outcome: CommandOutcome::DocumentOpened { buffer_id },
        ..
    } = first.result(1)
    else {
        panic!("the shared file should open");
    };
    let (mut second, _) = Client::attach(&server, "second");
    let initial = documents::read_document(&mut second.stream, &mut second.reader, buffer_id);
    second.stack_documents(vec![buffer_id]);
    second.send(&ClientMessage::Document(DocumentRequest::Edit {
        buffer_id,
        sequence: 1,
        base_version: initial.version,
        origin: None,
        changes: vec![DocumentChange {
            start: 0,
            end: 0,
            insert: "edited ".into(),
        }],
    }));
    assert!(matches!(
        documents::event(&mut second.reader),
        DocumentEvent::Applied { .. }
    ));
    first.command(2, CommandAction::DiscardDocument { buffer_id });
    assert!(matches!(
        first.result(2),
        OperationResult::Completed {
            outcome: CommandOutcome::Applied,
            ..
        }
    ));
    let shared = documents::read_document(&mut first.stream, &mut first.reader, buffer_id);
    assert_eq!(shared.text, "edited base");
    assert!(shared.modified);

    second.send(&ClientMessage::SaveWorkspaceView {
        view: WorkspaceView {
            stacks: [(
                1,
                vec![Layer {
                    id: 1,
                    temporary: false,
                    content: LayerContent::Document {
                        buffer_id,
                        position: None,
                    },
                }],
            )]
            .into(),
            ..Default::default()
        },
    });
    second.stack_documents(vec![]);
    // The read orders the release before the other connection's discard.
    let retained = documents::read_document(&mut second.stream, &mut second.reader, buffer_id);
    assert_eq!(retained.text, "edited base");
    first.stack_documents(vec![buffer_id]);
    first.command(
        3,
        CommandAction::ForceClientExit {
            buffers: vec![buffer_id],
            models: vec![],
        },
    );
    assert!(matches!(
        first.result(3),
        OperationResult::Completed {
            outcome: CommandOutcome::Applied,
            ..
        }
    ));
    assert!(matches!(
        receive(&mut first.reader),
        ServerMessage::Detached {
            disposition: ClientExitDisposition::Retained
        }
    ));
    let DocumentEvent::Snapshot(snapshot) = documents::event(&mut second.reader) else {
        panic!("the subscribed reader should observe the discard");
    };
    assert_eq!(snapshot.text, "base");
    assert!(!snapshot.modified);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The scenario opens a comparison, resolves a symbol from its outline, and checks that the jump targets that comparison document."
)]
fn outline_opens_and_jumps_to_a_symbol_in_the_git_comparison_document() {
    use cache::{git, page_input};
    use zess_git::{DiffSide, DiffTarget};
    use zess_protocol::resource::{GitComparisonOutcome, ResourceEvent, ResourceUpdateKind};

    let server = Server::start("keep");
    git(&server, &["init", "--quiet"]);
    let path = server.root.join("changed.rs");
    fs::write(&path, "fn original() {}\n").unwrap();
    git(&server, &["add", "changed.rs"]);
    git(&server, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(&path, "fn original() {}\n\nfn added_symbol() {}\n").unwrap();

    let (mut client, _) = Client::attach(&server, "editor");
    let sidebar = PageId {
        context_epoch: client.epoch,
        sequence: 1,
    };
    client.subscribe(1, sidebar, "git-sidebar", "file:changed.rs");
    client.send(&ClientMessage::Resource {
        request: ResourceRequest::Update {
            subscription_id: 1,
            input: page_input(1, "file:changed.rs"),
            event: ResourceEvent::OpenGitComparison {
                side: DiffSide::Unstaged,
                target: DiffTarget {
                    path: "changed.rs".into(),
                    original_path: None,
                },
            },
        },
    });
    let buffer_id = loop {
        if let ServerMessage::Resource { update } = receive(&mut client.reader)
            && let ResourceUpdateKind::GitComparison(outcome) = update.kind
        {
            let GitComparisonOutcome::Document(document) = outcome else {
                panic!("expected a Git comparison document");
            };
            break document.buffer_id;
        }
    };

    client.command(
        1,
        CommandAction::Invoke {
            document: None,
            target: CommandTarget::Document { buffer_id },
            name: "outline".into(),
            argument: json!({}),
        },
    );
    let OperationResult::Completed {
        outcome:
            CommandOutcome::ClientRequest {
                request: HostRequest::OpenBuffer { kind, argument, .. },
            },
        ..
    } = client.result(1)
    else {
        panic!("outline should open from the comparison document");
    };
    let outline = PageId {
        context_epoch: client.epoch,
        sequence: 2,
    };
    let source = PageSource {
        kind: kind.into(),
        argument,
    };
    let input = PageInput {
        source_buffer: Some(buffer_id),
        selection: ItemSelection::default(),
        ..page_input(0, "")
    };
    client.send(&ClientMessage::Resource {
        request: ResourceRequest::Subscribe {
            subscription_id: 2,
            page_id: outline,
            clone_from: None,
            source: source.clone(),
            input: input.clone(),
        },
    });
    let symbol = loop {
        if let ServerMessage::Resource { update } = receive(&mut client.reader)
            && update.subscription_id == 2
        {
            let display = update.output.display.expect("outline rows");
            break display
                .rows
                .into_iter()
                .find(|row| row.text.contains("added_symbol"))
                .expect("symbol in the comparison's changed file")
                .id;
        }
    };
    client.command(
        2,
        CommandAction::Invoke {
            document: None,
            target: CommandTarget::Page {
                subscription_id: 2,
                input: PageCommandInput {
                    selection: ItemSelection {
                        primary: Some(symbol.clone()),
                        anchor: Some(symbol.clone()),
                        selected: vec![symbol],
                    },
                    ..Default::default()
                },
            },
            name: "outline.open".into(),
            argument: json!({}),
        },
    );
    assert!(matches!(
        client.result(2),
        OperationResult::Completed {
            outcome: CommandOutcome::PageApplied { document: Some(document), .. },
            ..
        } if document.buffer_id == buffer_id && document.line == 2
    ));
    client.send(&ClientMessage::Resource {
        request: ResourceRequest::Release { subscription_id: 2 },
    });
    client.send(&ClientMessage::Resource {
        request: ResourceRequest::Subscribe {
            subscription_id: 3,
            page_id: outline,
            clone_from: None,
            source,
            input,
        },
    });
    loop {
        if let ServerMessage::Resource { update } = receive(&mut client.reader)
            && update.subscription_id == 3
        {
            assert!(
                update
                    .output
                    .display
                    .expect("retained outline rows")
                    .rows
                    .iter()
                    .any(|row| row.text.contains("added_symbol"))
            );
            break;
        }
    }
    client.detach();
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The stage request and its replay share one edited document revision so the receipt, Index, and saved worktree can be checked against it."
)]
fn staging_from_the_git_comparison_uses_the_selected_document_revision() {
    use super::documents::event;
    use cache::{git, page_input};
    use zess_protocol::{
        document::{DocumentChange, DocumentEvent, DocumentRequest},
        resource::{
            DocumentStage, GitComparison, GitComparisonOutcome, ResourceEvent, ResourceUpdateKind,
        },
    };

    let server = Server::start("keep");
    git(&server, &["init", "--quiet"]);
    let path = server.root.join("note.txt");
    fs::write(&path, "one\ntwo\nthree\n").unwrap();
    git(&server, &["add", "note.txt"]);
    git(&server, &["commit", "--quiet", "-m", "baseline"]);
    let disk = "one\nTWO ON DISK\nthree\n";
    fs::write(&path, disk).unwrap();
    let (mut client, _) = Client::attach(&server, "editor");
    let page_id = PageId {
        context_epoch: client.epoch,
        sequence: 1,
    };
    client.subscribe(1, page_id, "git-sidebar", "file:note.txt");
    client.send(&ClientMessage::Resource {
        request: ResourceRequest::Update {
            subscription_id: 1,
            input: page_input(1, "file:note.txt"),
            event: ResourceEvent::OpenGitComparison {
                side: zess_git::DiffSide::Unstaged,
                target: zess_git::DiffTarget {
                    path: "note.txt".into(),
                    original_path: None,
                },
            },
        },
    });
    let comparison = loop {
        if let ServerMessage::Resource { update } = receive(&mut client.reader)
            && let ResourceUpdateKind::GitComparison(outcome) = update.kind
        {
            let GitComparisonOutcome::Document(document) = outcome else {
                panic!("expected a Git comparison document");
            };
            break document;
        }
    };
    let buffer_id = comparison.buffer_id;
    let GitComparison::Unstaged {
        baseline: index, ..
    } = comparison.comparison
    else {
        panic!("expected the worktree comparison against the Index");
    };
    assert_eq!(index.text, "one\ntwo\nthree\n");

    client.send(&ClientMessage::Document(DocumentRequest::Read {
        buffer_id,
    }));
    let DocumentEvent::Snapshot(original) = event(&mut client.reader) else {
        panic!("expected the worktree document");
    };
    assert_eq!(original.text, disk);
    let edit = "ONE FROM EDITOR\nTWO ON DISK\nTHREE FROM EDITOR\n";
    client.send(&ClientMessage::Document(DocumentRequest::Edit {
        buffer_id,
        sequence: 1,
        base_version: original.version,
        changes: vec![DocumentChange {
            start: 0,
            end: disk.chars().count(),
            insert: edit.into(),
        }],
        origin: None,
    }));
    let DocumentEvent::Applied {
        version,
        modified: true,
        ..
    } = event(&mut client.reader)
    else {
        panic!("expected dirty document at the edited revision");
    };
    client.send(&ClientMessage::Document(DocumentRequest::Stage {
        buffer_id,
        sequence: 2,
        version: original.version,
        request: DocumentStage {
            index: index.index.clone(),
            changes: vec![zess_git::LineChange {
                original: 0..1,
                modified: 0..1,
            }],
        },
    }));
    assert!(
        matches!(event(&mut client.reader), DocumentEvent::Conflict { current, .. } if current.version == version)
    );
    assert_eq!(git(&server, &["show", ":note.txt"]), "one\ntwo\nthree");
    assert_eq!(fs::read_to_string(&path).unwrap(), disk);

    fs::write(&path, "external edit\n").unwrap();
    client.send(&ClientMessage::Document(DocumentRequest::Stage {
        buffer_id,
        sequence: 3,
        version,
        request: DocumentStage {
            index: index.index.clone(),
            changes: vec![zess_git::LineChange {
                original: 0..1,
                modified: 0..1,
            }],
        },
    }));
    assert!(matches!(
        event(&mut client.reader),
        DocumentEvent::Failed { .. }
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "external edit\n");
    assert_eq!(git(&server, &["show", ":note.txt"]), "one\ntwo\nthree");
    fs::write(&path, disk).unwrap();

    let stage = ClientMessage::Document(DocumentRequest::Stage {
        buffer_id,
        sequence: 4,
        version,
        request: DocumentStage {
            index: index.index,
            changes: vec![zess_git::LineChange {
                original: 0..1,
                modified: 0..1,
            }],
        },
    });
    client.send(&stage);
    let receipt = event(&mut client.reader);
    let DocumentEvent::Staged {
        version: staged_version,
        snapshot: baseline,
        git_worktree: Ok(snapshot),
        ..
    } = &receipt
    else {
        panic!("staging should return the written Index and its worktree inventory");
    };
    assert!(*staged_version > version);
    assert_eq!(baseline.text, "ONE FROM EDITOR\ntwo\nthree\n");
    assert_eq!(
        baseline.staged.as_ref().unwrap().changes,
        [zess_git::LineChange {
            original: 0..1,
            modified: 0..1
        }]
    );
    let delta = snapshot
        .delta
        .as_ref()
        .expect("staging should return an incremental status update");
    assert_eq!(delta.changed_comparisons, ["note.txt"]);
    let note = delta
        .upserted
        .iter()
        .find(|entry| entry.path == "note.txt")
        .expect("the staged file should be present in the worktree inventory");
    assert_eq!(note.status.porcelain_codes(), ("M", "M"));
    assert_eq!(
        git(&server, &["show", ":note.txt"]),
        "ONE FROM EDITOR\ntwo\nthree"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), edit);
    client.send(&stage);
    assert_eq!(event(&mut client.reader), receipt);
    client.send(&ClientMessage::Document(DocumentRequest::Read {
        buffer_id,
    }));
    let DocumentEvent::Snapshot(current) = event(&mut client.reader) else {
        panic!("expected the saved worktree document after staging")
    };
    assert_eq!(current.version, *staged_version);
    assert!(!current.modified);
    assert_eq!(current.text, edit);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The same sidebar selection drives staging, a stale unstage, and the current unstage so each transition can be checked against the Index and disk."
)]
fn the_sidebar_saves_selected_files_before_staging_and_requires_a_current_selection_to_unstage_them()
 {
    use cache::git;
    use zess_protocol::document::{DocumentChange, DocumentEvent, DocumentRequest};

    let server = Server::start("keep");
    git(&server, &["init", "--quiet"]);
    git(
        &server,
        &["commit", "--allow-empty", "--quiet", "-m", "baseline"],
    );
    let path = server.root.join("added.txt");
    fs::write(&path, "index version\n").unwrap();
    git(&server, &["add", "added.txt"]);
    fs::write(&path, "disk version\n").unwrap();
    fs::write(server.root.join("also.txt"), "also selected\n").unwrap();
    fs::write(server.root.join("skip.txt"), "leave this alone\n").unwrap();
    fs::write(server.root.join("staged.txt"), "already staged\n").unwrap();
    git(&server, &["add", "staged.txt"]);
    assert_eq!(
        git(&server, &["status", "--short", "--", "added.txt"]),
        "AM added.txt"
    );

    let (mut client, _) = Client::attach(&server, "sidebar");
    client.command(
        1,
        CommandAction::OpenDocument {
            path: Some("added.txt".into()),
        },
    );
    let OperationResult::Completed {
        outcome: CommandOutcome::DocumentOpened { buffer_id },
        ..
    } = client.result(1)
    else {
        panic!("the selected file should open");
    };
    let document = documents::read_document(&mut client.stream, &mut client.reader, buffer_id);
    client.send(&ClientMessage::Document(DocumentRequest::Edit {
        buffer_id,
        sequence: 1,
        base_version: document.version,
        origin: None,
        changes: vec![DocumentChange {
            start: 0,
            end: 4,
            insert: "editor".into(),
        }],
    }));
    assert!(matches!(
        documents::event(&mut client.reader),
        DocumentEvent::Applied { modified: true, .. }
    ));
    let page_id = PageId {
        context_epoch: client.epoch,
        sequence: 1,
    };
    let mut input = client.subscribe(1, page_id, "git-sidebar", "file:staged.txt");
    let invoke = |client: &mut Client, id, name: &str, input| {
        client.command(
            id,
            CommandAction::Invoke {
                document: None,
                target: CommandTarget::Page {
                    subscription_id: 1,
                    input,
                },
                name: name.into(),
                argument: json!({}),
            },
        );
    };
    let write_scan = |result| {
        let OperationResult::Completed {
            outcome: CommandOutcome::GitUpdated { scan },
            ..
        } = result
        else {
            panic!("the Git write should return its status scan: {result:?}");
        };
        scan
    };
    let paths = ["staged.txt", "added.txt", "also.txt"];
    input.selection.selected = paths.map(|path| format!("file:{path}")).into();
    invoke(&mut client, 2, "git.sidebar.stage", input.clone());

    let mut applied = None;
    let mut staged_revision = None;
    while applied.is_none() || staged_revision.is_none() {
        match receive(&mut client.reader) {
            ServerMessage::CommandResult {
                request_id, result, ..
            } if request_id == RequestId(2) && result != OperationResult::Pending => {
                applied = Some(write_scan(result));
            }
            ServerMessage::Resource { update } => {
                if update.subscription_id == 1
                    && let Some(revision) = update.output.item_source_revision
                    && Some(revision) != input.item_source_revision
                    && let Some(zess_git::GitWorktreeUpdate::Delta(delta)) =
                        update.output.git_worktree
                    && revision == zess_plugin::ItemSourceRevision(delta.scan.get())
                    && ["added.txt", "also.txt"].iter().all(|path| {
                        delta.upserted.iter().any(|entry| {
                            entry.path == *path && entry.has_changes(zess_git::DiffSide::Staged)
                        })
                    })
                {
                    staged_revision = Some(revision);
                }
            }
            _ => {}
        }
    }
    assert!(staged_revision.unwrap().0 >= applied.unwrap().get());
    assert_eq!(
        git(&server, &["diff", "--cached", "--name-only"]),
        "added.txt\nalso.txt\nstaged.txt"
    );
    assert_eq!(git(&server, &["show", ":added.txt"]), "editor version");
    assert_eq!(git(&server, &["show", ":also.txt"]), "also selected");
    assert_eq!(fs::read_to_string(&path).unwrap(), "editor version\n");

    invoke(&mut client, 3, "git.sidebar.unstage", input.clone());
    let stale = client.result(3);
    assert!(
        matches!(
            stale,
            OperationResult::Completed {
                outcome: CommandOutcome::Failed { error: zess_error::ErrorReport { ref message, .. } },
                ..
            } if message == "Git status changed; select the files again"
        ),
        "{stale:?}",
    );
    assert_eq!(
        git(&server, &["diff", "--cached", "--name-only"]),
        "added.txt\nalso.txt\nstaged.txt"
    );
    assert_eq!(git(&server, &["show", ":added.txt"]), "editor version");
    assert_eq!(fs::read_to_string(&path).unwrap(), "editor version\n");

    input.item_source_revision = staged_revision;
    invoke(&mut client, 4, "git.sidebar.unstage", input);
    assert!(write_scan(client.result(4)) > applied.unwrap());
    assert_eq!(git(&server, &["diff", "--cached", "--name-only"]), "");
    assert_eq!(fs::read_to_string(&path).unwrap(), "editor version\n");
    assert_eq!(
        git(
            &server,
            &[
                "status",
                "--short",
                "--",
                "added.txt",
                "also.txt",
                "skip.txt",
                "staged.txt"
            ],
        ),
        "?? added.txt\n?? also.txt\n?? skip.txt\n?? staged.txt"
    );
    client.detach();
}

#[test]
fn project_diff_stages_a_tracked_worktree_deletion_without_recreating_the_file() {
    use super::documents::event;
    use cache::{git, page_input};
    use zess_git::{DiffSide, DiffTarget};
    use zess_protocol::{
        document::{DocumentEvent, DocumentRequest},
        resource::{GitComparison, GitComparisonOutcome, ResourceEvent, ResourceUpdateKind},
    };

    let server = Server::start("keep");
    git(&server, &["init", "--quiet"]);
    let original = "first line\nlast line without a newline";
    let path = server.root.join("deleted.txt");
    fs::write(&path, original).unwrap();
    git(&server, &["add", "deleted.txt"]);
    git(&server, &["commit", "--quiet", "-m", "baseline"]);
    fs::remove_file(&path).unwrap();
    fs::write(server.root.join("unrelated.txt"), "leave this staged\n").unwrap();
    git(&server, &["add", "unrelated.txt"]);

    let (mut client, _) = Client::attach(&server, "sidebar");
    let page_id = PageId {
        context_epoch: client.epoch,
        sequence: 1,
    };
    let selected = "file:deleted.txt";
    client.subscribe(1, page_id, "git-sidebar", selected);
    let target = DiffTarget {
        path: "deleted.txt".into(),
        original_path: None,
    };
    client.send(&ClientMessage::Resource {
        request: ResourceRequest::Update {
            subscription_id: 1,
            input: page_input(1, selected),
            event: ResourceEvent::OpenGitComparison {
                side: DiffSide::Unstaged,
                target: target.clone(),
            },
        },
    });
    let document = loop {
        if let ServerMessage::Resource { update } = receive(&mut client.reader)
            && let ResourceUpdateKind::GitComparison(outcome) = update.kind
        {
            let GitComparisonOutcome::Document(document) = outcome else {
                panic!("expected a worktree deletion comparison, got {outcome:?}");
            };
            break document;
        }
    };
    let GitComparison::UnstagedDeletion {
        target: compared,
        baseline,
    } = document.comparison
    else {
        panic!("expected the comparison to identify the missing worktree side");
    };
    assert_eq!(compared, target);
    assert_eq!(baseline.text, original);
    client.send(&ClientMessage::Document(DocumentRequest::Read {
        buffer_id: document.buffer_id,
    }));
    let DocumentEvent::Snapshot(right) = event(&mut client.reader) else {
        panic!("expected the read-only stand-in for the missing worktree file");
    };
    assert!(right.readonly);
    assert_eq!(right.text, "");

    client.command(
        1,
        CommandAction::StageWorktreeDeletion {
            subscription_id: 1,
            path: target.path,
            index: baseline.index,
            selection: zess_git::DeletionSelection::File,
        },
    );
    let result = client.result(1);
    assert!(
        matches!(
            result,
            OperationResult::Completed {
                outcome: CommandOutcome::GitUpdated { .. },
                ..
            }
        ),
        "{result:?}"
    );
    assert_eq!(
        git(&server, &["diff", "--cached", "--name-status"]),
        "D\tdeleted.txt\nA\tunrelated.txt"
    );
    assert_eq!(
        git(&server, &["show", ":unrelated.txt"]),
        "leave this staged"
    );
    assert!(!path.exists());
    client.detach();
}

#[test]
fn a_binary_worktree_comparison_reports_binary_and_the_file_can_still_be_staged() {
    use cache::{git, page_input};
    use zess_git::{DiffSide, DiffTarget};
    use zess_protocol::resource::{
        GitComparisonOutcome, GitComparisonUnavailable, ResourceEvent, ResourceUpdateKind,
    };

    let comparison = |client: &mut Client, side, generation, selected, path: &str| {
        client.send(&ClientMessage::Resource {
            request: ResourceRequest::Update {
                subscription_id: 1,
                input: page_input(generation, selected),
                event: ResourceEvent::OpenGitComparison {
                    side,
                    target: DiffTarget {
                        path: path.into(),
                        original_path: None,
                    },
                },
            },
        });
        loop {
            if let ServerMessage::Resource { update } = receive(&mut client.reader)
                && update.generation == generation
                && let ResourceUpdateKind::GitComparison(outcome) = update.kind
            {
                assert!(update.document.is_none());
                assert_eq!(update.output.requests, [] as [zess_plugin::HostRequest; 0]);
                break outcome;
            }
        }
    };

    for bytes in [b"\x7fELF\xff".as_slice(), b"valid\0utf8".as_slice()] {
        let server = Server::start("keep");
        git(&server, &["init", "--quiet"]);
        let path = server.root.join("binary.dat");
        fs::write(&path, bytes).unwrap();
        let (mut client, _) = Client::attach(&server, "sidebar");
        let page_id = PageId {
            context_epoch: client.epoch,
            sequence: 1,
        };
        let selected = "file:binary.dat";
        let mut input = client.subscribe(1, page_id, "git-sidebar", selected);
        input.generation += 1;
        assert_eq!(
            comparison(
                &mut client,
                DiffSide::Unstaged,
                input.generation,
                selected,
                "binary.dat"
            ),
            GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary)
        );

        client.command(
            1,
            CommandAction::Invoke {
                document: None,
                target: CommandTarget::Page {
                    subscription_id: 1,
                    input,
                },
                name: "git.sidebar.stage".into(),
                argument: json!({}),
            },
        );
        let result = client.result(1);
        assert!(
            matches!(
                result,
                OperationResult::Completed {
                    outcome: CommandOutcome::GitUpdated { .. },
                    ..
                }
            ),
            "{result:?}"
        );
        assert_eq!(
            git(&server, &["rev-parse", ":binary.dat"]),
            git(&server, &["hash-object", "binary.dat"])
        );
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert_eq!(
            comparison(
                &mut client,
                DiffSide::Staged,
                2,
                "file:binary.dat",
                "binary.dat"
            ),
            GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary)
        );
        assert!(matches!(
            comparison(&mut client, DiffSide::Unstaged, 3, "file:missing.dat", "missing.dat"),
            GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Failed { error: zess_error::ErrorReport { message, .. } })
                if !message.is_empty()
        ));
        client.detach();
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The two terminals are observed in one sequence so releasing successive comparison snapshots can be checked against the other terminal and its source document."
)]
fn comparison_snapshots_are_released_without_closing_another_terminals_comparison_or_source() {
    use super::documents::event;
    use cache::{git, page_input};
    use zess_git::{DiffSide, DiffTarget};
    use zess_protocol::document::{DocumentEvent, DocumentRequest};
    use zess_protocol::resource::{GitComparisonOutcome, ResourceEvent, ResourceUpdateKind};

    let server = Server::start("keep");
    git(&server, &["init", "--quiet"]);
    let path = server.root.join("note.txt");
    fs::write(&path, "base\n").unwrap();
    git(&server, &["add", "note.txt"]);
    git(&server, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(&path, "index zero\n").unwrap();
    git(&server, &["add", "note.txt"]);
    fs::write(&path, "worktree change\n").unwrap();

    let setup = |id| {
        let (mut client, _) = Client::attach(&server, id);
        let page = PageId {
            context_epoch: client.epoch,
            sequence: 1,
        };
        client.subscribe(1, page, "git-sidebar", "file:note.txt");
        client
    };
    let compare = |client: &mut Client, generation| {
        client.send(&ClientMessage::Resource {
            request: ResourceRequest::Update {
                subscription_id: 1,
                input: page_input(generation, "file:note.txt"),
                event: ResourceEvent::OpenGitComparison {
                    side: DiffSide::Staged,
                    target: DiffTarget {
                        path: "note.txt".into(),
                        original_path: None,
                    },
                },
            },
        });
        loop {
            if let ServerMessage::Resource { update } = receive(&mut client.reader)
                && let ResourceUpdateKind::GitComparison(GitComparisonOutcome::Document(document)) =
                    update.kind
            {
                return document.buffer_id;
            }
        }
    };
    let read = |client: &mut Client, buffer_id| {
        client.send(&ClientMessage::Document(DocumentRequest::Read {
            buffer_id,
        }));
        event(&mut client.reader)
    };
    let release = |client: &mut Client, id, buffer_id| {
        client.command(
            id,
            CommandAction::ClosePageDocument {
                buffer_id,
                force: false,
            },
        );
        assert!(matches!(
            client.result(id),
            OperationResult::Completed { outcome: CommandOutcome::PageDocumentClosed { buffer_id: actual }, .. }
                if actual == buffer_id
        ));
        assert!(
            matches!(read(client, buffer_id), DocumentEvent::Failed { buffer_id: actual, .. } if actual == buffer_id)
        );
    };

    let mut first = setup("first");
    let mut second = setup("second");
    first.command(
        1,
        CommandAction::OpenDocument {
            path: Some(path.to_string_lossy().into_owned()),
        },
    );
    let OperationResult::Completed {
        outcome: CommandOutcome::DocumentOpened {
            buffer_id: workspace,
        },
        ..
    } = first.result(1)
    else {
        panic!("expected editable workspace buffer");
    };

    let mut previous = compare(&mut first, 1);
    let other = compare(&mut second, 1);
    assert_ne!(previous, other);
    assert!(matches!(
        read(&mut first, other),
        DocumentEvent::Failed { .. }
    ));
    for generation in 2..=5 {
        let contents = format!("index {generation}\n");
        fs::write(&path, &contents).unwrap();
        git(&server, &["add", "note.txt"]);
        let replacement = compare(&mut first, generation);
        assert!(matches!(
            read(&mut first, replacement),
            DocumentEvent::Snapshot(document) if document.readonly && document.text == contents
        ));
        release(&mut first, generation, previous);
        previous = replacement;
    }
    release(&mut first, 6, previous);
    assert!(
        matches!(read(&mut second, other), DocumentEvent::Snapshot(document) if document.text == "index zero\n")
    );
    second.detach();

    let (mut reattached, _) = Client::attach(&server, "second");
    assert!(matches!(
        read(&mut reattached, other),
        DocumentEvent::Failed { .. }
    ));
    assert!(
        matches!(read(&mut first, workspace), DocumentEvent::Snapshot(document) if !document.readonly && document.buffer_id == workspace)
    );
    fs::write(&path, "later worktree change\n").unwrap();
    let page = PageId {
        context_epoch: reattached.epoch,
        sequence: 2,
    };
    reattached.subscribe(1, page, "git-sidebar", "file:note.txt");
    let abandoned = compare(&mut reattached, 1);
    assert!(matches!(
        read(&mut reattached, abandoned),
        DocumentEvent::Snapshot(_)
    ));
    let wait_for_buffer = |client: &mut Client, present| loop {
        if let ServerMessage::Delta { delta, .. } = receive(&mut client.reader)
            && delta.buffers.iter().any(|summary| summary.id == abandoned) == present
        {
            break;
        }
    };
    wait_for_buffer(&mut first, true);
    drop(reattached);
    wait_for_buffer(&mut first, false);
    first.detach();
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The test opens two staged documents and verifies that unstaging one hunk updates only its comparison and preserves the other Index and disk changes."
)]
fn unstaging_a_hunk_from_the_git_sidebar_comparison_preserves_other_staged_and_disk_changes() {
    use super::documents::read_document;
    use cache::{git, page_input};
    use zess_git::{DiffSide, DiffTarget};
    use zess_protocol::resource::{
        GitComparison, GitComparisonDocument, GitComparisonOutcome, PagePatch, ProjectChange,
        ResourceEvent, ResourceUpdateKind,
    };

    let server = Server::start("keep");
    git(&server, &["init", "--quiet"]);
    let path = server.root.join("note.txt");
    let other_path = server.root.join("other.txt");
    let mut context = String::new();
    for line in 1..=9 {
        writeln!(context, "context {line}").unwrap();
    }
    let head = format!("first\n{context}last\n");
    fs::write(&path, &head).unwrap();
    fs::write(&other_path, "other baseline\n").unwrap();
    git(&server, &["add", "note.txt", "other.txt"]);
    git(&server, &["commit", "--quiet", "-m", "baseline"]);
    let staged = format!("staged first\n{context}staged last\n");
    fs::write(&path, &staged).unwrap();
    fs::write(&other_path, "other staged\n").unwrap();
    git(&server, &["add", "note.txt", "other.txt"]);
    let disk = format!("disk first\n{context}disk last\n");
    fs::write(&path, &disk).unwrap();

    let (mut client, _) = Client::attach(&server, "sidebar");
    let page_id = PageId {
        context_epoch: client.epoch,
        sequence: 1,
    };
    client.subscribe(1, page_id, "git-sidebar", "file:note.txt");
    let target = DiffTarget {
        path: "note.txt".into(),
        original_path: None,
    };
    let open_staged = |client: &mut Client, generation, row, target| -> GitComparisonDocument {
        client.send(&ClientMessage::Resource {
            request: ResourceRequest::Update {
                subscription_id: 1,
                input: page_input(generation, row),
                event: ResourceEvent::OpenGitComparison {
                    side: DiffSide::Staged,
                    target,
                },
            },
        });
        loop {
            if let ServerMessage::Resource { update } = receive(&mut client.reader)
                && update.subscription_id == 1
                && let ResourceUpdateKind::GitComparison(GitComparisonOutcome::Document(document)) =
                    update.kind
            {
                break document;
            }
        }
    };
    let document = open_staged(&mut client, 1, "file:note.txt", target.clone());
    let GitComparison::Staged {
        baseline,
        patch_revision: Some(revision),
        hunks,
        ..
    } = document.comparison
    else {
        panic!("expected staged comparison");
    };
    assert_eq!(baseline, head);
    assert_eq!(hunks.len(), 2);
    assert_eq!(
        hunks[0].change,
        zess_git::LineChange {
            original: 0..1,
            modified: 0..1,
        }
    );
    let index = read_document(&mut client.stream, &mut client.reader, document.buffer_id);
    assert!(index.readonly);
    assert_eq!(index.text, staged);

    let other = DiffTarget {
        path: "other.txt".into(),
        original_path: None,
    };
    let other_document = open_staged(&mut client, 2, "file:other.txt", other.clone());
    let GitComparison::Staged {
        target: other_target,
        patch_revision: Some(other_revision),
        ..
    } = other_document.comparison
    else {
        panic!("expected the second staged comparison");
    };
    assert_eq!(other_target, other);
    assert_ne!(other_revision, revision);

    client.command(
        1,
        CommandAction::ApplyPagePatch {
            subscription_id: 1,
            request: PagePatch {
                revision,
                side: DiffSide::Staged,
                target,
                rows: vec![hunks[0].rows.clone()],
            },
        },
    );
    let mut completed = false;
    let mut refreshed = false;
    while !completed || !refreshed {
        match receive(&mut client.reader) {
            ServerMessage::CommandResult {
                request_id: RequestId(1),
                result,
                ..
            } if result != OperationResult::Pending => {
                assert!(matches!(
                    result,
                    OperationResult::Completed {
                        outcome: CommandOutcome::GitUpdated { .. },
                        ..
                    },
                ));
                completed = true;
            }
            ServerMessage::Resource { update } if update.subscription_id == 1 => {
                if let Some(zess_git::GitWorktreeUpdate::Delta(delta)) = update.output.git_worktree
                    && !delta.changed_comparisons.is_empty()
                {
                    assert_eq!(delta.changed_comparisons, ["note.txt"]);
                    assert!(delta.upserted.iter().all(|entry| entry.path == "note.txt"));
                    assert_eq!(delta.removed, [] as [std::string::String; 0]);
                    refreshed = true;
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        git(&server, &["show", ":note.txt"]),
        format!("first\n{context}staged last")
    );
    assert_eq!(git(&server, &["show", ":other.txt"]), "other staged");
    assert_eq!(fs::read_to_string(&path).unwrap(), disk);
    let unstage_other = |revision| CommandAction::ApplyProjectChanges {
        subscription_id: 1,
        changes: vec![ProjectChange::Unstage {
            revision,
            target: other.clone(),
            ranges: vec![zess_git::LineChange {
                original: 0..1,
                modified: 0..1,
            }],
        }],
    };
    client.command(2, unstage_other(revision));
    assert!(matches!(
        client.result(2),
        OperationResult::Completed {
            outcome: CommandOutcome::Failed { .. },
            ..
        }
    ));
    assert_eq!(git(&server, &["show", ":other.txt"]), "other staged");

    client.command(3, unstage_other(other_revision));
    assert!(matches!(
        client.result(3),
        OperationResult::Completed {
            outcome: CommandOutcome::GitUpdated { .. },
            ..
        }
    ));
    assert_eq!(git(&server, &["show", ":other.txt"]), "other baseline");
}

#[test]
fn a_files_edit_publishes_the_modified_model_before_its_result() {
    let server = Server::start("keep");
    fs::write(server.root.join("note.txt"), "note").unwrap();
    let (mut client, _) = Client::attach(&server, "client");
    let page_id = PageId {
        context_epoch: client.epoch,
        sequence: 1,
    };
    let input = client.subscribe(1, page_id, "files", "note.txt");
    client.command(
        1,
        CommandAction::Invoke {
            document: None,
            target: CommandTarget::Page {
                subscription_id: 1,
                input,
            },
            name: "files.delete".into(),
            argument: json!({}),
        },
    );
    let mut modified = false;
    loop {
        match receive(&mut client.reader) {
            ServerMessage::Resource { update } if update.subscription_id == 1 => {
                if let Some(value) = update.output.modified {
                    modified = value;
                }
            }
            ServerMessage::CommandResult {
                request_id: RequestId(1),
                result,
                ..
            } => {
                assert!(
                    matches!(
                        result,
                        OperationResult::Completed {
                            outcome: CommandOutcome::Applied,
                            ..
                        }
                    ),
                    "{result:?}"
                );
                assert!(modified);
                break;
            }
            _ => {}
        }
    }
}

#[test]
fn a_restarted_client_recovers_its_private_unsaved_fullscreen_document() {
    use zess_protocol::document::{DocumentEvent, DocumentRequest};
    use zess_protocol::workspace_view::DocumentPanes;

    let server = Server::start("keep");
    let path = server.root.join("note.txt");
    fs::write(&path, "original").unwrap();
    let (mut client, initial) = Client::attach(&server, "editor");
    client.request_file_layer("note.txt");
    let OperationResult::Completed {
        outcome:
            CommandOutcome::PageApplied {
                document: Some(document),
                ..
            },
        ..
    } = client.result(1)
    else {
        panic!("the files page should open a private document");
    };
    assert!(document.fullscreen);
    let buffer_id = document.buffer_id;
    documents::first_insert(&mut client.stream, &mut client.reader, buffer_id, "edited ");
    let previous = DocumentPane {
        view_id: initial.focused_view.unwrap(),
        buffer_id: initial.workspace.current.unwrap(),
    };
    let layer = DocumentLayer {
        layer_id: 1,
        buffer_id,
        previous,
    };
    client.send(&ClientMessage::SaveWorkspaceView {
        view: WorkspaceView {
            page_document: Some(layer),
            text_panes: Some(DocumentPanes::new(previous.view_id, buffer_id)),
            ..WorkspaceView::default()
        },
    });
    while !matches!(
        receive(&mut client.reader),
        ServerMessage::WorkspaceViewSaved
    ) {}
    client.send(&ClientMessage::ResultAck {
        request_id: RequestId(1),
        server_instance: client.instance.clone(),
    });
    client.send(&ClientMessage::Restart {
        target: RestartTarget::Client,
        expected_session: client.session.clone(),
        expected_instance: client.instance.clone(),
    });
    loop {
        match receive(&mut client.reader) {
            ServerMessage::RestartReady {
                plan: RestartPlan::Client,
            } => break,
            ServerMessage::RestartDenied { reason } => panic!("{reason}"),
            _ => {}
        }
    }
    assert_eq!(client.reader.read(&mut [0]).unwrap(), 0);

    let (mut peer, _) = Client::attach(&server, "peer");
    peer.send(&ClientMessage::Document(DocumentRequest::Read {
        buffer_id,
    }));
    assert!(matches!(
        documents::event(&mut peer.reader),
        DocumentEvent::Failed { buffer_id: id, sequence: 0, .. } if id == buffer_id
    ));
    let resumed = server.attach(
        "editor",
        AttachOptions {
            expected_session: Some(client.session),
            initial_documents: true,
            ..AttachOptions::default()
        },
    );
    assert_eq!(resumed.workspace_view.unwrap().page_document, Some(layer));
    let restored = resumed
        .documents
        .iter()
        .find(|doc| doc.buffer_id == buffer_id)
        .unwrap();
    assert_eq!(restored.text, "edited original");
    assert!(restored.modified);
    assert_eq!(fs::read_to_string(path).unwrap(), "original");
}

#[test]
fn a_page_document_survives_lost_delivery_until_its_result_is_acknowledged() {
    for save_view in [false, true] {
        let server = Server::start("keep");
        fs::write(server.root.join("note.txt"), "page document\n").unwrap();
        let (mut first, initial) = Client::attach(&server, "client");
        let page_id = first.request_file_layer("note.txt");
        first.detach(); // Discard the original result without reading its document or acknowledging it.

        let (mut other, _) = Client::attach(&server, "other terminal");
        other.send(&ClientMessage::QueryOperation {
            request_id: RequestId(1),
            server_instance: other.instance.clone(),
        });
        assert_eq!(other.result(1), OperationResult::Unknown);
        other.detach();

        let (mut client, state) = Client::attach(&server, "client");
        let OperationResult::Completed {
            outcome:
                CommandOutcome::PageApplied {
                    page_id: origin,
                    subscription_id: 1,
                    navigation,
                    document: Some(document),
                },
            ..
        } = client.result(1)
        else {
            panic!("expected the original page document");
        };
        assert_eq!(origin, page_id);
        assert_eq!(navigation, [] as [zess_plugin::Navigation; 0]);
        assert!(document.fullscreen);
        assert!(
            state
                .buffers
                .iter()
                .any(|buffer| buffer.id == document.buffer_id)
        );

        if save_view {
            client.send(&ClientMessage::SaveWorkspaceView {
                view: WorkspaceView {
                    page_document: Some(DocumentLayer {
                        layer_id: 1,
                        buffer_id: document.buffer_id,
                        previous: DocumentPane {
                            view_id: initial.focused_view.unwrap(),
                            buffer_id: initial.workspace.current.unwrap(),
                        },
                    }),
                    ..Default::default()
                },
            });
            loop {
                if matches!(
                    receive(&mut client.reader),
                    ServerMessage::WorkspaceViewSaved
                ) {
                    break;
                }
            }
        }
        client.send(&ClientMessage::ResultAck {
            request_id: RequestId(1),
            server_instance: client.instance.clone(),
        });
        client.send(&ClientMessage::QueryOperation {
            request_id: RequestId(1),
            server_instance: client.instance.clone(),
        });
        assert_eq!(client.result(1), OperationResult::Unknown);
        client.detach();

        let (_, after_ack) = Client::attach(&server, "client");
        assert_eq!(
            after_ack
                .buffers
                .iter()
                .any(|buffer| buffer.id == document.buffer_id),
            save_view
        );
    }
}

#[test]
fn a_disconnected_discard_confirmation_cannot_confirm_the_reconnected_page() {
    use cache::git;

    let server = Server::start("keep");
    let path = server.root.join("note.txt");
    fs::write(&path, "tracked\n").unwrap();
    git(&server, &["init", "--quiet"]);
    git(&server, &["add", "note.txt"]);
    git(&server, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(&path, "working\n").unwrap();
    let (mut first, _) = Client::attach(&server, "client");
    let page_id = PageId {
        context_epoch: first.epoch,
        sequence: 1,
    };
    let input = first.subscribe(1, page_id, "git-sidebar", "file:note.txt");
    let discard = |subscription_id, input| CommandAction::Invoke {
        document: None,
        target: CommandTarget::Page {
            subscription_id,
            input,
        },
        name: "git.sidebar.discard".into(),
        argument: json!({}),
    };
    let confirmation = |client: &mut Client, subscription_id| loop {
        if let ServerMessage::Resource { update } = receive(&mut client.reader)
            && update.subscription_id == subscription_id
            && let Some(prompt) =
                update
                    .output
                    .requests
                    .into_iter()
                    .find_map(|request| match request {
                        HostRequest::MiniBuffer {
                            purpose,
                            confirmation: Some(token),
                            ..
                        } => Some((purpose, token)),
                        _ => None,
                    })
        {
            break prompt;
        }
    };
    first.command(1, discard(1, input));
    let (purpose, expired) = confirmation(&mut first, 1);
    first.detach();

    let (mut client, _) = Client::attach(&server, "client");
    assert!(matches!(
        client.result(1),
        OperationResult::Completed {
            outcome: CommandOutcome::Failed { .. },
            ..
        }
    ));
    let input = client.subscribe(2, page_id, "git-sidebar", "file:note.txt");
    let submit = |token| CommandAction::PagePrompt {
        subscription_id: 2,
        input: input.clone(),
        purpose: purpose.clone(),
        confirmation: Some(token),
        text: String::new(),
        cancelled: false,
    };
    client.command(2, submit(expired.clone()));
    assert!(matches!(client.result(2), OperationResult::Completed {
        outcome: CommandOutcome::Failed { error: zess_error::ErrorReport { message, .. } }, ..
    } if message.contains("confirmation expired")));
    assert_eq!(fs::read_to_string(&path).unwrap(), "working\n");

    client.command(3, discard(2, input.clone()));
    let (fresh_purpose, fresh) = confirmation(&mut client, 2);
    assert_eq!(fresh_purpose, purpose);
    client.command(4, submit(expired));
    assert!(matches!(client.result(4), OperationResult::Completed {
        outcome: CommandOutcome::Failed { error: zess_error::ErrorReport { message, .. } }, ..
    } if message.contains("confirmation expired")));
    assert_eq!(fs::read_to_string(&path).unwrap(), "working\n");

    client.command(5, submit(fresh));
    assert!(matches!(
        client.result(3),
        OperationResult::Completed {
            outcome: CommandOutcome::Applied,
            ..
        }
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "tracked\n");

    client.send(&ClientMessage::Resync {
        session_id: client.session.clone(),
        state_revision: 0,
    });
    while !matches!(receive(&mut client.reader), ServerMessage::Snapshot { .. }) {}
    // The fresh discard completed only after the stale and fresh answers both received results.
    for expected in [1, 2, 4, 5, 3] {
        let ServerMessage::CommandResult {
            request_id, result, ..
        } = receive(&mut client.reader)
        else {
            panic!("resync must replay the completed operations");
        };
        assert_eq!(request_id, RequestId(expected));
        assert!(matches!(result, OperationResult::Completed { .. }));
    }
}

#[test]
fn detaching_a_terminal_keeps_other_terminals_page_subscriptions_active() {
    let server = Server::start("keep");
    fs::write(server.root.join("first.txt"), "first").unwrap();
    fs::write(server.root.join("second.txt"), "second").unwrap();
    let (mut first, _) = Client::attach(&server, "first");
    let (mut second, _) = Client::attach(&server, "second");
    let first_page = PageId {
        context_epoch: first.epoch,
        sequence: 1,
    };
    let second_page = PageId {
        context_epoch: second.epoch,
        sequence: 1,
    };
    let first_input = first.subscribe(1, first_page, "files", "first.txt");
    let second_input = second.subscribe(1, second_page, "files", "second.txt");
    let open = |input| CommandAction::Invoke {
        document: None,
        target: CommandTarget::Page {
            subscription_id: 1,
            input,
        },
        name: "files.edit-layer".into(),
        argument: json!({}),
    };

    first.command(1, open(first_input));
    let OperationResult::Completed {
        outcome:
            CommandOutcome::PageApplied {
                page_id,
                document: Some(first_document),
                ..
            },
        ..
    } = first.result(1)
    else {
        panic!("expected the first terminal's page document");
    };
    assert_eq!(page_id, first_page);
    first.detach();

    second.command(1, open(second_input));
    let OperationResult::Completed {
        outcome:
            CommandOutcome::PageApplied {
                page_id,
                document: Some(second_document),
                ..
            },
        ..
    } = second.result(1)
    else {
        panic!("expected the second terminal's page document");
    };
    assert_eq!(page_id, second_page);
    assert_ne!(first_document.buffer_id, second_document.buffer_id);

    second.send(&ClientMessage::Document(
        zess_protocol::document::DocumentRequest::Read {
            buffer_id: first_document.buffer_id,
        },
    ));
    loop {
        if let ServerMessage::Document(event) = receive(&mut second.reader) {
            assert!(matches!(
                event,
                zess_protocol::document::DocumentEvent::Failed { buffer_id, .. }
                    if buffer_id == first_document.buffer_id
            ));
            break;
        }
    }
}
