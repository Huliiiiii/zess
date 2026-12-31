use std::{
    cell::{Ref, RefCell},
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use anyhow::{Context, Result, anyhow};
use bridge::json::Json;
pub use draft::DraftSnapshot;
pub(crate) use plugins::plugin_namespace;
use serde_json::Value;
use steel::{
    SteelVal,
    rerrs::{ErrorKind, SteelErr},
    rvals::{FromSteelVal, IntoSteelVal},
    steel_vm::engine::Engine,
};
use zess_platform::{FileSystem, NativeFileSystem};
use zess_plugin::{
    ApiHandler, BufferBackend, BufferPluginHandle, CliHandler, CommandCatalog,
    CommandImplementation, KeySequence, Keymap, Plugin, PluginHost, PluginRegistrar, Registry,
};
use zess_plugin::{
    BufferId, EditorOptions, HostRequest, PageDataSource, PluginInput, PluginOutput, ViewId,
};
pub use zess_plugin::{
    BufferKindId, IdentityRegistry, KeyResolution, KeyScopeId, KeyState, ModeId, ModeRegistration,
};
use zess_ui::TextStyle;
use zess_wisp::modules::{STANDARD_MODULES, module_paths};

mod bridge;
mod compiler;
mod draft;
mod editor;
mod page;
mod plugins;
mod registration;
mod sources;

#[cfg(test)]
mod tests;

#[derive(Clone)]
struct Handler {
    function: Rc<steel::RootedSteelVal>,
}

impl Handler {
    fn new(function: SteelVal) -> steel::rvals::Result<Self> {
        if !function.is_function() {
            return Err(SteelErr::new(
                ErrorKind::TypeMismatch,
                "registration requires a function".into(),
            ));
        }
        Ok(Self {
            function: Rc::new(function.as_rooted()),
        })
    }

    fn function(&self) -> SteelVal {
        self.function.value().clone()
    }
}

#[derive(Clone)]
struct StatuslineRegion {
    handler: Handler,
    components: Vec<String>,
    elements: Vec<zess_plugin::StatusElement>,
}

impl steel::rvals::Custom for StatuslineRegion {}

#[derive(Clone, Default)]
struct StatuslineLayout {
    left: Option<StatuslineRegion>,
    center: Option<StatuslineRegion>,
    right: Option<StatuslineRegion>,
}

pub enum CommandOutput {
    Native { name: String, argument: Value },
    Request(HostRequest),
    Value(Value),
}

enum ScriptOutput {
    Request(HostRequest),
    Value(Value),
}

impl ScriptOutput {
    fn decode(value: &SteelVal) -> steel::rvals::Result<Self> {
        if let Ok(request) = bridge::Request::from_steelval(value) {
            return Ok(Self::Request(request.0));
        }
        let Json(value) = Json::from_steelval(value)?;
        Ok(serde_json::from_value(value.clone()).map_or(Self::Value(value), Self::Request))
    }
}

struct ScriptView {
    value: steel::RootedSteelVal,
    memories: BTreeMap<ModeId, steel::RootedSteelVal>,
}

struct ScriptState {
    kind: BufferKindId,
    value: steel::RootedSteelVal,
    views: BTreeMap<ViewId, ScriptView>,
}

struct ScriptRegistry {
    plugins: Registry<Handler>,
    runtime: plugins::PluginRuntime,
    notifications: BTreeMap<String, page::Notification>,
    editor: Option<editor::CommandContext>,
    cli: BTreeMap<String, Handler>,
    session_values: BTreeMap<String, Value>,
    configuration_open: bool,
    configured_theme: Option<String>,
    theme_overrides: BTreeMap<String, BTreeMap<String, TextStyle>>,
    builtin_statuslines: BTreeSet<String>,
    builtin_statusline_components: BTreeSet<String>,
    statusline_components: BTreeMap<String, Handler>,
    statusline_layouts: BTreeMap<String, StatuslineLayout>,
    status_mode_labels: BTreeMap<String, String>,
    status_formats: BTreeMap<String, String>,
    status_revision: u64,
    host: Box<dyn Fn(String, Value) -> Value>,
}

struct ModuleSource {
    path: PathBuf,
    source: String,
}

pub struct ScriptRuntime {
    filesystem: Arc<dyn FileSystem>,
    engine: Engine,
    states: BTreeMap<BufferId, ScriptState>,
    registry: Rc<RefCell<ScriptRegistry>>,
    id: usize,
    modules: BTreeMap<String, ModuleSource>,
    sources: sources::Sources,
}

impl ScriptRuntime {
    pub fn new(host: impl Fn(String, Value) -> Value + 'static) -> Result<Self> {
        Self::with_identities(host, IdentityRegistry::default())
    }

    pub fn with_identities(
        host: impl Fn(String, Value) -> Value + 'static,
        identities: IdentityRegistry,
    ) -> Result<Self> {
        Self::with_identities_and_filesystem(host, identities, Arc::new(NativeFileSystem))
    }

    /// Uses `filesystem` for configuration reads and module preloading.
    /// Steel resolves imports through the host filesystem.
    pub fn with_identities_and_filesystem(
        host: impl Fn(String, Value) -> Value + 'static,
        identities: IdentityRegistry,
        filesystem: Arc<dyn FileSystem>,
    ) -> Result<Self> {
        let mut engine = Engine::new_sandboxed();
        bridge::register(&mut engine);
        let registry = Rc::new(RefCell::new(ScriptRegistry {
            plugins: Registry::with_identities(identities),
            runtime: plugins::PluginRuntime::default(),
            notifications: BTreeMap::new(),
            editor: None,
            cli: BTreeMap::new(),
            session_values: BTreeMap::new(),
            configuration_open: true,
            configured_theme: None,
            theme_overrides: BTreeMap::new(),
            builtin_statuslines: BTreeSet::new(),
            builtin_statusline_components: BTreeSet::new(),
            statusline_components: BTreeMap::new(),
            statusline_layouts: BTreeMap::new(),
            status_mode_labels: BTreeMap::new(),
            status_formats: BTreeMap::new(),
            status_revision: 0,
            host: Box::new(host),
        }));
        let id = registration::register(&mut engine, &registry);

        engine.register_value("null", SteelVal::Void);
        let mut runtime = Self {
            filesystem,
            engine,
            states: BTreeMap::new(),
            registry,
            id,
            modules: BTreeMap::new(),
            sources: sources::Sources::default(),
        };

        compiler::compile_and_run(&mut runtime.engine, HELPERS.to_owned(), None)
            .context("initialize script helpers")?;

        for (name, source) in STANDARD_MODULES {
            runtime.register_module_source(name, source, &PathBuf::from(format!("{name}.w")))?;
        }

        let result = compiler::compile_and_run(
            &mut runtime.engine,
            r#"(require "zess/buffer")
                   (require "zess/config")
                   (require (prefix-in standard: "zess/status"))
                   (%register-builtin-statusline "default" standard:default-statusline)"#
                .to_owned(),
            None,
        );
        runtime.sources.bind_pending(&runtime.engine);
        result
            .map_err(|error| runtime.source_error(error, None))
            .context("initialize default statusline")?;

        Ok(runtime)
    }

    pub fn load_builtin_plugins(&mut self) -> Result<()> {
        for (name, path, source, imports) in [
            (
                "#%private/zess/defaults",
                "defaults.w",
                include_str!("../../../plugins/defaults.w"),
                r##"(require "zess/keys")
                   (require "zess/status")
                   (require "#%private/zess/defaults")"##,
            ),
            (
                "#%private/zess/outline",
                "outline.w",
                include_str!("../../../plugins/outline.w"),
                r##"(require-builtin zess/filter)
                   (require "zess/keys")
                   (require "zess/buffer")
                   (require "zess/ui")
                   (require "#%private/zess/outline")"##,
            ),
        ] {
            self.register_module_source(name, source, Path::new(path))?;
            let result = compiler::compile_and_run(&mut self.engine, imports.to_owned(), None);
            self.sources.bind_pending(&self.engine);
            result
                .map_err(|error| self.source_error(error, Some(Path::new(path))))
                .with_context(|| format!("load builtin plugin {path}"))?;
        }
        Ok(())
    }

    pub fn load(&mut self, path: &Path) -> Result<()> {
        let source = self
            .filesystem
            .read_to_string(path)
            .with_context(|| format!("read plugin {}", path.display()))?;

        let path = self
            .filesystem
            .canonicalize(path)
            .with_context(|| format!("resolve plugin {}", path.display()))?;
        let (origin, scheme) = sources::SourceOrigin::translate(&source, &path)?;
        self.sources
            .register(sources::SourceIdentity::ProgramPath(path.clone()), origin);
        let result = compiler::compile_and_run(&mut self.engine, scheme, Some(path.clone()));
        self.sources.bind_pending(&self.engine);
        result
            .map_err(|error| self.source_error(error, Some(&path)))
            .with_context(|| format!("load plugin {}", path.display()))?;
        Ok(())
    }

    /// Preload importable source modules from an explicit host directory.
    /// Modules can be imported as `(require "helpers/path")`.
    /// Symlinks are not followed while preloading.
    pub fn preload_modules(&mut self, directory: &Path) -> Result<()> {
        for (name, path) in module_paths(self.filesystem.as_ref(), directory)? {
            let source = self
                .filesystem
                .read_to_string(&path)
                .with_context(|| format!("read module {}", path.display()))?;
            self.register_module_source(&name, &source, &path)?;
        }
        Ok(())
    }

    /// Register a host-supplied module for imports by name.
    pub fn register_module_source(&mut self, name: &str, source: &str, path: &Path) -> Result<()> {
        if let Some(previous) = self.modules.get(name) {
            if previous.source == source {
                return Ok(());
            }

            return Err(anyhow!(
                "duplicate module {name}: {} conflicts with {}",
                path.display(),
                previous.path.display()
            ));
        }

        let (origin, scheme) = sources::SourceOrigin::translate(source, path)?;
        self.sources.register(
            sources::SourceIdentity::Module(name.to_owned()),
            origin.module(),
        );
        self.engine.register_steel_module(name.to_owned(), scheme);
        self.modules.insert(
            name.to_owned(),
            ModuleSource {
                path: path.to_path_buf(),
                source: source.to_owned(),
            },
        );

        Ok(())
    }

    pub fn dispatch(
        &mut self,
        kind: &str,
        input: &PluginInput,
        host: &mut dyn PluginHost,
    ) -> Result<PluginOutput> {
        let kind = self
            .identities()
            .buffer_kind(kind)
            .ok_or_else(|| anyhow!("unknown buffer kind: {kind}"))?;
        self.dispatch_by_id(kind, input, host)
    }

    pub fn dispatch_by_id(
        &mut self,
        kind: BufferKindId,
        input: &PluginInput,
        host: &mut dyn PluginHost,
    ) -> Result<PluginOutput> {
        let backend = self
            .registry
            .borrow()
            .plugins
            .buffer_by_id(kind)
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "unknown buffer kind: {}",
                    self.identities().buffer_kind_name(kind)
                )
            })?;
        let handler = match backend {
            BufferBackend::External(handler) | BufferBackend::Outline(handler) => handler,
            BufferBackend::Native(backend) => return backend.borrow_mut().update(input, host),
        };
        let projection = matches!(input.event.as_str(), "refresh" | "render")
            && self
                .registry
                .borrow()
                .runtime
                .owns_buffer(&self.identities().buffer_kind_name(kind));
        let mode = self.identities().mode_name(input.mode).to_string();
        let state = self
            .states
            .entry(input.buffer_id)
            .or_insert_with(|| ScriptState {
                kind,
                value: SteelVal::Void.as_rooted(),
                views: BTreeMap::new(),
            });
        if input.event == "view_cloned"
            && let Some(source) = input.argument["source_view"].as_u64()
            && let Some(source) = state.views.get(&source)
        {
            state.views.insert(
                input.view_id,
                ScriptView {
                    value: source.value.value().as_rooted(),
                    memories: source
                        .memories
                        .iter()
                        .map(|(mode, value)| (*mode, value.value().as_rooted()))
                        .collect(),
                },
            );
        }
        let view = state
            .views
            .entry(input.view_id)
            .or_insert_with(|| ScriptView {
                value: SteelVal::Void.as_rooted(),
                memories: BTreeMap::new(),
            });
        let arguments = vec![
            bridge::input(input, mode).context("encode script buffer input")?,
            state.value.value().clone(),
            view.value.value().clone(),
            view.memories
                .get(&input.mode)
                .map_or(SteelVal::Void, |v| v.value().clone()),
        ];
        let evaluate = |runtime: &mut Self| -> Result<_> {
            let input_value = runtime
                .engine
                .call_function_by_name_with_args("buffer-input", arguments)
                .map_err(|e| runtime.source_error(e, None))?;
            let result = runtime
                .engine
                .call_function_with_args(handler.function(), vec![input_value])
                .map_err(|e| runtime.source_error(e, None))?
                .as_rooted();
            let unpacked = runtime
                .engine
                .call_function_by_name_with_args(
                    "unpack-buffer-result",
                    vec![result.value().clone()],
                )
                .map_err(|e| runtime.source_error(e, None))?;
            let values =
                Vec::<SteelVal>::from_steelval(&unpacked).context("decode script buffer result")?;
            let output = bridge::output(&values[3]).context("decode script buffer output")?;
            Ok((values, output))
        };
        let (values, mut output) = if projection {
            let result = self.read_only(evaluate)?;
            if !result.1.requests.is_empty() {
                return Err(anyhow!(
                    "a plugin page projection cannot issue host requests"
                ));
            }
            result
        } else {
            evaluate(self)?
        };
        let state = self.states.get_mut(&input.buffer_id).unwrap();
        output.changed = state.value.value() != &values[0];
        state.value = values[0].as_rooted();
        let view = state.views.get_mut(&input.view_id).unwrap();
        view.value = values[1].as_rooted();
        view.memories.insert(input.mode, values[2].as_rooted());
        Ok(output)
    }

    pub fn is_native_buffer_id(&self, kind: BufferKindId) -> bool {
        matches!(
            self.registry.borrow().plugins.buffer_by_id(kind),
            Some(BufferBackend::Native(_))
        )
    }

    pub fn is_native_buffer(&self, kind: &str) -> bool {
        matches!(
            self.registry.borrow().plugins.buffer_backend(kind),
            Some(BufferBackend::Native(_))
        )
    }

    pub fn page_data_source(&self, kind: &str) -> PageDataSource {
        match self.registry.borrow().plugins.buffer_backend(kind) {
            Some(BufferBackend::Native(backend)) => backend.borrow().page_data_source(),
            _ => PageDataSource::default(),
        }
    }

    pub fn rebuilds_page_projection(&self, kind: &str) -> bool {
        match self.registry.borrow().plugins.buffer_backend(kind) {
            Some(BufferBackend::Native(backend)) => backend.borrow().rebuilds_page_projection(),
            _ => false,
        }
    }

    pub fn uses_native_buffer(&self, kind: &str, backend: &BufferPluginHandle) -> bool {
        matches!(
            self.registry.borrow().plugins.buffer_backend(kind),
            Some(BufferBackend::Native(current)) if Rc::ptr_eq(current, backend)
        )
    }

    pub fn shares_native_buffer(&self, other: &Self, kind: &str) -> bool {
        match other.registry.borrow().plugins.buffer_backend(kind) {
            Some(BufferBackend::Native(backend)) => self.uses_native_buffer(kind, backend),
            _ => false,
        }
    }

    pub fn poll_operations(&mut self) -> Vec<PluginOutput> {
        let mut outputs = Vec::new();
        for backend in self.registry.borrow().plugins.buffer_backends() {
            if let BufferBackend::Native(backend) = backend {
                outputs.extend(backend.borrow_mut().poll_operations());
            }
        }
        outputs
    }

    pub fn remove_view(&mut self, view: ViewId) {
        for state in self.states.values_mut() {
            state.views.remove(&view);
        }
        for backend in self.registry.borrow().plugins.buffer_backends() {
            if let BufferBackend::Native(backend) = backend {
                backend.borrow_mut().remove_view(view);
            }
        }
    }

    pub fn remove_buffer_view(&mut self, buffer: BufferId, view: ViewId) {
        if let Some(state) = self.states.get_mut(&buffer) {
            state.views.remove(&view);
        }
        for backend in self.registry.borrow().plugins.buffer_backends() {
            if let BufferBackend::Native(backend) = backend {
                backend.borrow_mut().remove_buffer_view(buffer, view);
            }
        }
    }

    pub fn remove_buffer(&mut self, buffer: BufferId) {
        self.states.remove(&buffer);
        for backend in self.registry.borrow().plugins.buffer_backends() {
            if let BufferBackend::Native(backend) = backend {
                backend.borrow_mut().remove_buffer(buffer);
            }
        }
    }

    pub fn register_native_command(
        &mut self,
        id: &str,
        description: &str,
        scope: zess_plugin::CommandScope,
    ) {
        self.registry.borrow_mut().plugins.register_command(
            id,
            description,
            scope,
            CommandImplementation::Native,
        );
    }

    pub fn register_native_action(
        &mut self,
        id: &str,
        description: &str,
        scope: zess_plugin::CommandScope,
    ) {
        self.registry.borrow_mut().plugins.register_action(
            id,
            description,
            scope,
            CommandImplementation::Native,
        );
    }

    pub fn resolve_command_line(&self, name: &str) -> Result<String> {
        self.with_commands(|commands| {
            commands
                .resolve_command_line(name)
                .map(|command| command.id.clone())
                .ok_or_else(|| anyhow!("unknown command: {name}"))
        })
    }

    pub fn register_command_line(&mut self, id: &str, name: &str) {
        self.registry
            .borrow_mut()
            .plugins
            .register_command_line(id, name);
    }

    pub fn set_command_argument_completions(&mut self, id: &str, values: Vec<String>) {
        self.registry
            .borrow_mut()
            .plugins
            .set_command_argument_completions(id, values);
    }

    pub fn set_command_argument_completions_after(
        &mut self,
        id: &str,
        after: &[&str],
        values: Vec<String>,
    ) {
        self.registry
            .borrow_mut()
            .plugins
            .set_command_argument_completions_after(id, after, values);
    }

    pub fn register_command_alias(&mut self, alias: &str, name: &str) {
        self.registry
            .borrow_mut()
            .plugins
            .register_command_alias(alias, name);
    }

    pub fn call_cli(
        &mut self,
        namespace: &str,
        args: &[String],
        stdin: Option<&str>,
    ) -> Result<Value> {
        let handler = self.registry.borrow().cli.get(namespace).cloned();
        let Some(handler) = handler else {
            let native = self.registry.borrow().plugins.cli_handler(namespace)?;
            return native(args, stdin);
        };
        let args = args.to_vec().into_steelval()?;
        let input = match stdin {
            Some(input) => input.into_steelval()?,
            None => SteelVal::BoolV(false),
        };
        let result = self
            .engine
            .call_function_with_args(handler.function(), vec![args, input])
            .map_err(|error| self.source_error(error, None))?;
        Ok(Json::from_steelval(&result)?.0)
    }

    pub fn take_session_values(&mut self, previous: &mut Self) {
        self.restore_plugin_data(previous);
        self.registry.borrow_mut().session_values =
            std::mem::take(&mut previous.registry.borrow_mut().session_values);
    }

    pub fn command(&mut self, name: &str, argument: &Value) -> Result<CommandOutput> {
        let (name, implementation) = {
            let registry = self.registry.borrow();
            let (name, implementation) = registry.plugins.lookup_command(name)?;
            (name.to_owned(), implementation.clone())
        };

        match implementation {
            CommandImplementation::Native => Ok(CommandOutput::Native {
                name,
                argument: argument.clone(),
            }),
            CommandImplementation::OpenOutline => {
                Ok(CommandOutput::Request(HostRequest::OpenBuffer {
                    focus: false,
                    kind: zess_plugin::OUTLINE.into(),
                    argument: argument.clone(),
                }))
            }
            CommandImplementation::Request(request) => Ok(CommandOutput::Request(request)),
            CommandImplementation::SelectedLines(_) if argument.get("selected_lines").is_none() => {
                anyhow::bail!("command {name} requires selected source lines from the terminal")
            }
            CommandImplementation::External(handler)
            | CommandImplementation::SelectedLines(handler) => {
                let argument = Json(argument.clone())
                    .into_steelval()
                    .with_context(|| format!("encode argument for script command {name}"))?;
                let value = self
                    .engine
                    .call_function_with_args(handler.function(), vec![argument])
                    .map_err(|error| self.source_error(error, None))?;
                let result = ScriptOutput::decode(&value)
                    .with_context(|| format!("decode result of script command {name}"))?;
                Ok(match result {
                    ScriptOutput::Request(request) => CommandOutput::Request(request),
                    ScriptOutput::Value(value) => CommandOutput::Value(value),
                })
            }
            CommandImplementation::BufferEvent { kind, event } => {
                Ok(CommandOutput::Request(HostRequest::BufferEvent {
                    kind,
                    event,
                    argument: argument.clone(),
                }))
            }
        }
    }

    pub fn register_native_module(&mut self, module: steel::steel_vm::builtin::BuiltInModule) {
        self.engine.register_module(module);
    }

    pub fn api<A: IntoSteelVal, R: FromSteelVal>(&mut self, name: &str, argument: A) -> Result<R> {
        let handler = self.registry.borrow().plugins.api(name)?.clone();

        let argument = argument
            .into_steelval()
            .with_context(|| format!("encode argument for script API {name}"))?;
        let result = match handler {
            ApiHandler::Script(handler) => self
                .engine
                .call_function_with_args(handler.function(), vec![argument])
                .map_err(|error| self.source_error(error, None))?,
            ApiHandler::Native(handler) => {
                let argument = Json::from_steelval(&argument)?;
                Json(handler(argument.0)?).into_steelval()?
            }
        };
        R::from_steelval(&result).with_context(|| format!("decode result of script API {name}"))
    }

    pub fn event(&mut self, name: &str, argument: &Value) -> Result<Value> {
        let handler = self
            .event_handler(name)
            .ok_or_else(|| anyhow!("unknown event: {name}"))?;

        (|| {
            let result = self.call_event(handler, argument)?;
            Json::from_steelval(&result)
                .map(|value| value.0)
                .map_err(|error| self.source_error(error, None))
        })()
        .with_context(|| format!("event {name}"))
    }

    pub fn event_effect(&mut self, name: &str, argument: &Value) -> Result<Option<HostRequest>> {
        let Some(handler) = self.event_handler(name) else {
            return Ok(None);
        };
        (|| -> Result<_> {
            let result = self.call_event(handler, argument)?;
            let result =
                ScriptOutput::decode(&result).map_err(|error| self.source_error(error, None))?;
            Ok(match result {
                ScriptOutput::Request(request) => Some(request),
                ScriptOutput::Value(_) => None,
            })
        })()
        .with_context(|| format!("event {name}"))
    }

    fn event_handler(&self, name: &str) -> Option<Handler> {
        self.registry.borrow().plugins.events.get(name).cloned()
    }

    pub fn has_event(&self, name: &str) -> bool {
        self.registry.borrow().plugins.events.contains_key(name)
    }

    pub fn editor_options(&self) -> EditorOptions {
        self.registry.borrow().plugins.editor_options
    }

    pub fn configured_theme(&self) -> Option<String> {
        self.registry.borrow().configured_theme.clone()
    }

    pub fn theme_overrides(&self) -> Ref<'_, BTreeMap<String, BTreeMap<String, TextStyle>>> {
        Ref::map(self.registry.borrow(), |registry| &registry.theme_overrides)
    }

    pub fn on_client_exit(&self) -> zess_plugin::OnClientExit {
        self.registry.borrow().plugins.on_client_exit
    }

    pub fn view_options(&self, kind: &str) -> Value {
        self.registry.borrow().plugins.view_options(kind)
    }

    pub fn requires_confirmation(&self, action: zess_plugin::ConfirmableAction) -> bool {
        self.registry.borrow().plugins.requires_confirmation(action)
    }

    pub fn view_options_with_overrides(
        &self,
        kind: &str,
        overrides: Option<&serde_json::Map<String, Value>>,
    ) -> Value {
        self.registry
            .borrow()
            .plugins
            .view_options_with_overrides(kind, overrides)
    }

    /// Validate declarations before publishing them and close the configuration
    /// phase so an event handler cannot change settings after validation.
    pub fn finish_configuration(&mut self) -> Result<()> {
        self.registry.borrow().plugins.validate_apis()?;
        self.registry.borrow().plugins.validate_cli()?;
        self.validate_bindings()?;
        self.validate_view_options()?;
        self.validate_statusline_layouts()?;
        self.registry.borrow_mut().configuration_open = false;
        Ok(())
    }

    pub fn validate_view_options(&self) -> Result<()> {
        self.registry.borrow().plugins.validate_view_options()
    }

    pub fn validate_statusline_layouts(&self) -> Result<()> {
        let registry = self.registry.borrow();
        for (kind, layout) in &registry.statusline_layouts {
            for region in [&layout.left, &layout.center, &layout.right]
                .into_iter()
                .flatten()
            {
                for component in &region.components {
                    if !registry.statusline_components.contains_key(component) {
                        anyhow::bail!("unknown statusline component {component} in layout {kind}");
                    }
                }
            }
        }
        Ok(())
    }

    pub fn validate_view_options_value(&self, kind: Option<&str>, options: &Value) -> Result<()> {
        self.registry
            .borrow()
            .plugins
            .validate_view_options_value(kind, options)
    }

    pub fn format_statusline(
        &mut self,
        name: &str,
        context: &zess_plugin::StatusContext,
    ) -> Result<zess_plugin::StatusLine> {
        let (handler, layout) = {
            let registry = self.registry.borrow();
            let formatter = registry
                .plugins
                .statuslines
                .get(name)
                .ok_or_else(|| anyhow!("unknown statusline: {name}"))?;
            let layout = if registry.builtin_statuslines.contains(name) {
                registry.statusline_layouts.get(&context.kind).cloned()
            } else {
                None
            };
            (formatter.clone(), layout)
        };
        (|| -> Result<_> {
            let argument = bridge::status::context(context)?;
            let mut call = |handler: Handler| {
                self.engine
                    .call_function_with_args(handler.function(), vec![argument.clone()])
                    .map_err(|error| self.source_error(error, None))
            };
            let mut line = if layout.as_ref().is_some_and(|layout| {
                layout.left.is_some() && layout.center.is_some() && layout.right.is_some()
            }) {
                zess_plugin::StatusLine {
                    left: Vec::new(),
                    center: Vec::new(),
                    right: Vec::new(),
                }
            } else {
                bridge::status::line(&call(handler)?)?
            };
            if let Some(layout) = layout {
                for (spans, region) in [
                    (&mut line.left, layout.left),
                    (&mut line.center, layout.center),
                    (&mut line.right, layout.right),
                ] {
                    if let Some(region) = region {
                        *spans = bridge::status::region(Some(&call(region.handler)?))?;
                    }
                }
            }
            Ok(line)
        })()
        .with_context(|| format!("statusline {name}"))
    }

    fn call_event(&mut self, handler: Handler, argument: &Value) -> Result<SteelVal> {
        let argument = Json(argument.clone()).into_steelval()?;
        self.engine
            .call_function_with_args(handler.function(), vec![argument])
            .map_err(|error| self.source_error(error, None))
    }

    fn source_error(&self, error: SteelErr, fallback: Option<&Path>) -> anyhow::Error {
        self.sources.error(&self.engine, error, fallback)
    }

    pub fn commands(&self) -> Vec<String> {
        self.with_commands(|commands| commands.iter().map(|command| command.id.clone()).collect())
    }

    pub fn with_commands<R>(&self, use_commands: impl FnOnce(&CommandCatalog) -> R) -> R {
        use_commands(self.registry.borrow().plugins.catalog())
    }

    pub fn configuration(&self) -> zess_plugin::Configuration {
        let registry = self.registry.borrow();
        let mut catalog = registry.plugins.binding_catalog();
        catalog.status = zess_plugin::StatusConfig {
            layouts: registry
                .statusline_layouts
                .iter()
                .map(|(kind, layout)| {
                    (
                        kind.clone(),
                        zess_plugin::StatusLayout {
                            left: layout.left.as_ref().map(|region| region.elements.clone()),
                            center: layout.center.as_ref().map(|region| region.elements.clone()),
                            right: layout.right.as_ref().map(|region| region.elements.clone()),
                        },
                    )
                })
                .collect(),
            mode_labels: registry.status_mode_labels.clone(),
            status_formats: registry.status_formats.clone(),
            builtin_statuslines: registry.builtin_statuslines.clone(),
            builtin_components: registry.builtin_statusline_components.clone(),
            view_options: registry.plugins.all_view_options(),
        };
        zess_plugin::Configuration {
            editor: registry.plugins.editor_options,
            on_client_exit: registry.plugins.on_client_exit,
            theme: registry.configured_theme.clone(),
            theme_overrides: registry.theme_overrides.clone(),
            bindings: catalog,
        }
    }

    pub fn binding_revision(&self) -> u64 {
        let registry = self.registry.borrow();
        registry.plugins.binding_revision() + registry.status_revision
    }

    pub fn with_keymap<R>(&self, use_keymap: impl FnOnce(&Keymap) -> R) -> R {
        use_keymap(&self.registry.borrow().plugins.keymap)
    }

    pub fn buffer_kinds(&self) -> Vec<String> {
        let registry = self.registry.borrow();
        registry
            .plugins
            .buffer_kinds()
            .map(|kind| {
                registry
                    .plugins
                    .identities()
                    .buffer_kind_name(kind)
                    .to_string()
            })
            .collect()
    }

    pub fn has_buffer_kind(&self, kind: &str) -> bool {
        self.registry
            .borrow()
            .plugins
            .buffer_backend(kind)
            .is_some()
    }

    /// Heavy context fields requested by a buffer kind for the given event.
    pub fn context_fields(&self, kind: &str, event: &str) -> Vec<String> {
        self.registry.borrow().plugins.context_fields(kind, event)
    }

    pub fn identities(&self) -> IdentityRegistry {
        self.registry.borrow().plugins.identities().clone()
    }

    pub fn resolve_keys_ids(
        &self,
        scopes: &[KeyScopeId],
        mode: ModeId,
        keys: &[String],
    ) -> KeyResolution {
        self.with_keymap(|keymap| keymap.resolve_ids(scopes, mode, keys).map(str::to_owned))
    }

    pub fn resolve_keys(&self, scopes: &[&str], mode: &str, keys: &[String]) -> KeyResolution {
        self.with_keymap(|keymap| keymap.resolve(scopes, mode, keys).map(str::to_owned))
    }

    pub fn advance_key(
        &self,
        state: &mut KeyState,
        scopes: &[&str],
        mode: &str,
        key: &str,
    ) -> KeyResolution {
        self.with_keymap(|keymap| keymap.advance(state, scopes, mode, key).map(str::to_owned))
    }

    pub fn validate_bindings(&self) -> Result<()> {
        self.registry.borrow().plugins.validate_bindings()
    }

    pub fn validate_bindings_for(&self, scopes: &[&str], mode: &str) -> Result<()> {
        self.registry
            .borrow()
            .plugins
            .validate_bindings_for(scopes, mode)
    }

    pub fn modes(&self) -> Vec<ModeRegistration> {
        self.registry.borrow().plugins.modes().to_owned()
    }

    pub fn supports_item_filter(&self, kind: &str) -> bool {
        let registry = self.registry.borrow();
        registry
            .plugins
            .identities()
            .buffer_kind(kind)
            .is_some_and(|kind| registry.plugins.supports_item_filter(kind))
    }
}

