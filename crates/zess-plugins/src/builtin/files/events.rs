use anyhow::{Context, Result, bail};
use zess_filter::Case;
use zess_plugin::{HostRequest, ItemSelection, PathFilter, PluginInput, PluginOutput};
use zess_services::DirectoryEntryKind;

use super::{
    Entry, Event, FileView, FindSession, Model, RenameSession, Services, browser, message,
    operations::{FilePrompt, FilePromptResult},
    parent,
};
use crate::builtin::file_actions::{Source, Target, TargetKind};

impl FileView {
    #[expect(
        clippy::too_many_lines,
        reason = "The event dispatch keeps each file action beside the selection, filter, and tree state that determines its target."
    )]
    pub(super) fn handle_event(
        &mut self,
        services: &Services,
        model: &mut Model,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
    ) -> Result<()> {
        let primary = input.selection.primary.as_deref();
        let current = primary.and_then(|path| selected_entry(self.find.as_ref(), model, path));
        match event {
            Event::Init | Event::Navigate => {
                if let Some(path) = input.argument["path"].as_str() {
                    let mut directory = parent(path);
                    while !directory.is_empty() {
                        self.expanded.insert(directory.clone());
                        directory = parent(&directory);
                    }
                    self.target = Some(path.into());
                }
            }
            Event::FileDirectories => {
                self.requested_directories = match &input.resource_argument {
                    Some(zess_plugin::ResourceArgument::FileDirectories(paths)) => {
                        paths.iter().cloned().collect()
                    }
                    _ => serde_json::from_value(input.argument.clone())
                        .context("Files directory request requires paths")?,
                };
            }
            Event::Left => {
                if let Some(entry) = current {
                    if self.filter.contains_scope(&entry.path) || !self.expanded.remove(&entry.path)
                    {
                        let parent = parent(&entry.path);
                        if !parent.is_empty() {
                            output.selection = Some(browser::single(Some(parent)));
                        }
                    } else {
                        self.expanded
                            .retain(|path| !path.starts_with(&format!("{}/", entry.path)));
                    }
                }
            }
            Event::Right | Event::Toggle => {
                if let Some(entry) = current
                    && entry.kind == DirectoryEntryKind::Directory
                    && !self.filter.contains_scope(&entry.path)
                    && (event == Event::Right || !self.expanded.remove(&entry.path))
                {
                    self.expanded.insert(entry.path.clone());
                }
            }
            Event::YankPath
            | Event::YankAbsolutePath
            | Event::YankName
            | Event::YankContent
            | Event::YankDiff => self.yank_selection(services, model, event, input, output)?,
            Event::Find => {
                self.target = None;
                self.find = Some(FindSession::new(input.view_selection().clone()));
                output.requests.push(HostRequest::SetMode {
                    mode: "find".into(),
                });
                output
                    .requests
                    .push(FilePrompt::Find.request(String::new()));
            }
            Event::MiniBufferChanged
                if input.argument["purpose"]
                    .as_str()
                    .and_then(FilePrompt::from_purpose)
                    == Some(FilePrompt::Find) =>
            {
                if let Some(find) = &mut self.find {
                    let query = PathFilter::compile(
                        input.query.as_ref().context("Find query is required")?,
                        Case::Sensitive,
                    )?;
                    find.set_query(query);
                    output.selection = Some(ItemSelection::default());
                }
            }
            Event::LayerResult => self.submit_prompt(services, model, input, output)?,
            Event::ToggleIgnored => {
                self.show_ignored = !self.show_ignored;
                self.requested_directories.clear();
                if let Some(find) = &mut self.find {
                    find.restart();
                }
            }
            Event::FilterChanged => {
                self.filter = PathFilter::compile(
                    input.query.as_ref().context("Filter query is required")?,
                    Case::Sensitive,
                )?;
                self.target = None;
            }
            Event::Select => self.target = None,
            Event::Open | Event::Edit | Event::EditLayer => {
                if let Some(entry) = current
                    && entry.kind != DirectoryEntryKind::Directory
                {
                    open(output, &entry.path, event == Event::EditLayer);
                }
            }
            Event::Create | Event::Rename | Event::Delete | Event::UndoPending | Event::Save => {
                self.edit_files(services, model, event, input, output)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn edit_files(
        &mut self,
        services: &Services,
        model: &mut Model,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
    ) -> Result<()> {
        let primary = input.selection.primary.as_deref();
        let selected = &input.selection.selected;
        let operation_entry = |path: &str| selected_entry(self.find.as_ref(), model, path);
        match event {
            Event::Create => {
                let current = primary.and_then(operation_entry);
                if let Some(path) = primary
                    && current.is_none()
                    && !model
                        .pending
                        .iter()
                        .any(|operation| operation.path() == path)
                {
                    bail!("Selected path is unavailable: {path}");
                }
                let mut directory = match current {
                    Some(entry) if entry.kind == DirectoryEntryKind::Directory => {
                        entry.path.clone()
                    }
                    Some(entry) => parent(&entry.path),
                    None => String::new(),
                };
                if !directory.is_empty() {
                    directory.push('/');
                }
                self.rename = None;
                output.requests.push(FilePrompt::Create.request(directory));
            }
            Event::Rename => {
                let targets = model.edit_targets(selected, operation_entry)?;
                if let Some(rename) = RenameSession::start(targets) {
                    output.requests.push(rename.prompt(model));
                    self.rename = Some(rename);
                } else {
                    output.requests.push(message("Select a path to rename"));
                }
            }
            Event::Delete => {
                let targets = model.edit_targets(selected, operation_entry)?;
                model.plan_delete(services, targets)?;
            }
            Event::UndoPending => model.undo_pending(selected),
            Event::Save => {
                output.command_error = model.save(services)?;
                if output.command_error.is_none() {
                    output.requests.push(message("Saved file operations"));
                }
            }
            _ => unreachable!("file edit dispatch only accepts file operations"),
        }
        Ok(())
    }

    fn yank_selection(
        &mut self,
        services: &Services,
        model: &Model,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
    ) -> Result<()> {
        let selected = input
            .selection
            .selected
            .iter()
            .map(|path| {
                selected_entry(self.find.as_ref(), model, path)
                    .ok_or_else(|| anyhow::anyhow!("Selected path is unavailable: {path}"))
                    .map(|entry| Target {
                        path: entry.path.clone(),
                        name: entry.name.clone(),
                        kind: if entry.kind == DirectoryEntryKind::Directory {
                            TargetKind::Directory
                        } else {
                            TargetKind::File {
                                source: Source::Worktree,
                                original_path: None,
                            }
                        },
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        self.yanks.queue(services, event, input, selected, output)
    }

    fn submit_prompt(
        &mut self,
        services: &Services,
        model: &mut Model,
        input: &PluginInput,
        output: &mut PluginOutput,
    ) -> Result<()> {
        match FilePromptResult::parse(&input.argument)? {
            Some(FilePromptResult::FindCancelled) => {
                if let Some(find) = self.find.take() {
                    output.selection = Some(find.original_selection);
                }
                output.requests.push(HostRequest::SetMode {
                    mode: "normal".into(),
                });
            }
            Some(FilePromptResult::FindAccepted) => {
                if let Some(find) = &self.find {
                    let path = input.selection.primary.as_deref().filter(|path| {
                        find.traversal
                            .entries
                            .iter()
                            .any(|entry| entry.path == *path && find.query.is_match(&entry.path))
                    });
                    let Some(path) = path else {
                        bail!("No file selected");
                    };
                    open(output, path, false);
                }
            }
            Some(FilePromptResult::Create(text)) => model.plan_create(services, text)?,
            Some(FilePromptResult::Rename(Some(text))) if let Some(rename) = &mut self.rename => {
                match rename.submit(text, model, services)? {
                    Some(request) => output.requests.push(request),
                    None => self.rename = None,
                }
            }
            Some(FilePromptResult::Rename(None)) => self.rename = None,
            Some(FilePromptResult::Rename(Some(_))) | None => {}
        }
        Ok(())
    }
}

fn selected_entry<'a>(
    find: Option<&'a FindSession>,
    model: &'a Model,
    path: &str,
) -> Option<&'a Entry> {
    if let Some(find) = find {
        find.traversal
            .entries
            .iter()
            .find(|entry| entry.path == path)
    } else {
        model.entry(path)
    }
}

fn open(output: &mut PluginOutput, path: &str, layer: bool) {
    output.requests.push(if layer {
        HostRequest::FileLayer {
            path: path.into(),
            line: 0,
        }
    } else {
        HostRequest::OpenBrowserSource {
            path: path.into(),
            line: 0,
        }
    });
}
