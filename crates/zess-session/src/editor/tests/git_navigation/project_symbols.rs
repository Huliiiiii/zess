use super::*;
use zess_git::{DiffSide, DiffTarget};
use zess_protocol::{
    document::DocumentChange,
    resource::{ProjectSymbol, ResourceRequest, ResourceUpdate, ResourceUpdateKind},
};

fn scan(session: &mut Session, side: DiffSide, paths: &[&str]) -> ResourceUpdate {
    let subscription_id = 41;
    session.handle_resource(ResourceRequest::ProjectSymbols {
        subscription_id,
        side,
        targets: paths
            .iter()
            .map(|path| DiffTarget {
                path: (*path).into(),
                original_path: None,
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
    let mut symbols_for = |side| {
        let update = scan(&mut session, side, &["a.rs", "z.rs", "binary.rs"]);
        let ResourceUpdateKind::ProjectSymbols(symbols) = update.kind else {
            panic!("expected Project Diff symbols");
        };
        symbols
            .into_iter()
            .map(|ProjectSymbol { target, symbol }| (target.path, symbol.name))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        symbols_for(DiffSide::Unstaged),
        [
            ("a.rs".into(), "duplicate".into()),
            ("a.rs".into(), "disk_a".into()),
            ("a.rs".into(), "unsaved_a".into()),
            ("z.rs".into(), "duplicate".into()),
            ("z.rs".into(), "disk_z".into()),
        ]
    );
    assert_eq!(
        symbols_for(DiffSide::Staged),
        [
            ("a.rs".into(), "duplicate".into()),
            ("a.rs".into(), "staged_a".into()),
            ("z.rs".into(), "duplicate".into()),
            ("z.rs".into(), "staged_z".into()),
        ]
    );
    assert!(session.workspace_document_at(&z).is_none());
    assert_eq!(fs::read_to_string(a).unwrap(), disk_a);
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
        let update = scan(&mut session, side, &["broken.rs"]);
        assert!(matches!(
            update.kind,
            ResourceUpdateKind::SubscriptionRejected
        ));
        assert!(matches!(
            update.output.requests.as_slice(),
            [HostRequest::Message { text }] if text.contains("broken.rs") && text.contains("index")
        ));
    }
}
