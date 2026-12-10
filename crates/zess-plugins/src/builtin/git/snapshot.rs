use zess_plugin::{
    HostRequest, Navigation, OperationCompletion, OperationResult, PluginInput, PluginOutput,
    SnapshotPresentation,
};
use zess_services::{QueryRequest, QueryResult};

use super::{Event, Services, Task, cancelled_operation, complete_operation, operation_failed};

pub(super) struct SourceEdit<'a> {
    pub(super) path: &'a str,
    pub(super) presentation: SnapshotPresentation,
}

pub(super) struct PendingSnapshot {
    operation_id: Option<String>,
    commit: String,
    view_primary: Option<String>,
    presentation: SnapshotPresentation,
    task: Task,
}

impl PendingSnapshot {
    pub(super) fn cancel(pending: &mut Option<Self>) -> Option<OperationCompletion> {
        pending
            .take()
            .and_then(|pending| pending.operation_id)
            .map(cancelled_operation)
    }
}

pub(super) struct SnapshotUpdate<'a> {
    pub(super) services: &'a Services,
    pub(super) input: &'a PluginInput,
    pub(super) output: &'a mut PluginOutput,
    pub(super) completions: &'a mut Vec<OperationCompletion>,
    pub(super) event: Event,
}

impl SnapshotUpdate<'_> {
    pub(super) fn run(
        &mut self,
        pending: &mut Option<PendingSnapshot>,
        commit: &str,
        view_primary: Option<&str>,
        edit: Option<&SourceEdit<'_>>,
    ) {
        let event = self.event;
        let output = &mut *self.output;
        if event == Event::Back {
            output.requests.push(HostRequest::Navigate {
                navigation: Navigation::Back,
            });
        }
        let stale = pending.as_ref().is_some_and(|pending| {
            pending.view_primary.as_deref() != view_primary || pending.commit != commit
        });
        if stale || event == Event::ViewLeaving {
            self.completions.extend(PendingSnapshot::cancel(pending));
        }
        if let Some(&SourceEdit { path, presentation }) = edit {
            self.completions.extend(PendingSnapshot::cancel(pending));
            let task = Task::start(
                self.services,
                QueryRequest::Blob {
                    commit: commit.to_owned(),
                    path: path.into(),
                },
            );
            let task = match task {
                Ok(task) => Some(task),
                Err(error) => {
                    operation_failed(
                        self.input.context.operation_id.clone(),
                        zess_error::ErrorReport::capture(&error),
                        output,
                    );
                    None
                }
            };
            if let Some(task) = task {
                if let Some(operation_id) = &self.input.context.operation_id {
                    output.pending_operations.push(operation_id.clone());
                }
                *pending = Some(PendingSnapshot {
                    operation_id: self.input.context.operation_id.clone(),
                    commit: commit.to_owned(),
                    view_primary: view_primary.map(str::to_owned),
                    task,
                    presentation,
                });
            }
        }
        if let Some(snapshot) = pending.as_mut() {
            match snapshot.task.poll() {
                Ok(Some(QueryResult::Snapshot { snapshot: document })) => {
                    complete_operation(
                        snapshot.operation_id.take(),
                        OperationResult::DocumentOpened,
                        output,
                    );
                    output.requests.push(HostRequest::OpenSnapshot {
                        snapshot: document,
                        presentation: snapshot.presentation,
                    });
                    *pending = None;
                }
                Ok(Some(QueryResult::Unsupported { message })) => {
                    operation_failed(
                        snapshot.operation_id.take(),
                        zess_error::ErrorReport::message(message),
                        output,
                    );
                    *pending = None;
                }
                Ok(Some(_)) => {
                    operation_failed(
                        snapshot.operation_id.take(),
                        zess_error::ErrorReport::message(
                            "historical file query returned another kind of result",
                        ),
                        output,
                    );
                    *pending = None;
                }
                Ok(None) => {}
                Err(error) => {
                    operation_failed(
                        snapshot.operation_id.take(),
                        zess_error::ErrorReport::capture(&error),
                        output,
                    );
                    *pending = None;
                }
            }
        }
        if pending.is_some() {
            output.display.as_mut().unwrap().loading = true;
            output.requests.push(HostRequest::Schedule { after_ms: 50 });
        }
    }
}
