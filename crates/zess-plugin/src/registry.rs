use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    rc::Rc,
};

#[cfg(test)]
mod tests;

use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Map, Value};
use unicode_width::UnicodeWidthChar;

use crate::{
    BindingCatalog, BindingCommand, BufferKindId, BufferKindName, BufferPluginHandle, CliHandler,
    CommandCatalog, CommandImplementation, ConfirmableAction, EditorOptions, HostRequest,
    IdentityRegistry, KeySequence, Keymap, ModeId, NativeApiHandler, OUTLINE, OutlineAction,
    PluginRegistrar,
};

const OUTLINE_SYMBOLS: &str = "text.symbols";
const OUTLINE_SYMBOL_EVENTS: &[&str] = &[
    "init",
    "refresh",
    "render",
    "open",
    "view_cloned",
    "view_entered",
    "mode_changed",
    "toggle",
    "fold",
    "unfold",
    "filter_changed",
];

#[derive(Clone)]
pub struct Plugin(Rc<str>);

impl Plugin {
    pub fn namespace(&self) -> &str {
        &self.0
    }
}

#[derive(Clone)]
pub enum ApiHandler<H> {
    Native(NativeApiHandler),
    Script(H),
}

#[derive(Clone)]
pub enum BufferBackend<H> {
    External(H),
    Outline(H),
    Native(BufferPluginHandle),
}

#[derive(Clone)]
pub struct ModeRegistration {
    pub kind: BufferKindId,
    pub name: ModeId,
}

struct ContextRegistration {
    field: String,
    events: Vec<String>,
}

pub fn merge_options(
    options: &mut Map<String, Value>,
    fields: impl IntoIterator<Item = (String, Value)>,
) {
    for (key, value) in fields {
        match (options.get_mut(&key), value) {
            (Some(Value::Object(current)), Value::Object(patch)) => merge_options(current, patch),
            (_, value) => {
                options.insert(key, value);
            }
        }
    }
}

pub struct Registry<H> {
    identities: IdentityRegistry,
    buffers: BTreeMap<BufferKindId, BufferBackend<H>>,
    catalog: CommandCatalog,
    cli: BTreeMap<String, Option<CliHandler>>,
    plugins: BTreeMap<String, Plugin>,
    apis: BTreeMap<String, ApiHandler<H>>,
    api_error: Option<String>,
    subscriptions: BTreeMap<String, Vec<H>>,
    commands: BTreeMap<String, CommandImplementation<H>>,
    catalog_revision: u64,
    pub events: BTreeMap<String, H>,
    contexts: BTreeMap<BufferKindId, Vec<ContextRegistration>>,
    pub statuslines: BTreeMap<String, H>,
    view_options: BTreeMap<BufferKindId, Map<String, Value>>,
    pub editor_options: EditorOptions,
    pub which_key: crate::WhichKeyOptions,
    pub on_client_exit: crate::OnClientExit,
    pub keymap: Keymap,
    modes: Vec<ModeRegistration>,
}

impl<H> Default for Registry<H> {
    fn default() -> Self {
        Self::with_identities(IdentityRegistry::default())
    }
}

impl<H> Registry<H> {
    pub fn with_identities(identities: IdentityRegistry) -> Self {
        Self {
            keymap: Keymap::with_identities(identities.clone()),
            catalog: CommandCatalog::default(),
            cli: BTreeMap::new(),
            plugins: BTreeMap::new(),
            api_error: None,
            subscriptions: BTreeMap::new(),
            identities,
            buffers: BTreeMap::new(),
            commands: BTreeMap::new(),
            catalog_revision: 0,
            apis: BTreeMap::new(),
            events: BTreeMap::new(),
            contexts: BTreeMap::new(),
            statuslines: BTreeMap::new(),
            view_options: BTreeMap::new(),
            editor_options: EditorOptions::default(),
            which_key: crate::WhichKeyOptions::default(),
            on_client_exit: crate::OnClientExit::default(),
            modes: Vec::new(),
        }
    }

    pub const fn identities(&self) -> &IdentityRegistry {
        &self.identities
    }

    pub fn owns_plugin(&self, plugin: &Plugin) -> bool {
        self.plugins
            .get(plugin.namespace())
            .is_some_and(|registered| Rc::ptr_eq(&registered.0, &plugin.0))
    }

