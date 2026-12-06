use super::*;
use zess_git::{DiffSide, DiffTarget};
use zess_protocol::{
    document::DocumentChange,
    resource::{
        GitComparisonOutcome, GitComparisonUnavailable, PageId, PageInput, PageSource,
        ProjectSymbol, ResourceEvent, ResourceRequest, ResourceUpdate, ResourceUpdateKind,
    },
};

fn scan(session: &mut Session, targets: &[(DiffSide, &str)]) -> ResourceUpdate {
    let subscription_id = 41;
    session.handle_resource(ResourceRequest::ProjectSymbols {
        subscription_id,
        targets: targets
            .iter()
            .map(|(side, path)| {
                (
                    *side,
                    DiffTarget {
                        path: (*path).into(),
                        original_path: None,
                    },
                )
            })
            .collect(),
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        session.tick();
        if let Some(update) = session
            .take_resource_updates()
            .into_iter()
            .find(|update| update.subscription_id == subscription_id)
        {
            return update;
        }
        assert!(Instant::now() < deadline, "symbol scan did not finish");
        thread::yield_now();
    }
}

fn sidebar_input(generation: u64) -> PageInput {
    PageInput {
        generation,
        selection: zess_plugin::ItemSelection::default(),
        register: None,
        mode: "normal".into(),
        filter: None,
        source_buffer: None,
        width: 80,
        active: true,
        preview_width: 40,
        preview_height: 24,
    }
}

fn pick_symbol(session: &mut Session, side: DiffSide) -> ProjectSymbol {
    let update = scan(session, &[(side, "symbol.rs")]);
    let ResourceUpdateKind::ProjectSymbols(symbols) = update.kind else {
        panic!("expected symbols");
    };
    symbols
        .into_iter()
        .find(|entry| entry.symbol.name == "selected")
        .unwrap()
}

fn select_symbol(
    session: &mut Session,
    side: DiffSide,
    generation: u64,
    entry: ProjectSymbol,
) -> GitComparisonOutcome {
    session.handle_resource(ResourceRequest::Update {
        subscription_id: 1,
        input: sidebar_input(generation),
        event: ResourceEvent::OpenGitSymbol {
            side,
            target: entry.target,
            source: entry.source,
        },
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // Deliberately leave the ordinary file watcher out of this interleaving.
        session.services.borrow_mut().poll_changes().unwrap();
        session.tick_resources(false);
        for update in session.take_resource_updates() {
            if update.subscription_id == 1
                && update.generation == generation
                && let ResourceUpdateKind::GitComparison(outcome) = update.kind
            {
                return outcome;
            }
        }
        assert!(
            Instant::now() < deadline,
            "symbol validation did not finish"
        );
        thread::yield_now();
    }
}

#[test]
fn symbol_navigation_rejects_rows_from_before_a_live_disk_or_index_change() {
    #[derive(Clone, Copy)]
    enum Changed {
        LiveDocument,
        Disk,
        Index,
    }
    for changed in [Changed::LiveDocument, Changed::Disk, Changed::Index] {
        let fixture = Fixture::new();
        let original = "fn selected() {}\n";
        let inserted = "// new line\n";
        let path = fixture.write("symbol.rs", "fn head() {}\n");
        git(&fixture, &["init", "--quiet"]);
        git(&fixture, &["add", "symbol.rs"]);
        git(&fixture, &["commit", "--quiet", "-m", "baseline"]);
        fs::write(&path, original).unwrap();
        git(&fixture, &["add", "symbol.rs"]);
        let mut session = fixture.session(std::slice::from_ref(&path));
        let buffer = session.workspace_document_at(&path).unwrap();
        session.handle_resource(ResourceRequest::Subscribe {
            subscription_id: 1,
            page_id: PageId {
                context_epoch: 0,
                sequence: 1,
            },
            clone_from: None,
            source: PageSource {
                kind: "git-sidebar".into(),
                argument: Value::Null,
            },
            input: sidebar_input(0),
        });
        let side = if matches!(changed, Changed::Index) {
            DiffSide::Staged
        } else {
            DiffSide::Unstaged
        };
        let previous = pick_symbol(&mut session, side);
        assert_eq!(previous.symbol.line, 0);
        match changed {
            Changed::LiveDocument => {
                session
                    .edit_document(
                        buffer,
                        &[DocumentChange {
                            start: 0,
                            end: 0,
                            insert: inserted.into(),
                        }],
                        None,
                    )
                    .unwrap();
            }
            Changed::Disk | Changed::Index => {
                fs::write(&path, format!("{inserted}{original}")).unwrap();
                if matches!(changed, Changed::Index) {
                    git(&fixture, &["add", "symbol.rs"]);
                }
            }
        }
        assert!(matches!(
            select_symbol(&mut session, side, 2, previous),
            GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Failed { error: zess_error::ErrorReport { message, .. } })
                if message.contains("source has changed")
        ));
        if matches!(changed, Changed::Disk) {
            let document = session.document(buffer).unwrap();
            assert_eq!(document.text(), original);
            let version = document.document_version();
            session.reload_document(buffer, &path, version).unwrap();
        }
        let refreshed = pick_symbol(&mut session, side);
        assert_eq!(refreshed.symbol.line, 1);
        let GitComparisonOutcome::Symbol { document, version } =
            select_symbol(&mut session, side, 3, refreshed)
        else {
            panic!("the refreshed symbol should navigate");
        };
        let source = session.document(document.buffer_id).unwrap();
        assert_eq!(source.document_version(), version);
        assert_eq!(source.text(), format!("{inserted}{original}"));
        if matches!(changed, Changed::Index) {
            assert_ne!(document.buffer_id, buffer);
            assert!(source.readonly());
        } else {
            assert_eq!(document.buffer_id, buffer);
        }
    }
}

#[test]
fn project_symbols_use_live_worktree_documents_and_staged_index_documents() {
    let fixture = Fixture::new();
    let a = fixture.write("a.rs", "fn head_a() {}\n");
    let z = fixture.write("z.rs", "fn head_z() {}\n");
    fixture.write("binary.rs", "prior text\n");
    git(&fixture, &["init", "--quiet"]);
    git(&fixture, &["add", "."]);
    git(&fixture, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(&a, "fn duplicate() {}\nfn staged_a() {}\n").unwrap();
    fs::write(&z, "fn duplicate() {}\nfn staged_z() {}\n").unwrap();
    fs::write(fixture.0.join("binary.rs"), b"fn invalid() {}\0").unwrap();
    git(&fixture, &["add", "."]);
    let disk_a = "fn duplicate() {}\nfn disk_a() {}\n";
    fs::write(&a, disk_a).unwrap();
    fs::write(&z, "fn duplicate() {}\nfn disk_z() {}\n").unwrap();

    let mut session = fixture.session(std::slice::from_ref(&a));
    let buffer_id = session.workspace_document_at(&a).unwrap();
    session
        .edit_document(
            buffer_id,
            &[DocumentChange {
                start: disk_a.len(),
                end: disk_a.len(),
                insert: "fn unsaved_a() {}\n".into(),
            }],
            None,
        )
        .unwrap();
    let update = scan(
        &mut session,
        &[
            (DiffSide::Unstaged, "a.rs"),
            (DiffSide::Staged, "z.rs"),
            (DiffSide::Staged, "binary.rs"),
        ],
    );
    let ResourceUpdateKind::ProjectSymbols(symbols) = update.kind else {
        panic!("expected Project Diff symbols");
    };
    let symbols = symbols
        .into_iter()
        .map(
            |ProjectSymbol {
                 side,
                 target,
                 symbol,
                 ..
             }| (side, target.path, symbol.name),
        )
        .collect::<Vec<_>>();
    assert_eq!(
        symbols,
        [
            (DiffSide::Unstaged, "a.rs".into(), "duplicate".into()),
            (DiffSide::Unstaged, "a.rs".into(), "disk_a".into()),
            (DiffSide::Unstaged, "a.rs".into(), "unsaved_a".into()),
            (DiffSide::Staged, "z.rs".into(), "duplicate".into()),
            (DiffSide::Staged, "z.rs".into(), "staged_z".into()),
        ]
    );
}

#[test]
fn a_failed_git_read_reports_the_file_instead_of_an_empty_symbol_list() {
    let fixture = Fixture::new();
    fixture.write("broken.rs", "fn source() {}\n");
    git(&fixture, &["init", "--quiet"]);
    git(&fixture, &["add", "broken.rs"]);
    fs::write(fixture.0.join(".git/index"), b"invalid index").unwrap();

    let mut session = fixture.session(&[]);
    for side in [DiffSide::Staged, DiffSide::Unstaged] {
        let update = scan(&mut session, &[(side, "broken.rs")]);
        assert!(matches!(
            update.kind,
            ResourceUpdateKind::SubscriptionRejected
        ));
        assert!(matches!(
            update.output.requests.as_slice(),
            [HostRequest::Error { error }] if format!("{error:#}").contains("broken.rs") && format!("{error:#}").contains("index")
        ));
    }
}
