use super::*;
use zess_git::{DiffSide, DiffTarget};
use zess_protocol::resource::{
    GitComparison, GitComparisonOutcome, ResourceEvent, ResourceUpdateKind,
};

fn target(path: &str) -> DiffTarget {
    DiffTarget {
        path: path.into(),
        original_path: None,
    }
}

fn compare(session: &mut Session, request_id: u64, side: DiffSide, path: &str) {
    session.handle_resource(ResourceRequest::ProjectComparison {
        subscription_id: 1,
        request_id,
        side,
        target: target(path),
    });
}

#[test]
fn a_new_project_request_supersedes_only_the_same_side_and_target() {
    let fixture = nested_changes();
    let mut session = fixture.session(&[]);
    subscribe_sidebar(&mut session);
    let path = "dir/modified.txt";
    let deleted = "dir/nested/deleted.txt";
    compare(&mut session, 1, DiffSide::Staged, path);
    compare(&mut session, 2, DiffSide::Unstaged, path);
    compare(&mut session, 3, DiffSide::Unstaged, deleted);
    session.handle_resource(ResourceRequest::Update {
        subscription_id: 1,
        input: sidebar_input(1),
        event: ResourceEvent::OpenGitComparison {
            side: DiffSide::Staged,
            target: target(path),
        },
    });
    compare(&mut session, 4, DiffSide::Staged, path);

    let mut project = HashMap::new();
    let mut navigation = None;
    wait_until(&mut session, |session| {
        for (replaceable, update) in session.take_resource_publications(true) {
            match update.kind {
                ResourceUpdateKind::ProjectComparison {
                    request_id,
                    outcome,
                } => {
                    assert!(!replaceable);
                    assert_eq!(update.subscription_id, 1);
                    let GitComparisonOutcome::Document(document) = outcome else {
                        panic!("expected a project document for request {request_id}");
                    };
                    assert_ne!(request_id, 1);
                    assert!(project.insert(request_id, document).is_none());
                }
                ResourceUpdateKind::GitComparison(GitComparisonOutcome::Document(document)) => {
                    assert_eq!(update.generation, 1);
                    assert!(navigation.replace(document).is_none());
                }
                _ => {}
            }
        }
        navigation.is_some() && project.len() == 3
    });

    assert!(matches!(
        &project[&2].comparison,
        GitComparison::Unstaged { target: file, baseline }
            if *file == target(path) && baseline.text == "staged\n"
    ));
    assert_eq!(
        session.document(project[&2].buffer_id).unwrap().text(),
        "worktree\n"
    );
    assert!(matches!(
        &project[&3].comparison,
        GitComparison::UnstagedDeletion { target: file, baseline }
            if *file == target(deleted) && baseline.text == "baseline\n"
    ));
    assert!(matches!(
        &project[&4].comparison,
        GitComparison::Staged { target: file, baseline, patch_revision: Some(_), .. }
            if *file == target(path) && baseline == "baseline\n"
    ));
    assert_eq!(
        session.document(project[&4].buffer_id).unwrap().text(),
        "staged\n"
    );
    let navigation = navigation.unwrap();
    assert_eq!(navigation.comparison, project[&4].comparison);
    assert_ne!(navigation.buffer_id, project[&4].buffer_id);
}

#[test]
fn releasing_the_sidebar_closes_unpublished_project_snapshots() {
    let fixture = nested_changes();
    let mut session = fixture.session(&[]);
    subscribe_sidebar(&mut session);
    compare(&mut session, 1, DiffSide::Staged, "dir/modified.txt");
    compare(
        &mut session,
        2,
        DiffSide::Unstaged,
        "dir/nested/deleted.txt",
    );
    wait_until(&mut session, |session| {
        session.client_state.resources.comparison_documents.len() == 2
    });
    let buffers = session.client_state.resources.comparison_documents.clone();
    session.handle_resource(ResourceRequest::Release { subscription_id: 1 });
    for buffer in buffers {
        assert!(session.document(buffer).is_none());
    }
    assert!(
        session
            .take_resource_updates()
            .iter()
            .all(|update| update.subscription_id != 1)
    );
}
