use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{HostRequest, Navigation};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommandInfo {
    pub id: String,
    pub description: String,
    pub command_line: Option<CommandLineEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    required_buffer_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) argument_completions: Vec<String>,
}

impl CommandInfo {
    pub(super) fn available_in(&self, buffer_kind: Option<&str>) -> bool {
        self.required_buffer_kind
            .as_deref()
            .is_none_or(|required| buffer_kind == Some(required))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommandLineEntry {
    pub name: String,
    pub aliases: Vec<String>,
}

#[derive(Clone)]
pub enum CommandImplementation<H> {
    Native,
    Request(HostRequest),
    External(H),
    BufferEvent { kind: String, event: String },
}

impl<H> CommandImplementation<H> {
    pub(super) fn required_buffer_kind(&self) -> Option<&str> {
        match self {
            Self::BufferEvent { kind, .. }
            | Self::Request(HostRequest::BufferEvent { kind, .. }) => Some(kind),
            Self::Request(HostRequest::Navigate {
                navigation:
                    Navigation::Page {
                        source: Some(source),
                        ..
                    },
            }) => Some(&source.kind),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CommandCatalog {
    commands: BTreeMap<String, CommandInfo>,
    aliases: BTreeMap<String, String>,
}

impl CommandCatalog {
    pub fn iter(&self) -> impl Iterator<Item = &CommandInfo> {
        self.commands.values()
    }

    pub fn resolve(&self, name: &str) -> Option<&CommandInfo> {
        self.commands.get(self.resolve_name(name))
    }

    pub(super) fn resolve_name<'a>(&'a self, name: &'a str) -> &'a str {
        if self.commands.contains_key(name) {
            name
        } else {
            self.aliases.get(name).map_or(name, String::as_str)
        }
    }

    pub fn command_line_entries(&self) -> impl Iterator<Item = (&CommandInfo, &CommandLineEntry)> {
        self.commands
            .values()
            .filter_map(|command| Some((command, command.command_line.as_ref()?)))
    }

    pub fn resolve_command_line(&self, name: &str) -> Option<&CommandInfo> {
        if let Some(id) = self.aliases.get(name) {
            return self
                .commands
                .get(id)
                .filter(|command| command.command_line.is_some());
        }
        self.command_line_entries()
            .find(|(_, entry)| entry.name == name)
            .map(|(command, _)| command)
    }

    pub(super) fn register_action(
        &mut self,
        id: &str,
        description: &str,
        required_buffer_kind: Option<&str>,
    ) {
        self.commands.insert(
            id.to_owned(),
            CommandInfo {
                id: id.to_owned(),
                description: description.to_owned(),
                command_line: None,
                required_buffer_kind: required_buffer_kind.map(str::to_owned),
                argument_completions: Vec::new(),
            },
        );
    }

    pub(super) fn set_argument_completions(&mut self, id: &str, values: Vec<String>) {
        self.commands
            .get_mut(id)
            .expect("the command must be registered before setting its argument completions")
            .argument_completions = values;
    }

    pub(super) fn register_command_line(&mut self, id: &str, name: &str) {
        for command in self.commands.values_mut() {
            if command.id != id
                && command
                    .command_line
                    .as_ref()
                    .is_some_and(|entry| entry.name == name)
            {
                command.command_line = None;
            }
        }
        let aliases = self
            .aliases
            .iter()
            .filter_map(|(alias, target)| (target == id).then(|| alias.clone()))
            .collect();
        if let Some(command) = self.commands.get_mut(id) {
            command.command_line = Some(CommandLineEntry {
                name: name.to_owned(),
                aliases,
            });
        }
    }

    pub fn register_alias(&mut self, alias: &str, name: &str) {
        let id = self
            .resolve_command_line(name)
            .map_or_else(|| name.to_owned(), |command| command.id.clone());
        if let Some(previous) = self.aliases.insert(alias.to_owned(), id.clone())
            && let Some(entry) = self
                .commands
                .get_mut(&previous)
                .and_then(|command| command.command_line.as_mut())
        {
            entry.aliases.retain(|entry| entry != alias);
        }
        if let Some(entry) = self
            .commands
            .get_mut(&id)
            .and_then(|command| command.command_line.as_mut())
        {
            entry.aliases.push(alias.to_owned());
            entry.aliases.sort();
        }
    }
}