    pub fn member(&self, plugin: &Plugin, member: &str) -> Result<String> {
        ensure!(self.owns_plugin(plugin), "invalid plugin identity");
        validate_name(member)?;
        Ok(format!("{}@{member}", plugin.namespace()))
    }

    pub fn register_script_api(
        &mut self,
        plugin: Option<&Plugin>,
        name: &str,
        handler: H,
    ) -> Result<()> {
        let name = match plugin {
            Some(plugin) => self.member(plugin, name)?,
            None => {
                validate_name(name)?;
                name.to_owned()
            }
        };
        self.insert_api(name, ApiHandler::Script(handler))
    }

    fn insert_api(&mut self, name: String, handler: ApiHandler<H>) -> Result<()> {
        match self.apis.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(handler);
                Ok(())
            }
            Entry::Occupied(entry) => anyhow::bail!("duplicate API: {}", entry.key()),
        }
    }

    pub fn api(&self, name: &str) -> Result<&ApiHandler<H>> {
        self.apis
            .get(name)
            .with_context(|| format!("unknown API: {name}"))
    }

    pub fn validate_apis(&self) -> Result<()> {
        if let Some(error) = &self.api_error {
            anyhow::bail!("{error}");
        }
        Ok(())
    }

    pub fn subscribe(&mut self, event: String, handler: H) -> Result<()> {
        let (namespace, member) = event.split_once('@').context("expected namespace@event")?;
        validate_name(namespace)?;
        validate_name(member)?;
        self.subscriptions.entry(event).or_default().push(handler);
        Ok(())
    }

    pub fn subscribers(&self, event: &str) -> &[H] {
        self.subscriptions.get(event).map_or(&[], Vec::as_slice)
    }

    pub fn register_buffer(&mut self, kind: &str, backend: BufferBackend<H>) {
        self.catalog_revision += 1;
        self.buffers
            .insert(self.identities.intern_buffer_kind(kind), backend);
    }

    pub fn register_builtin_outline(&mut self, handler: H) {
        self.register_buffer(OUTLINE, BufferBackend::Outline(handler));
        self.register_context(
            OUTLINE,
            OUTLINE_SYMBOLS,
            OUTLINE_SYMBOL_EVENTS
                .iter()
                .map(|event| (*event).to_owned())
                .collect(),
        );
        self.register_command(
            OUTLINE,
            "Open outline",
            crate::CommandScope::Focused {
                scopes: vec!["text".into(), "multi-buffer".into()],
                surface: Some(crate::CommandSurface::Workspace),
            },
            CommandImplementation::OpenOutline,
        );
    }

    pub fn register_event(&mut self, name: String, handler: H) {
        self.catalog_revision += 1;
        self.events.insert(name, handler);
    }

    pub fn buffer_backend(&self, kind: &str) -> Option<&BufferBackend<H>> {
        self.identities
            .buffer_kind(kind)
            .and_then(|kind| self.buffers.get(&kind))
    }

    pub fn buffer_by_id(&self, kind: BufferKindId) -> Option<&BufferBackend<H>> {
        self.buffers.get(&kind)
    }

    pub fn buffer_kinds(&self) -> impl Iterator<Item = BufferKindId> + '_ {
        self.buffers.keys().copied()
    }

    pub fn buffer_backends(&self) -> impl Iterator<Item = &BufferBackend<H>> {
        self.buffers.values()
    }

    pub fn update_view_options(
        &mut self,
        kind: &str,
        fields: impl IntoIterator<Item = (String, Value)>,
    ) {
        let kind = self.identities.intern_buffer_kind(kind);
        merge_options(self.view_options.entry(kind).or_default(), fields);
    }

    pub const fn catalog(&self) -> &CommandCatalog {
        &self.catalog
    }

    pub fn binding_revision(&self) -> u64 {
        self.catalog_revision + self.keymap.revision()
    }

    fn filterable_buffer_kinds(&self) -> impl Iterator<Item = BufferKindId> + '_ {
        self.modes
            .iter()
            .filter(|registration| registration.name == ModeId::FILTER)
            .map(|registration| registration.kind)
    }

    pub fn supports_item_filter(&self, kind: BufferKindId) -> bool {
        self.filterable_buffer_kinds()
            .any(|candidate| candidate == kind)
    }

    fn client_outline(&self) -> bool {
        let Some(kind) = self.identities.buffer_kind(OUTLINE) else {
            return false;
        };
        matches!(self.buffers.get(&kind), Some(BufferBackend::Outline(_)))
            && !self.events.contains_key("input")
            && !self.events.contains_key("selection-changed")
            && self
                .contexts
                .get(&kind)
                .and_then(|fields| fields.iter().find(|field| field.field == OUTLINE_SYMBOLS))
                .is_some_and(|field| {
                    field.events.is_empty()
                        || OUTLINE_SYMBOL_EVENTS
                            .iter()
                            .all(|event| field.events.iter().any(|candidate| candidate == event))
                })
            && !self.catalog.iter().any(|command| {
                let scopes = match &command.scope {
                    crate::CommandScope::Focused { scopes, .. }
                    | crate::CommandScope::Buffer(scopes) => scopes,
                    crate::CommandScope::Workspace => return false,
                };
                scopes.iter().any(|scope| scope == OUTLINE)
                    && match self.commands.get(&command.id) {
                        Some(
                            CommandImplementation::External(_)
                            | CommandImplementation::SelectedLines(_)
                            | CommandImplementation::Request(HostRequest::Session(_)),
                        ) => true,
                        Some(CommandImplementation::BufferEvent { kind, event }) => {
                            kind != OUTLINE || OutlineAction::from_event(event).is_none()
                        }
                        _ => false,
                    }
            })
    }

    pub fn binding_catalog(&self) -> BindingCatalog {
        let client_outline = self.client_outline();
        let implementations = self
            .commands
            .iter()
            .map(|(name, command)| {
                let implementation = match command {
                    CommandImplementation::Native => BindingCommand::Native,
                    CommandImplementation::OpenOutline if client_outline => {
                        BindingCommand::OpenOutline
                    }
                    CommandImplementation::OpenOutline
                    | CommandImplementation::External(_)
                    | CommandImplementation::Request(HostRequest::Session(_)) => {
                        BindingCommand::Script
                    }
                    CommandImplementation::SelectedLines(_) => BindingCommand::SelectedLines,
                    CommandImplementation::Request(request) => {
                        BindingCommand::Request(request.clone())
                    }
                    CommandImplementation::BufferEvent { kind, event } => {
                        BindingCommand::BufferEvent {
                            kind: kind.clone(),
                            event: event.clone(),
                        }
                    }
                };
                (name.clone(), implementation)
            })
            .collect();
        BindingCatalog {
            commands: self.catalog.clone(),
            which_key: self.which_key,
            status: crate::StatusConfig::default(),
            themes: BTreeMap::new(),
            implementations,
            keymap: self.keymap.definition(),
            filterable_kinds: self
                .filterable_buffer_kinds()
                .map(|kind| BufferKindName::from(&*self.identities.buffer_kind_name(kind)))
                .collect(),
        }
    }

    pub fn register_command(
        &mut self,
        id: &str,
        description: &str,
        scope: crate::CommandScope,
        implementation: CommandImplementation<H>,
    ) {
        self.register_action(id, description, scope, implementation);
        self.register_command_line(id, id);
    }

    pub fn register_action(
        &mut self,
        id: &str,
        description: &str,
        scope: crate::CommandScope,
        implementation: CommandImplementation<H>,
    ) {
        self.catalog_revision += 1;
        self.catalog.register_action(
            id,
            description,
            scope,
            matches!(implementation, CommandImplementation::Native),
            &self.identities,
        );
        self.commands.insert(id.to_owned(), implementation);
    }

    pub fn register_command_line(&mut self, id: &str, name: &str) {
        self.catalog_revision += 1;
        self.catalog.register_command_line(id, name);
    }

    pub fn set_command_argument_completions(&mut self, id: &str, values: Vec<String>) {
        self.set_command_argument_completions_after(id, &[], values);
    }

    pub fn set_command_argument_completions_after(
        &mut self,
        id: &str,
        after: &[&str],
        values: Vec<String>,
    ) {
        self.catalog_revision += 1;
        self.catalog.set_argument_completions(id, after, values);
    }

    pub fn register_command_alias(&mut self, alias: &str, name: &str) {
        self.catalog_revision += 1;
        self.catalog.register_alias(alias, name);
    }

    pub fn validate_cli(&self) -> Result<()> {
        for (namespace, handler) in &self.cli {
            anyhow::ensure!(
                handler.is_some(),
                "duplicate plugin CLI namespace: {namespace}"
            );
        }
        Ok(())
    }

    pub fn cli_handler(&self, namespace: &str) -> Result<CliHandler> {
        self.cli
            .get(namespace)
            .with_context(|| format!("unknown plugin CLI namespace: {namespace}"))?
            .clone()
            .with_context(|| format!("duplicate plugin CLI namespace: {namespace}"))
    }

    pub fn lookup_command(&self, name: &str) -> Result<(&str, &CommandImplementation<H>)> {
        let name = self.catalog.resolve_name(name);
        self.commands
            .get_key_value(name)
            .map(|(name, implementation)| (name.as_str(), implementation))
            .ok_or_else(|| anyhow!("unknown command: {name}"))
    }

    pub fn register_context(&mut self, kind: &str, field: &str, events: Vec<String>) {
        self.catalog_revision += 1;
        let fields = self
            .contexts
            .entry(self.identities.intern_buffer_kind(kind))
            .or_default();
        if let Some(registration) = fields
            .iter_mut()
            .find(|registration| registration.field == field)
        {
            registration.events = events;
        } else {
            fields.push(ContextRegistration {
                field: field.to_owned(),
                events,
            });
        }
    }

    pub fn context_fields(&self, kind: &str, event: &str) -> Vec<String> {
        self.identities
            .buffer_kind(kind)
            .and_then(|kind| self.contexts.get(&kind))
            .into_iter()
            .flatten()
            .filter(|registration| {
                registration.events.is_empty()
                    || registration.events.iter().any(|name| name == event)
            })
            .map(|registration| registration.field.clone())
            .collect()
    }

    pub fn modes(&self) -> &[ModeRegistration] {
        &self.modes
    }

    pub fn set_action_confirmation(&mut self, id: &str, confirm: bool) -> Result<()> {
        let action = self
            .catalog
            .action_mut(id)
            .with_context(|| format!("unknown action {id}"))?;
        let enabled = action
            .confirm
            .as_mut()
            .with_context(|| format!("action {id} does not support confirmation"))?;
        *enabled = confirm;
        Ok(())
    }

    pub fn requires_confirmation(&self, action: ConfirmableAction) -> bool {
        self.catalog
            .resolve(action.id)
            .and_then(|command| command.confirm)
            .expect("a confirmable action must be registered with its confirmation setting")
    }

    pub fn view_options_with_overrides(
        &self,
        kind: &str,
        overrides: Option<&serde_json::Map<String, Value>>,
    ) -> Value {
        let mut options = self
            .identities
            .buffer_kind(kind)
            .and_then(|id| self.view_options.get(&id))
            .cloned()
            .unwrap_or_default();
        if let Some(overrides) = overrides {
            merge_options(&mut options, overrides.clone());
        }
        Value::Object(options)
    }

    pub fn view_options(&self, kind: &str) -> Value {
        self.view_options_with_overrides(kind, None)
    }

    pub fn all_view_options(&self) -> BTreeMap<String, Value> {
        self.view_options
            .iter()
            .map(|(kind, options)| {
                let name = self.identities.buffer_kind_name(*kind).to_string();
                (name, Value::Object(options.clone()))
            })
            .collect()
    }

    pub fn validate_view_options_value(&self, kind: Option<&str>, options: &Value) -> Result<()> {
        if !options.is_object() {
            return Err(anyhow!("view options must be an object"));
        }
        match kind {
            Some("help") => {
                crate::command_menu::HelpOptions::parse(options)?;
            }
            Some("diff") => {
                if let Some(value) = options.get("filler-char") {
                    let ch = value.as_str().and_then(|text| text.parse::<char>().ok());
                    if ch.and_then(UnicodeWidthChar::width) != Some(1) {
                        return Err(anyhow!(
                            "diff filler-char must be a single character occupying one terminal cell"
                        ));
                    }
                }
            }
            Some("stack-manager") => {
                crate::Placement::parse(options)?;
            }
            Some("git") => {
                crate::GitLayoutOptions::parse(options)?;
            }
            _ => {}
        }
        if let Some(statusline) = options.get("statusline") {
            let statusline = statusline
                .as_str()
                .ok_or_else(|| anyhow!("statusline must be a string"))?;
            if !statusline.is_empty() && !self.statuslines.contains_key(statusline) {
                return Err(anyhow!("unknown statusline {statusline}"));
            }
        }
        if let Some(formats) = options.get("status-formats") {
            crate::validate_status_formats(formats)?;
        }
        if options
            .get("header-style")
            .is_some_and(|style| !style.is_string())
        {
            return Err(anyhow!("header-style must be a string"));
        }
        if options
            .get("gutter")
            .is_some_and(|gutter| !gutter.is_boolean())
        {
            return Err(anyhow!("gutter must be a boolean"));
        }
        if matches!(kind, Some("text") | None) {
            if let Some(modes) = options.get("line-number") {
                let modes = modes
                    .as_object()
                    .context("line-number must be an object keyed by mode")?;
                for (mode, value) in modes {
                    if mode.trim().is_empty() {
                        return Err(anyhow!("line-number requires a mode name"));
                    }
                    crate::LineNumberStyle::parse(value).with_context(|| {
                        format!("line-number.{mode} must be absolute or relative")
                    })?;
                }
            }
            for key in ["soft-wrap", "inlay-hints"] {
                if options.get(key).is_some_and(|value| !value.is_boolean()) {
                    return Err(anyhow!("{key} must be a boolean"));
                }
            }
        }
        if matches!(kind, Some("text") | None)
            && let Some(value) = options.get("wrap-indicator")
        {
            let Some(indicator) = value.as_str() else {
                return Err(anyhow!("wrap-indicator must be a string"));
            };
            if indicator.chars().any(char::is_control) {
                return Err(anyhow!(
                    "wrap-indicator must not contain control characters"
                ));
            }
        }
        for key in ["double-click-command", "git-directory-click-command"] {
            if options.get(key).is_some_and(|command| !command.is_string()) {
                return Err(anyhow!("{key} must be a string"));
            }
        }
        if let Some(register) = options.get("default-yank-register") {
            let register = register
                .as_str()
                .ok_or_else(|| anyhow!("default-yank-register must be a single character"))?
                .parse::<char>()
                .context("default-yank-register must be a single character")?;
            crate::validate_register_write(register)?;
        }
        if let Some(BufferBackend::Native(backend)) =
            kind.and_then(|kind| self.buffer_backend(kind))
        {
            backend.borrow().validate_view_options(options)?;
        }
        Ok(())
    }

    pub fn validate_view_options(&self) -> Result<()> {
        for kind in self.view_options.keys() {
            let name = self.identities.buffer_kind_name(*kind).to_string();
            self.validate_view_options_value(Some(&name), &self.view_options(&name))
                .with_context(|| format!("view options for {name}"))?;
        }
        Ok(())
    }

    pub fn validate_bindings(&self) -> Result<()> {
        let scopes_and_modes = self.keymap.scopes_and_modes().collect::<BTreeSet<_>>();
        for (scope, mode) in scopes_and_modes {
            let scope = self.identities.scope_name(scope);
            let mode = self.identities.mode_name(mode);
            if &*scope == crate::CONFIRMATION_KEY_SCOPE {
                anyhow::ensure!(&*mode == "prompt", "confirmation keys require prompt mode");
                crate::ConfirmationKeys::resolve(&self.keymap, &self.catalog)?;
                continue;
            }
            let scopes = if &*scope == "global" {
                vec!["global"]
            } else {
                vec!["global", &scope]
            };
            self.validate_bindings_for(&scopes, &mode)?;
        }
        Ok(())
    }

    pub fn validate_bindings_for(&self, scopes: &[&str], mode: &str) -> Result<()> {
        for binding in self.keymap.effective_bindings(scopes, mode) {
            let Some(command) = self.catalog.resolve(binding.command) else {
                return Err(anyhow!(
                    "unknown command {} in key mapping {} ({}, mode {mode})",
                    binding.command,
                    binding.keys.join(" "),
                    scopes.join(" -> ")
                ));
            };
            if command.native
                && (command.id.starts_with("stack.") || scopes.contains(&"stack-manager"))
            {
                crate::StackCommand::parse(&command.id, binding.argument).with_context(|| {
                    format!(
                        "invalid arguments for {} in key mapping {} ({}, mode {mode})",
                        binding.command,
                        binding.keys.join(" "),
                        scopes.join(" -> ")
                    )
                })?;
            }
        }
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && !name.contains('@') && !name.chars().any(char::is_whitespace),
        "invalid plugin name or member: {name:?}"
    );
    Ok(())
}