impl Drop for ScriptRuntime {
    fn drop(&mut self) {
        registration::remove(self.id);
    }
}

const HELPERS: &str = r#"
(define (obj . entries) (apply hash entries))
(define (array . entries) (list->vector entries))
(struct selected-lines (handler))
(define (%register-script-command register owner name scope description-or-handler handlers)
  (let ((description (if (null? handlers) "" description-or-handler))
        (implementation (if (null? handlers) description-or-handler (car handlers))))
    (if (selected-lines? implementation)
        (register owner name scope description (selected-lines-handler implementation) #t)
        (register owner name scope description implementation #f))))
(define (register-command owner-or-name . args)
  (if (%plugin? owner-or-name)
      (%register-script-command %register-command owner-or-name (car args) (cadr args) (caddr args) (cdddr args))
      (%register-script-command %register-command #f owner-or-name (car args) (cadr args) (cddr args))))
(define (register-action name scope description-or-handler . handlers)
  (%register-script-command %register-action #f name scope description-or-handler handlers))
(define (register-buffer owner-or-kind . args)
  (if (%plugin? owner-or-kind)
      (%register-buffer owner-or-kind (car args) (cadr args))
      (%register-buffer #f owner-or-kind (car args))))
(define (register-buffer-command owner-or-name . args)
  (if (%plugin? owner-or-name)
      (apply %register-buffer-command owner-or-name args)
      (apply %register-buffer-command #f owner-or-name args)))
(define (register-context kind field . events)
  (%register-context kind field (if (null? events) (array) (car events))))
(define (get object key . fallback)
  (if (and (hash? object) (hash-contains? object key))
      (hash-ref object key)
      (if (null? fallback) null (car fallback))))
(define (request-open-draft plugin key initial-text on-save . context)
  (apply %request-open-draft plugin key initial-text on-save (if (null? context) (list null) context)))
(define (register-plugin namespace initialize)
  (initialize (%register-plugin namespace))
  null)
(define (register-api owner-or-name . args)
  (if (%plugin? owner-or-name)
      (%register-api owner-or-name (car args) (cadr args))
      (%register-api #f owner-or-name (car args))))
(define (api-call name argument)
  (let ((handler (%api-handler name)))
    (if handler (handler argument) (native-api-call name argument))))
(define (event-emit name argument)
  ((%event-handler name) argument))
(define (%dispatch-publications)
  (let loop ((delivery (%next-delivery)))
    (when delivery
      (with-handler (lambda (err) (%subscriber-failed (car delivery) (error-object-message err)))
        ((cadr delivery) (caddr delivery)))
      (loop (%next-delivery)))))
(define (publish plugin member payload)
  (when (%publish plugin member payload) (%dispatch-publications)))
(define (plugin-transaction plugin . arguments)
  (let* ((simple (null? (cdr arguments)))
         (update (if simple (car arguments) (caddr arguments)))
         (batch (if simple '() (list (car arguments) (cadr arguments))))
         (tx (%begin-transaction plugin batch)))
    (if (pair? tx)
        (car tx)
        (let ((committed
                (with-handler (lambda (err) (%rollback-transaction tx) (raise-error err))
                  (let ((result (update tx)))
                    (list result (%commit-transaction tx result))))))
          (when (cadr committed) (%dispatch-publications))
          (car committed)))))
"#;

impl PluginRegistrar for ScriptRuntime {
    fn register_plugin(&mut self, namespace: &str) -> Result<Plugin> {
        self.registry
            .borrow_mut()
            .plugins
            .register_plugin(namespace)
    }

    fn register_api(
        &mut self,
        plugin: &Plugin,
        member: &str,
        handler: zess_plugin::NativeApiHandler,
    ) -> Result<()> {
        self.registry
            .borrow_mut()
            .plugins
            .register_api(plugin, member, handler)
    }

    fn register_native_api(&mut self, name: &str, handler: zess_plugin::NativeApiHandler) {
        self.registry
            .borrow_mut()
            .plugins
            .register_native_api(name, handler);
    }

    fn register_cli(&mut self, namespace: &str, handler: CliHandler) {
        self.registry
            .borrow_mut()
            .plugins
            .register_cli(namespace, handler);
    }

    fn view_defaults(&mut self, kind: &str, options: serde_json::Map<String, Value>) {
        self.registry
            .borrow_mut()
            .plugins
            .view_defaults(kind, options);
    }

    fn scope(&mut self, id: &str, label: &str) {
        self.registry.borrow_mut().plugins.scope(id, label);
    }

    fn buffer(&mut self, kind: &str, backend: BufferPluginHandle) {
        self.registry.borrow_mut().plugins.buffer(kind, backend);
    }

    fn register_action(
        &mut self,
        id: &str,
        description: &str,
        scope: zess_plugin::CommandScope,
        request: HostRequest,
    ) {
        PluginRegistrar::register_action(
            &mut self.registry.borrow_mut().plugins,
            id,
            description,
            scope,
            request,
        );
    }

    fn register_command(&mut self, id: &str, name: &str) {
        self.register_command_line(id, name);
    }

    fn register_confirmation(&mut self, action: zess_plugin::ConfirmableAction) {
        self.registry
            .borrow_mut()
            .plugins
            .register_confirmation(action);
    }

    fn command_alias(&mut self, alias: &str, name: &str) {
        self.register_command_alias(alias, name);
    }

    fn scoped_buffer_command(
        &mut self,
        name: &str,
        description: &str,
        scope: zess_plugin::CommandScope,
        kind: &str,
        event: &str,
    ) {
        self.registry.borrow_mut().plugins.scoped_buffer_command(
            name,
            description,
            scope,
            kind,
            event,
        );
    }

    fn bind_sequence(&mut self, scope: &str, mode: &str, sequence: KeySequence, command: &str) {
        self.registry
            .borrow_mut()
            .plugins
            .bind_sequence(scope, mode, sequence, command);
    }

    fn mode(&mut self, kind: &str, name: &str) {
        self.registry.borrow_mut().plugins.mode(kind, name);
    }

    fn mode_id(&mut self, kind: &str, mode: ModeId) {
        self.registry.borrow_mut().plugins.mode_id(kind, mode);
    }
}
