use super::*;
use crate::editor::confirmation::PendingCommand;
use zess_plugins::builtin::FILES_DELETE;
use zess_protocol::CommandOutcome;
use zess_services::FileOperation;

pub(in crate::editor) enum SaveTarget {
    View {
        origin: ViewId,
        close: bool,
    },
    Page {
        subscription_id: u64,
        page_id: PageId,
        close: bool,
    },
    Model(PageId),
}

pub(in crate::editor) struct FileSave {
    buffer: BufferId,
    operations: Rc<Vec<FileOperation>>,
    target: SaveTarget,
}

fn deleted_directories(operations: &[FileOperation]) -> impl Iterator<Item = &str> {
    operations.iter().filter_map(|operation| match operation {
        FileOperation::Delete {
            path,
            directory: true,
        } => Some(path.as_str()),
        _ => None,
    })
}

impl FileSave {
    pub(in crate::editor) fn question(&self) -> String {
        let directories = deleted_directories(&self.operations)
            .map(|path| format!("{path:?}"))
            .collect::<Vec<_>>();
        format!(
            "Save changes and recursively delete {}?",
            directories.join(", ")
        )
    }
}

impl Session {
    pub(in crate::editor) fn defer_file_save(
        &mut self,
        buffer: BufferId,
        target: SaveTarget,
    ) -> Result<bool> {
        let Some(operations) = self.builtins.pending_file_operations(buffer) else {
            return Ok(false);
        };
        if deleted_directories(&operations).next().is_none()
            || !self.requires_confirmation(FILES_DELETE)
        {
            return Ok(false);
        }
        self.confirm_command(PendingCommand::SaveFiles(FileSave {
            buffer,
            operations,
            target,
        }))?;
        Ok(true)
    }

    pub(in crate::editor) fn apply_file_save(&mut self, save: FileSave) -> Result<CommandOutcome> {
        anyhow::ensure!(
            self.builtins
                .pending_file_operations(save.buffer)
                .is_some_and(|current| Rc::ptr_eq(&current, &save.operations)),
            "File operations changed. Review them and save again."
        );
        match save.target {
            SaveTarget::View { origin, close } => {
                anyhow::ensure!(
                    self.client_state
                        .views
                        .get(&origin)
                        .is_some_and(|view| view.location.buffer == save.buffer),
                    "file tree is closed"
                );
                self.write_view(origin, "", close)?;
            }
            SaveTarget::Page {
                subscription_id,
                page_id,
                close,
            } => {
                anyhow::ensure!(
                    self.client_state
                        .resources
                        .active
                        .get(&subscription_id)
                        .is_some_and(|page| page.page_id == page_id && page.buffer == save.buffer),
                    "file tree page is closed"
                );
                if self.write_page(subscription_id)? && close {
                    return Ok(self.client_state.resources.page_outcome(
                        subscription_id,
                        vec![zess_plugin::Navigation::Back],
                        None,
                    ));
                }
            }
            SaveTarget::Model(model) => {
                let (dispatch, buffer) = self.page_save_target(model)?;
                anyhow::ensure!(buffer == save.buffer, "file tree model is closed");
                self.write_model(dispatch, buffer)?;
            }
        }
        Ok(CommandOutcome::Applied)
    }
}
