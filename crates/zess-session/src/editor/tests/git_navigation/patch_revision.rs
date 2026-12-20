use super::*;
use std::sync::{Mutex, mpsc};
use zess_git::patch::PatchRow;
use zess_platform::{
    Cancellation, NativeFileSystem, OwnedProcess, ProcessError, ProcessRunner, ProcessSpec,
    SystemProcessRunner,
};
use zess_protocol::resource::{PageInput, PagePatch, PageSource, ResourceRequest};
use zess_protocol::{CommandAction, CommandOutcome};
use zess_watcher::NativeWatchBackend;

struct PauseGitApply(Mutex<mpsc::Receiver<()>>);

impl ProcessRunner for PauseGitApply {
    fn output(
        &self,
        spec: &ProcessSpec,
        input: Option<&[u8]>,
        cancellation: &dyn Cancellation,
    ) -> std::result::Result<std::process::Output, ProcessError> {
        if spec.program == "git" && spec.args.iter().any(|arg| arg == "apply") {
            self.0
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .map_err(anyhow::Error::from)?;
        }
        SystemProcessRunner.output(spec, input, cancellation)
    }

    fn spawn(&self, spec: &ProcessSpec) -> std::result::Result<OwnedProcess, ProcessError> {
        SystemProcessRunner.spawn(spec)
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The same selection is submitted with stale and current revisions so the test can compare both outcomes against the Index."
)]
fn staging_rows_requires_the_published_diff_revision() {
    let (fixture, path) = repository();
    fs::write(&path, "historical\nfirst addition\nsecond addition\n").unwrap();
    let (release, pause) = mpsc::channel();
    let services = NativeServices::with_backends(
        &fixture.0,
        Arc::new(NativeFileSystem),
        Arc::new(PauseGitApply(Mutex::new(pause))),
        Arc::new(NativeWatchBackend),
    )
    .unwrap();
    let mut session = Session::with_services(fixture.0.clone(), &[], None, services).unwrap();
    session.handle_resource(ResourceRequest::Subscribe {
        subscription_id: 7,
        page_id: zess_protocol::resource::PageId {
            context_epoch: 0,
            sequence: 7,
        },
        clone_from: None,
        source: PageSource {
            kind: "git".into(),
            argument: Value::Null,
        },
        input: PageInput {
            generation: 1,
            selection: zess_plugin::ItemSelection::default(),
            register: None,
            mode: "normal".into(),
            filter: None,
            source_buffer: None,
            width: 40,
            active: true,
            preview_width: 39,
            preview_height: 22,
        },
    });
    let selection = std::cell::Cell::new(None);
    wait_until(&mut session, |session| {
        for update in session.take_resource_updates() {
            let Some(revision) = update.patch_revision else {
                continue;
            };
            for request in update.output.requests {
                let HostRequest::PreviewGroup { panes, .. } = request else {
                    continue;
                };
                for pane in panes {
                    let PreviewPane::View {
                        content: PreviewContent::GitDiff { diff },
                        ..
                    } = pane
                    else {
                        continue;
                    };
                    let zess_git::DiffSource::Changes { side } = diff.source else {
                        continue;
                    };
                    for file in diff.files {
                        if let Some(row) =
                            file.raw.lines().position(|line| line == "+second addition")
                        {
                            selection.set(Some(PagePatch {
                                revision,
                                side,
                                target: file.target,
                                rows: vec![PatchRow(row)..=PatchRow(row)],
                            }));
                            return true;
                        }
                    }
                }
            }
        }
        false
    });
    let selection = selection.take().unwrap();
    let stale = CommandAction::ApplyPagePatch {
        subscription_id: 7,
        request: PagePatch {
            revision: selection.revision.wrapping_sub(1),
            ..selection.clone()
        },
    };
    assert!(
        matches!(session.begin_operation("stale", &stale), Some(CommandOutcome::Failed { error: zess_error::ErrorReport { message, .. } }) if message.contains("preview changed"))
    );
    assert_eq!(git(&fixture, &["show", ":note.txt"]), "historical");
    let apply = CommandAction::ApplyPagePatch {
        subscription_id: 7,
        request: selection,
    };
    assert_eq!(session.begin_operation("apply", &apply), None);
    wait_until(&mut session, |session| {
        session.take_resource_updates().into_iter().any(|update| {
            update.output.display.is_some_and(|display| {
                display.loading
                    && display.status["git"]["write_command"]
                        == "git … apply --cached --whitespace=nowarn -"
            })
        })
    });
    release.send(()).unwrap();
    wait_until(&mut session, |session| {
        session
            .take_operation_completions()
            .iter()
            .any(|(id, outcome)| {
                id == "apply" && matches!(outcome, CommandOutcome::GitUpdated { .. })
            })
    });
    let updated = session
        .take_resource_updates()
        .into_iter()
        .filter_map(|update| update.output.display)
        .next_back()
        .unwrap();
    assert!(updated.status["git"]["write_command"].is_null());
    assert_eq!(
        git(&fixture, &["show", ":note.txt"]),
        "historical\nsecond addition"
    );
}
