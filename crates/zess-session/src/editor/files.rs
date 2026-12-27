use super::*;
use helix_core::{Position, pos_at_coords};
use helix_stdx::{Url, path};
use zess_plugin::review::IndexRepresentation;
use zess_services::{FileRead, QueryPoll, QueryResult, QueryTask};

pub(super) struct FileWatch {
    path: PathBuf,
    observation: Observation,
    reload: Reload,
    deleted: bool,
}

enum Reload {
    Idle,
    Pending,
    Reading { task: QueryTask, version: u64 },
}

impl FileWatch {
    pub(super) fn new(path: &Path, services: &mut NativeServices) -> Result<Self> {
        Ok(Self {
            path: path.to_owned(),
            observation: services.observe_file(path)?,
            reload: Reload::Idle,
            deleted: false,
        })
    }

    pub(super) fn notification_count(&self) -> u64 {
        self.observation.notification_count()
    }

    pub(super) fn take_change(&mut self) -> bool {
        let observed = self.observation.changed();
        if observed {
            self.observation.acknowledge();
        }
        observed
    }

    fn poll(&mut self, text: &mut TextBuffer, services: &mut NativeServices) -> Result<bool> {
        let observed = self.take_change();
        if observed {
            self.reload = Reload::Pending;
        }

        match &mut self.reload {
            Reload::Idle => Ok(false),
            Reload::Pending => {
                // Check for deletion on disk even while local edits prevent a reload.
                if !text.modified() || (observed && text.has_saved_file_snapshot()) {
                    self.reload = Reload::Reading {
                        task: services.start_file_read(&self.path)?,
                        version: text.version(),
                    };
                }
                Ok(false)
            }
            Reload::Reading { task, version } => {
                let version = *version;
                let result = match services.poll_query(task) {
                    Ok(QueryPoll::Pending) => return Ok(false),
                    Ok(QueryPoll::Ready(result)) => result,
                    Err(error) => Err(error),
                };
                let can_reload = !text.modified() && text.version() == version;
                self.reload = if can_reload {
                    Reload::Idle
                } else {
                    Reload::Pending
                };
                let was_deleted = std::mem::take(&mut self.deleted);
                let QueryResult::FileRead { file } = result? else {
                    bail!("file read returned an unexpected result");
                };
                match file {
                    FileRead::Missing { .. } => {
                        self.deleted = text.has_saved_file_snapshot();
                        Ok(was_deleted != self.deleted)
                    }
                    FileRead::Present {
                        target,
                        text: contents,
                    } => {
                        if !can_reload {
                            return Ok(was_deleted);
                        }
                        text.reload_contents(target, &contents);
                        Ok(was_deleted || version != text.version())
                    }
                }
            }
        }
    }
}

fn split_file_location(reference: &str) -> Option<(&str, Position)> {
    let index = |value: &str| {
        if !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        Some(value.parse::<usize>().ok()?.saturating_sub(1))
    };
    let (file, last) = reference.rsplit_once(':')?;
    let last = index(last)?;
    if let Some((file, row)) = file.rsplit_once(':')
        && let Some(row) = index(row)
    {
        return (!file.is_empty()).then(|| (file, Position::new(row, last)));
    }
    (!file.is_empty()).then(|| (file, Position::new(last, 0)))
}

impl Session {
    fn resolve_file_reference(
        &self,
        directory: &Path,
        reference: &str,
    ) -> Result<(PathBuf, Option<Position>)> {
        let resolve = |reference: &str| -> Result<PathBuf> {
            if reference.contains("://") {
                Url::parse(reference)
                    .ok()
                    .and_then(|url| url.to_file_path().ok())
                    .context("reference is not a local file URL")
            } else {
                Ok(directory.join(path::expand(reference)))
            }
        };
        let path = resolve(reference)?;
        let filesystem = self.services.borrow().file_system();
        let (path, position, entry) = match filesystem.metadata(&path) {
            Ok(entry) => (path, None, entry),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput
                ) =>
            {
                let Some((file, position)) = split_file_location(reference) else {
                    return Err(error.into());
                };
                let path = resolve(file)?;
                let entry = filesystem.metadata(&path)?;
                (path, Some(position), entry)
            }
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(entry.is_file(), "{} is not a file", path.display());
        Ok((path, position))
    }