impl<H> PluginRegistrar for Registry<H> {
    fn register_plugin(&mut self, namespace: &str) -> Result<Plugin> {
        validate_name(namespace)?;
        ensure!(
            !self.plugins.contains_key(namespace),
            "duplicate plugin namespace: {namespace}"
        );
        let plugin = Plugin(namespace.into());
        self.plugins.insert(namespace.to_owned(), plugin.clone());
        Ok(plugin)
    }

    fn register_api(
        &mut self,
        plugin: &Plugin,
        member: &str,
        handler: NativeApiHandler,
    ) -> Result<()> {
        self.insert_api(self.member(plugin, member)?, ApiHandler::Native(handler))
    }

    fn register_native_api(&mut self, name: &str, handler: NativeApiHandler) {
        if let Err(error) = validate_name(name)
            .and_then(|()| self.insert_api(name.to_owned(), ApiHandler::Native(handler)))
        {
            self.api_error = Some(error.to_string());
        }
    }

    fn register_cli(&mut self, namespace: &str, handler: CliHandler) {
        // A conflict disables the namespace regardless of registration order.
        self.cli
            .entry(namespace.to_owned())
            .and_modify(|entry| *entry = None)
            .or_insert(Some(handler));
    }

    fn view_defaults(&mut self, kind: &str, mut options: Map<String, Value>) {
        let kind = self.identities.intern_buffer_kind(kind);
        if let Some(configured) = self.view_options.remove(&kind) {
            merge_options(&mut options, configured);
        }
        self.view_options.insert(kind, options);
    }

