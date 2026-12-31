use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{HostRequest, IdentityRegistry, KeyScopeId};

pub struct CommandInvocation<T = String> {
    pub name: T,
    pub argument: Option<T>,
}

impl CommandInvocation<&str> {
    pub fn into_owned(self) -> CommandInvocation {
        CommandInvocation {
            name: self.name.to_owned(),
            argument: self.argument.map(str::to_owned),
        }
    }
}

impl<T: AsRef<str>> CommandInvocation<T> {
    pub fn script_argument(&self) -> serde_json::Value {
        match &self.argument {
            Some(argument) => serde_json::json!({ "argument": argument.as_ref() }),
            None => serde_json::json!({}),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum CommandSurface {
    #[default]
    Workspace,
    SessionManager,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum CommandScope {
    Workspace,
    Focused {
        scopes: Vec<String>,
        surface: Option<CommandSurface>,
    },
    Buffer(Vec<String>),
}

impl CommandScope {
    pub fn focused(scopes: &[&str]) -> Self {
        Self::Focused {
            scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            surface: None,
        }
    }

    pub fn buffer(kind: &str) -> Self {
        Self::Buffer(vec![kind.to_owned()])
    }
}

#[derive(Clone, Copy, Default)]
pub struct CommandContext<'a> {
    pub surface: CommandSurface,
    pub scopes: &'a [KeyScopeId],
    pub buffer_kind: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub struct ConfirmableAction {
    pub id: &'static str,
    pub default_confirm: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommandInfo {
    pub id: String,
    pub description: String,
    pub command_line: Option<CommandLineEntry>,
    pub scope: CommandScope,
    #[serde(skip)]
    focused_scopes: Vec<KeyScopeId>,
    #[serde(skip)]
    pub(super) native: bool,
    #[serde(skip)]
    pub(super) confirm: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) argument_completions: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) subcommand_completions: BTreeMap<String, Vec<String>>,
}

impl CommandInfo {
    fn bind_scopes(&mut self, identities: &IdentityRegistry) {
        if let CommandScope::Focused { scopes, .. } = &self.scope {
            self.focused_scopes = scopes
                .iter()
                .map(|scope| identities.intern_scope(scope))
                .collect();
        }
    }

    pub fn available_in(&self, context: CommandContext<'_>) -> bool {
        match &self.scope {
            CommandScope::Workspace => context.surface == CommandSurface::Workspace,
            CommandScope::Focused { surface, .. } => {
                surface.is_none_or(|surface| context.surface == surface)
                    && self
                        .focused_scopes
                        .iter()
                        .any(|scope| context.scopes.contains(scope))
            }
            CommandScope::Buffer(kinds) => {
                kinds.iter().any(|kind| context.buffer_kind == Some(kind))
            }
        }
    }

    pub fn require_available(&self, context: CommandContext<'_>, name: &str) -> anyhow::Result<()> {
        if self.available_in(context) {
            return Ok(());
        }
        match &self.scope {
            CommandScope::Workspace => anyhow::bail!("command {name} requires a workspace"),
            CommandScope::Focused {
                surface: Some(CommandSurface::Workspace),
                ..
            } if context.surface != CommandSurface::Workspace => {
                anyhow::bail!("command {name} requires a workspace")
            }
            CommandScope::Focused { scopes, .. } => {
                anyhow::bail!("command {name} requires focus in {}", scopes.join(" or "))
            }
            CommandScope::Buffer(kinds) => {
                anyhow::bail!("command requires a {} buffer ({name})", kinds.join(" or "))
            }
        }
    }

    pub fn require_buffer(&self, buffer_kind: Option<&str>, name: &str) -> anyhow::Result<()> {
        if matches!(self.scope, CommandScope::Buffer(_)) {
            self.require_available(
                CommandContext {
                    buffer_kind,
                    ..Default::default()
                },
                name,
            )?;
        }
        Ok(())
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
    OpenOutline,
    Request(HostRequest),
    External(H),
    SelectedLines(H),
    BufferEvent { kind: String, event: String },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CommandCatalog {
    commands: BTreeMap<String, CommandInfo>,
    aliases: BTreeMap<String, String>,
}

impl CommandCatalog {
    pub(super) fn bind(
        &mut self,
        identities: &IdentityRegistry,
        implementations: &BTreeMap<String, crate::BindingCommand>,
    ) {
        for command in self.commands.values_mut() {
            command.bind_scopes(identities);
            command.native = matches!(
                implementations.get(&command.id),
                Some(crate::BindingCommand::Native)
            );
        }
    }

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
        scope: CommandScope,
        native: bool,
        identities: &IdentityRegistry,
    ) {
        let mut command = CommandInfo {
            id: id.to_owned(),
            description: description.to_owned(),
            command_line: None,
            scope,
            focused_scopes: Vec::new(),
            native,
            confirm: self.commands.get(id).and_then(|command| command.confirm),
            argument_completions: Vec::new(),
            subcommand_completions: BTreeMap::new(),
        };
        command.bind_scopes(identities);
        self.commands.insert(id.to_owned(), command);
    }

    pub(super) fn action_mut(&mut self, id: &str) -> Option<&mut CommandInfo> {
        self.commands.get_mut(id)
    }

    pub(super) fn set_argument_completions(
        &mut self,
        id: &str,
        after: &[&str],
        values: Vec<String>,
    ) {
        let command = self
            .commands
            .get_mut(id)
            .expect("the command must be registered before setting its argument completions");
        if after.is_empty() {
            command.argument_completions = values;
        } else {
            command
                .subcommand_completions
                .insert(after.join(" "), values);
        }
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
            .filter(|(_, target)| *target == id)
            .map(|(alias, _)| alias.clone())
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