    pub(super) fn open_file_references(
        &mut self,
        source_path: Option<&Path>,
        references: &[String],
    ) -> Result<(BufferId, Option<usize>, u64)> {
        let directory = source_path
            .map(|path| self.absolute(path))
            .as_deref()
            .and_then(Path::parent)
            .unwrap_or(&self.workspace)
            .to_owned();

        let mut opened = None;
        let mut problem = None;
        for reference in references {
            let result =
                self.resolve_file_reference(&directory, reference)
                    .and_then(|(path, location)| {
                        let buffer_id = self.open_workspace_document(Some(&path))?;
                        let text = self
                            .document(buffer_id)
                            .expect("opening a workspace file provides a text document");
                        let position = location
                            .map(|location| pos_at_coords(text.rope().slice(..), location, true));
                        Ok((buffer_id, position, text.document_version()))
                    });
            match result {
                Ok(outcome) => opened = Some(outcome),
                Err(error) => problem = Some(error.context(format!("open {reference:?}"))),
            }
        }
        match (opened, problem) {
            (Some(outcome), problem) => {
                if let Some(error) = problem {
                    self.client_state.status = zess_protocol::SessionStatus::from_error(&error);
                }
                Ok(outcome)
            }
            (None, Some(error)) => Err(error),
            (None, None) => bail!("No file path in the selection"),
        }
    }

    pub(super) fn register_file_buffer(&mut self, text: TextBuffer, watch: FileWatch) -> BufferId {
        let buffer = self.add_buffer(Buffer::Text(text));
        self.file_watches.insert(buffer, watch);
        buffer
    }

    pub(super) fn open_comparison_source(
        &mut self,
        source_buffer_id: BufferId,
        path: &str,
        line: usize,
    ) -> Result<(BufferId, usize, u64)> {
        let absolute = self.plugin_file_path(path)?;
        anyhow::ensure!(
            self.services.borrow().file_system().try_exists(&absolute)?,
            "Git source file no longer exists"
        );
        let index = match self.buffers.get(&source_buffer_id) {
            Some(Buffer::Snapshot { id, text })
                if id.index_representation() == Some(IndexRepresentation::Blob)
                    && id.path == path =>
            {
                Some(text.text())
            }
            Some(Buffer::Text(text)) if text.path() == Some(absolute.as_path()) => None,
            _ => bail!("Git comparison source no longer exists"),
        };

        let buffer_id = self.open_workspace_document(Some(&absolute))?;
        let target = self
            .document(buffer_id)
            .expect("opening a workspace file provides a text document");
        let line = index.map_or(line, |index| {
            let changes = zess_git::compare_lines(&index, &target.text());
            zess_git::LineChange::map_old_line(&changes, line)
        });
        let position = target.line_to_char(line.min(target.line_count() - 1));
        Ok((buffer_id, position, target.document_version()))
    }

    /// Bind before reading, so changes during the initial read remain observable.
    pub(super) fn open_file_buffer(&mut self, path: &Path) -> Result<BufferId> {
        let watch = FileWatch::new(path, &mut self.services.borrow_mut())?;
        let text = TextBuffer::open_with_capabilities(
            path,
            self.services.borrow().file_system(),
            self.syntax_provider.clone(),
        )?;
        Ok(self.register_file_buffer(text, watch))
    }

    pub(super) fn rebind_file_watch(&mut self, buffer: BufferId) -> Result<()> {
        let Some(Buffer::Text(text)) = self.buffers.get(&buffer) else {
            return Ok(());
        };
        let Some(path) = text.path() else {
            return Ok(());
        };
        let watch = FileWatch::new(path, &mut self.services.borrow_mut());
        self.remove_file_watch(buffer);
        let mut watch = watch?;
        // Re-read after binding to cover writes between saving and registration.
        watch.reload = Reload::Pending;
        self.file_watches.insert(buffer, watch);
        Ok(())
    }

    pub(super) fn remove_file_watch(&mut self, buffer: BufferId) {
        self.file_watches.remove(&buffer);
    }

    pub(super) fn file_deleted(&self, buffer: BufferId) -> bool {
        self.file_watches
            .get(&buffer)
            .is_some_and(|watch| watch.deleted)
    }

    pub(super) fn poll_file_changes(&mut self) -> bool {
        let mut changed = false;
        let mut services = self.services.borrow_mut();
        for (&id, watch) in &mut self.file_watches {
            let Some(Buffer::Text(text)) = self.buffers.get_mut(&id) else {
                continue;
            };
            match watch.poll(text, &mut services) {
                Ok(updated) => changed |= updated,
                Err(error) => {
                    self.client_state.status =
                        zess_protocol::SessionStatus::from_error(&error.context("file reload"));
                    changed = true;
                }
            }
        }
        changed
    }
}