    fn scope(&mut self, id: &str, label: &str) {
        self.keymap.register_scope(id, label);
    }

    fn buffer(&mut self, kind: &str, backend: BufferPluginHandle) {
        self.register_buffer(kind, BufferBackend::Native(backend));
    }

    fn register_action(
        &mut self,
        id: &str,
        description: &str,
        scope: crate::CommandScope,
        request: HostRequest,
    ) {
        Registry::register_action(
            self,
            id,
            description,
            scope,
            CommandImplementation::Request(request),
        );
    }

    fn register_command(&mut self, id: &str, name: &str) {
        self.register_command_line(id, name);
    }

    fn register_confirmation(&mut self, action: ConfirmableAction) {
        let command = self
            .catalog
            .action_mut(action.id)
            .expect("confirmation is registered after the action");
        command.confirm = Some(action.default_confirm);
    }

    fn command_alias(&mut self, alias: &str, name: &str) {
        self.register_command_alias(alias, name);
    }

    fn scoped_buffer_command(
        &mut self,
        name: &str,
        description: &str,
        scope: crate::CommandScope,
        kind: &str,
        event: &str,
    ) {
        self.register_command(
            name,
            description,
            scope,
            CommandImplementation::BufferEvent {
                kind: kind.into(),
                event: event.into(),
            },
        );
    }

    fn bind_sequence(&mut self, scope: &str, mode: &str, sequence: KeySequence, command: &str) {
        self.keymap
            .map_sequence(scope, mode, sequence, Some(command.into()), None);
    }

    fn mode(&mut self, kind: &str, name: &str) {
        self.mode_id(kind, self.identities.intern_mode(name));
    }

    fn mode_id(&mut self, kind: &str, mode: ModeId) {
        self.catalog_revision += 1;
        self.modes.push(ModeRegistration {
            kind: self.identities.intern_buffer_kind(kind),
            name: mode,
        });
    }
}
