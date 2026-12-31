use std::{
    rc::Weak,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use steel::steel_vm::register_fn::RegisterFn;
use zess_ui::StyleColor;

use super::*;

thread_local! {
    // Steel's native function captures require Send + Sync even in its
    // single-threaded engine. IDs keep the host and Scheme closures on the
    // engine's thread without weakening those bounds or extending lifetimes.
    static REGISTRIES: RefCell<BTreeMap<usize, Weak<RefCell<ScriptRegistry>>>> = const { RefCell::new(BTreeMap::new()) };
}

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

pub(super) fn name_string(value: SteelVal) -> steel::rvals::Result<String> {
    match value {
        SteelVal::StringV(name) | SteelVal::SymbolV(name) => Ok(name.to_string()),
        _ => Err(SteelErr::new(
            ErrorKind::TypeMismatch,
            "expected string or symbol name".into(),
        )),
    }
}

fn command_scope(value: SteelVal) -> steel::rvals::Result<zess_plugin::CommandScope> {
    use zess_plugin::CommandScope;
    match value {
        SteelVal::SymbolV(name) if name.as_str() == "workspace" => Ok(CommandScope::Workspace),
        value @ SteelVal::ListV(_) => {
            let scopes = Vec::<SteelVal>::from_steelval(&value)?
                .into_iter()
                .map(name_string)
                .collect::<steel::rvals::Result<Vec<_>>>()?;
            if scopes.is_empty() || scopes.iter().any(String::is_empty) {
                return Err(SteelErr::new(
                    ErrorKind::TypeMismatch,
                    "expected a non-empty list of focus scopes".into(),
                ));
            }
            Ok(CommandScope::Focused {
                scopes,
                surface: Some(zess_plugin::CommandSurface::Workspace),
            })
        }
        _ => Err(SteelErr::new(
            ErrorKind::TypeMismatch,
            "expected 'workspace or a list of focus scopes".into(),
        )),
    }
}

enum HandlerKind {
    Event,
    Statusline { builtin: bool },
    StatuslineComponent { builtin: bool },
}

pub(super) fn register(engine: &mut Engine, registry: &Rc<RefCell<ScriptRegistry>>) -> usize {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

    REGISTRIES.with_borrow_mut(|registries| registries.insert(id, Rc::downgrade(registry)));

    plugins::register(engine, id);
    draft::register(engine, id);
    editor::register(engine, id);
    page::register(engine, id);
    register_handlers(engine, id);
    register_cli(engine, id);
    register_statusline(engine, id);
    register_editor_options(engine, id);
    register_theme_colors(engine, id);
    register_session_options(engine, id);
    register_view_options(engine, id);
    register_action_options(engine, id);
    register_commands(engine, id);
    register_keymap(engine, id);
    register_host_bindings(engine, id);
    id
}

fn register_handlers(engine: &mut Engine, id: usize) {
    for (function, kind) in [
        ("register-event", HandlerKind::Event),
        (
            "register-statusline",
            HandlerKind::Statusline { builtin: false },
        ),
        (
            "%register-builtin-statusline",
            HandlerKind::Statusline { builtin: true },
        ),
        (
            "%register-statusline-component",
            HandlerKind::StatuslineComponent { builtin: false },
        ),
        (
            "%register-builtin-statusline-component",
            HandlerKind::StatuslineComponent { builtin: true },
        ),
    ] {
        engine.register_fn(
            function,
            move |name: SteelVal, handler: SteelVal| -> steel::rvals::Result<()> {
                let name = name_string(name)?;

                let registry = registry_for(id)?;
                let mut registry = registry.borrow_mut();
                registry.runtime.require_outside_transaction()?;
                let handler = Handler::new(handler)?;
                match kind {
                    HandlerKind::Event => {
                        if name.contains('@') {
                            return Err(SteelErr::new(
                                ErrorKind::Generic,
                                "use subscribe-event for plugin events".into(),
                            ));
                        }
                        registry.plugins.register_event(name, handler);
                    }
                    HandlerKind::Statusline { builtin } => {
                        if builtin {
                            registry.builtin_statuslines.insert(name.clone());
                        } else {
                            registry.builtin_statuslines.remove(&name);
                        }
                        registry.plugins.statuslines.insert(name, handler);
                        registry.status_revision += 1;
                    }
                    HandlerKind::StatuslineComponent { builtin } => {
                        if registry.statusline_components.contains_key(&name) {
                            return Err(SteelErr::new(
                                ErrorKind::Generic,
                                format!("statusline component already registered: {name}"),
                            ));
                        }
                        if builtin {
                            registry.builtin_statusline_components.insert(name.clone());
                        }
                        registry.statusline_components.insert(name, handler);
                        registry.status_revision += 1;
                    }
                }

                Ok(())
            },
        );
    }

    engine.register_fn(
        "%register-builtin-outline",
        move |function: SteelVal| -> steel::rvals::Result<()> {
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            registry.runtime.require_outside_transaction()?;
            registry
                .plugins
                .register_builtin_outline(Handler::new(function)?);
            Ok(())
        },
    );
}

fn register_cli(engine: &mut Engine, id: usize) {
    for (function, extend) in [("register-cli", false), ("extend-cli", true)] {
        engine.register_fn(
            function,
            move |namespace: String, handler: SteelVal| -> steel::rvals::Result<()> {
                let registry = configuration_registry(id)?;
                let mut registry = registry.borrow_mut();
                let native = registry.plugins.cli_handler(&namespace).is_ok();
                if registry.cli.contains_key(&namespace) || (native && !extend) {
                    return Err(SteelErr::new(
                        ErrorKind::Generic,
                        format!("duplicate plugin CLI namespace: {namespace}"),
                    ));
                }
                if extend && !native {
                    return Err(SteelErr::new(
                        ErrorKind::Generic,
                        format!("unknown native CLI namespace: {namespace}"),
                    ));
                }
                registry.cli.insert(namespace, Handler::new(handler)?);
                Ok(())
            },
        );
    }

    engine.register_fn(
        "call-native-cli",
        move |namespace: String,
              args: Vec<String>,
              input: SteelVal|
              -> steel::rvals::Result<Json> {
            let registry = active_registry(id)?;
            let handler = registry
                .borrow()
                .plugins
                .cli_handler(&namespace)
                .map_err(script_error)?;
            let input = match input {
                SteelVal::BoolV(false) => None,
                value => Some(String::from_steelval(&value)?),
            };
            handler(&args, input.as_deref())
                .map(Json)
                .map_err(script_error)
        },
    );
    engine.register_fn(
        "native-api-call",
        move |name: SteelVal, argument: Json| -> steel::rvals::Result<Json> {
            let name = name_string(name)?;
            let registry = active_registry(id)?;
            let ApiHandler::Native(handler) = registry
                .borrow()
                .plugins
                .api(&name)
                .map_err(script_error)?
                .clone()
            else {
                return Err(SteelErr::new(
                    ErrorKind::Generic,
                    format!("expected a native API: {name}"),
                ));
            };
            handler(argument.0).map(Json).map_err(script_error)
        },
    );
    engine.register_fn(
        "parse-json",
        |input: String| -> steel::rvals::Result<Json> {
            serde_json::from_str(&input)
                .map(Json)
                .map_err(|error| SteelErr::new(ErrorKind::ConversionError, error.to_string()))
        },
    );
    engine.register_fn(
        "session-get",
        move |key: String, fallback: SteelVal| -> steel::rvals::Result<SteelVal> {
            let registry = active_registry(id)?;
            let registry = registry.borrow();
            match registry.session_values.get(&key) {
                Some(value) => Json(value.clone()).into_steelval(),
                None => Ok(fallback),
            }
        },
    );
    engine.register_fn(
        "session-set!",
        move |key: String, value: Json| -> steel::rvals::Result<()> {
            active_registry(id)?
                .borrow_mut()
                .session_values
                .insert(key, value.0);
            Ok(())
        },
    );
}

pub(super) fn script_error(error: anyhow::Error) -> SteelErr {
    SteelErr::new(ErrorKind::Generic, format!("{error:#}"))
}

fn register_statusline(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "%make-statusline-region",
        |function: SteelVal,
         components: Vec<String>,
         elements: Vec<SteelVal>|
         -> steel::rvals::Result<StatuslineRegion> {
            Ok(StatuslineRegion {
                handler: Handler::new(function)?,
                components,
                elements: elements
                    .into_iter()
                    .map(status_element)
                    .collect::<steel::rvals::Result<_>>()?,
            })
        },
    );
    for (function, mode_labels) in [
        ("%set-status-mode-labels", true),
        ("%set-status-formats", false),
    ] {
        engine.register_fn(function, move |values: Json| -> steel::rvals::Result<()> {
            let values = serde_json::from_value(values.0)
                .map_err(|error| SteelErr::new(ErrorKind::TypeMismatch, error.to_string()))?;
            let registry = configuration_registry(id)?;
            let mut registry = registry.borrow_mut();
            if mode_labels {
                registry.status_mode_labels = values;
            } else {
                registry.status_formats = values;
            }
            registry.status_revision += 1;
            Ok(())
        });
    }
    engine.register_fn(
        "%register-statusline-layout",
        move |kind: SteelVal,
              left: Option<StatuslineRegion>,
              center: Option<StatuslineRegion>,
              right: Option<StatuslineRegion>|
              -> steel::rvals::Result<()> {
            let kind = name_string(kind)?;
            let registry = configuration_registry(id)?;
            let mut registry = registry.borrow_mut();
            let layout = registry.statusline_layouts.entry(kind).or_default();
            if let Some(left) = left {
                layout.left = Some(left);
            }
            if let Some(center) = center {
                layout.center = Some(center);
            }
            if let Some(right) = right {
                layout.right = Some(right);
            }
            registry.status_revision += 1;
            Ok(())
        },
    );
    engine.register_fn(
        "%statusline-component",
        move |name: String| -> steel::rvals::Result<SteelVal> {
            registry_for(id)?
                .borrow()
                .statusline_components
                .get(&name)
                .map(Handler::function)
                .ok_or_else(|| {
                    SteelErr::new(
                        ErrorKind::Generic,
                        format!("unknown statusline component: {name}"),
                    )
                })
        },
    );
}

fn register_editor_options(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "%configure-editor",
        move |fields: Vec<(String, SteelVal)>| -> steel::rvals::Result<()> {
            let registry = configuration_registry(id)?;
            let mut registry = registry.borrow_mut();
            let mut configured = registry.plugins.editor_options;
            let mut theme = None;
            for (name, value) in fields {
                match name.as_str() {
                    "theme" => theme = Some(name_string(value)?),
                    "directory-page" => {
                        configured.directory_page = match value.as_string().map(|page| page.as_str()) {
                            Some("files") => zess_plugin::DirectoryPage::Files,
                            Some("git") => zess_plugin::DirectoryPage::Git,
                            _ => return Err(SteelErr::new(
                                ErrorKind::TypeMismatch,
                                "directory-page must be \"files\" or \"git\"".into(),
                            )),
                        };
                    }
                    "mouse" => {
                        configured.mouse = bool::from_steelval(&value).map_err(|_| {
                            SteelErr::new(ErrorKind::TypeMismatch, "mouse must be a boolean".into())
                        })?;
                    }
                    "review-notifications" => {
                        configured.review_notifications = bool::from_steelval(&value).map_err(|_| {
                            SteelErr::new(ErrorKind::TypeMismatch, "review-notifications must be a boolean".into())
                        })?;
                    }
                    "scroll-lines" => {
                        configured.scroll_lines = unsigned_integer(&value)
                            .and_then(|value| usize::try_from(value).ok())
                            .filter(|value| *value > 0 && isize::try_from(*value).is_ok())
                            .ok_or_else(|| SteelErr::new(
                                ErrorKind::TypeMismatch,
                                "scroll-lines must be a positive integer no greater than isize::MAX".into(),
                            ))?;
                    }
                    "preview-debounce-ms" => {
                        let milliseconds = unsigned_integer(&value).ok_or_else(|| {
                            SteelErr::new(
                                ErrorKind::TypeMismatch,
                                "preview-debounce-ms must be a non-negative integer".into(),
                            )
                        })?;
                        let duration = Duration::from_millis(milliseconds);
                        if Instant::now().checked_add(duration).is_none() {
                            return Err(SteelErr::new(
                                ErrorKind::TypeMismatch,
                                "preview-debounce-ms exceeds the supported time range".into(),
                            ));
                        }
                        configured.preview_debounce = duration;
                    }
                    _ => return Err(SteelErr::new(
                        ErrorKind::TypeMismatch,
                        format!("unknown editor option {name}"),
                    )),
                }
            }
            registry.plugins.editor_options = configured;
            if let Some(theme) = theme {
                registry.configured_theme = Some(theme);
            }
            Ok(())
        },
    );
}

fn register_theme_colors(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "%configure-theme",
        move |theme: String, scope: String, fields: Vec<(String, SteelVal)>| -> steel::rvals::Result<()> {
            let mut style = TextStyle::default();
            for (channel, color) in &fields {
                let color = if let SteelVal::StringV(hex) = color {
                    hex.strip_prefix('#')
                        .filter(|hex| hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
                        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                        .map(|hex| {
                            let [_, red, green, blue] = hex.to_be_bytes();
                            StyleColor::Rgb { red, green, blue }
                        })
                } else {
                    unsigned_integer(color)
                        .and_then(|value| u8::try_from(value).ok())
                        .map(StyleColor::Indexed)
                };
                let color = color.ok_or_else(|| {
                    SteelErr::new(
                        ErrorKind::TypeMismatch,
                        format!("{scope} {channel} requires a #RRGGBB color or a terminal index (0 to 255)"),
                    )
                })?;
                match channel.as_str() {
                    "fg" => style.foreground = Some(color),
                    "bg" => style.background = Some(color),
                    _ => {
                        return Err(SteelErr::new(
                            ErrorKind::TypeMismatch,
                            format!("unknown theme color channel {channel:?}; use fg or bg"),
                        ));
                    }
                }
            }

            let registry = configuration_registry(id)?;
            let mut registry = registry.borrow_mut();
            let configured = registry.theme_overrides.entry(theme).or_default();
            let previous = configured.entry(scope).or_default();
            *previous = std::mem::take(previous).patch(&style);
            Ok(())
        },
    );
}

fn register_session_options(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "%configure-session",
        move |fields: Vec<(String, SteelVal)>| -> steel::rvals::Result<()> {
            let registry = configuration_registry(id)?;
            let mut registry = registry.borrow_mut();
            let mut on_client_exit = registry.plugins.on_client_exit;
            for (name, value) in fields {
                match name.as_str() {
                    "on-client-exit" => {
                        on_client_exit = match name_string(value)?.as_str() {
                            "keep" => zess_plugin::OnClientExit::Keep,
                            "stop-if-unused" => zess_plugin::OnClientExit::StopIfUnused,
                            _ => {
                                return Err(SteelErr::new(
                                    ErrorKind::TypeMismatch,
                                    "on-client-exit must be keep or stop-if-unused".into(),
                                ));
                            }
                        }
                    }
                    _ => {
                        return Err(SteelErr::new(
                            ErrorKind::TypeMismatch,
                            format!("unknown session option {name}"),
                        ));
                    }
                }
            }
            registry.plugins.on_client_exit = on_client_exit;
            Ok(())
        },
    );
}

fn register_view_options(engine: &mut Engine, id: usize) {
    engine.register_fn("%option-record", |fields: Vec<(String, Json)>| {
        let mut options = serde_json::Map::new();
        zess_plugin::merge_options(&mut options, fields.into_iter().map(|(k, v)| (k, v.0)));
        Json(Value::Object(options))
    });
    engine.register_fn(
        "%configure-view-options",
        move |kind: String, fields: Vec<(String, Json)>| -> steel::rvals::Result<()> {
            let registry = configuration_registry(id)?;
            let mut registry = registry.borrow_mut();
            registry
                .plugins
                .update_view_options(&kind, fields.into_iter().map(|(k, v)| (k, v.0)));
            registry.status_revision += 1;
            Ok(())
        },
    );
}

fn register_action_options(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "%configure-action",
        move |action: String, fields: Vec<(String, SteelVal)>| -> steel::rvals::Result<()> {
            let registry = configuration_registry(id)?;
            let mut registry = registry.borrow_mut();
            for (name, value) in fields {
                if name != "confirm" {
                    return Err(SteelErr::new(
                        ErrorKind::TypeMismatch,
                        format!("unknown action option {name} for {action}"),
                    ));
                }
                let SteelVal::BoolV(confirm) = value else {
                    return Err(SteelErr::new(
                        ErrorKind::TypeMismatch,
                        format!("action {action} confirm must be a boolean"),
                    ));
                };
                registry
                    .plugins
                    .set_action_confirmation(&action, confirm)
                    .map_err(|error| SteelErr::new(ErrorKind::Generic, error.to_string()))?;
            }
            Ok(())
        },
    );
}

fn register_commands(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "%configure-aliases",
        move |aliases: Vec<(String, String)>| -> steel::rvals::Result<()> {
            let registry = configuration_registry(id)?;
            let mut registry = registry.borrow_mut();
            for (alias, name) in aliases {
                registry.plugins.register_command_alias(&alias, &name);
            }
            Ok(())
        },
    );

    for (registration, command_line) in [("%register-command", true), ("%register-action", false)] {
        engine.register_fn(
            registration,
            move |owner: SteelVal,
                  name: SteelVal,
                  scope: SteelVal,
                  description: String,
                  handler: SteelVal,
                  selected_lines: bool|
                  -> steel::rvals::Result<()> {
                let scope = command_scope(scope)?;
                let implementation = if handler.is_function() {
                    let handler = Handler::new(handler)?;
                    if selected_lines {
                        CommandImplementation::SelectedLines(handler)
                    } else {
                        CommandImplementation::External(handler)
                    }
                } else if !selected_lines
                    && let Ok(request) = bridge::Request::from_steelval(&handler)
                {
                    CommandImplementation::Request(request.0)
                } else {
                    return Err(SteelErr::new(
                        ErrorKind::TypeMismatch,
                        "expected a command handler, a host request, or a selected-lines handler"
                            .into(),
                    ));
                };

                let registry = registry_for(id)?;
                let mut registry = registry.borrow_mut();
                let name = plugins::command_name(&registry, &owner, name)?;
                if command_line {
                    registry
                        .plugins
                        .register_command(&name, &description, scope, implementation);
                } else {
                    registry
                        .plugins
                        .register_action(&name, &description, scope, implementation);
                }
                Ok(())
            },
        );
    }

    engine.register_fn(
        "%register-buffer-command",
        move |owner: SteelVal,
              name: SteelVal,
              description: String,
              kind: SteelVal,
              event: SteelVal|
              -> steel::rvals::Result<()> {
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            let name = plugins::command_name(&registry, &owner, name)?;
            registry.plugins.buffer_command(
                &name,
                &description,
                &name_string(kind)?,
                &name_string(event)?,
            );

            Ok(())
        },
    );
}

type BindingDeclaration = ((SteelVal, SteelVal), Vec<(String, bool)>);

fn register_keymap(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "%configure-which-key",
        move |fields: Vec<(String, bool)>| -> steel::rvals::Result<()> {
            let registry = configuration_registry(id)?;
            let mut registry = registry.borrow_mut();
            let mut options = registry.plugins.which_key;
            for (name, value) in fields {
                match name.as_str() {
                    "enabled" => options.enabled = value,
                    "expand-groups" => options.expand_groups = value,
                    _ => {
                        return Err(SteelErr::new(
                            ErrorKind::TypeMismatch,
                            format!("unknown which-key option {name}"),
                        ));
                    }
                }
            }
            registry.plugins.which_key = options;
            registry.status_revision += 1;
            Ok(())
        },
    );

    engine.register_fn(
        "%register-key-scope",
        move |scope: SteelVal, label: String| -> steel::rvals::Result<()> {
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            registry.runtime.require_outside_transaction()?;
            registry
                .plugins
                .keymap
                .register_scope(&name_string(scope)?, &label);
            Ok(())
        },
    );

    engine.register_fn(
        "%configure-keys",
        move |scope: String,
              mode: String,
              entries: Vec<BindingDeclaration>|
              -> steel::rvals::Result<()> {
            let bindings = entries
                .into_iter()
                .map(|((keys, command), options)| {
                    let keys = options.into_iter().try_fold(
                        key_sequence(keys)?,
                        |sequence, (name, value)| match name.as_str() {
                            "hide-in-which-key" => Ok(sequence.hide_in_which_key(value)),
                            _ => Err(SteelErr::new(
                                ErrorKind::TypeMismatch,
                                format!("unknown binding option {name}"),
                            )),
                        },
                    )?;
                    let (command, argument) = match command {
                        SteelVal::BoolV(false) => (None, None),
                        SteelVal::ListV(values) => {
                            let mut values = values.iter();
                            let (Some(name), Some(argument), None) =
                                (values.next(), values.next(), values.next())
                            else {
                                return Err(SteelErr::new(
                                    ErrorKind::TypeMismatch,
                                    "expected a command name and one argument".into(),
                                ));
                            };
                            (
                                Some(name_string(name.clone())?),
                                Some(name_string(argument.clone())?),
                            )
                        }
                        name => (Some(name_string(name)?), None),
                    };
                    Ok((keys, command, argument))
                })
                .collect::<steel::rvals::Result<Vec<_>>>()?;
            let registry = configuration_registry(id)?;
            let mut registry = registry.borrow_mut();
            for (keys, command, argument) in bindings {
                registry
                    .plugins
                    .keymap
                    .map_sequence(&scope, &mode, keys, command, argument);
            }
            Ok(())
        },
    );

    engine.register_fn(
        "register-mode",
        move |kind: SteelVal, name: SteelVal| -> steel::rvals::Result<()> {
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            registry.runtime.require_outside_transaction()?;
            registry
                .plugins
                .mode(&name_string(kind)?, &name_string(name)?);

            Ok(())
        },
    );
}

fn register_host_bindings(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "%register-context",
        move |kind: SteelVal, field: SteelVal, events: Vec<String>| -> steel::rvals::Result<()> {
            let kind = name_string(kind)?;
            let field = name_string(field)?;
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            registry.runtime.require_outside_transaction()?;
            registry.plugins.register_context(&kind, &field, events);

            Ok(())
        },
    );

    engine.register_fn(
        "host-call",
        move |operation: SteelVal, argument: SteelVal| -> steel::rvals::Result<SteelVal> {
            let operation = name_string(operation)?;
            let argument = Json::from_steelval(&argument)?.0;
            let registry = registry_for(id)?;
            let registry = registry.borrow();

            registry.runtime.require_outside_transaction()?;
            Json((registry.host)(operation, argument)).into_steelval()
        },
    );
}

pub(super) fn remove(id: usize) {
    REGISTRIES.with_borrow_mut(|registries| registries.remove(&id));
}

pub(super) fn registry_for(id: usize) -> steel::rvals::Result<Rc<RefCell<ScriptRegistry>>> {
    REGISTRIES
        .with_borrow(|registries| registries.get(&id).and_then(Weak::upgrade))
        .ok_or_else(|| {
            SteelErr::new(
                ErrorKind::Generic,
                "script runtime is no longer available".into(),
            )
        })
}

// A candidate configuration shares native plugins with the active session,
// but it can still fail validation and be discarded.
pub(super) fn active_registry(id: usize) -> steel::rvals::Result<Rc<RefCell<ScriptRegistry>>> {
    let registry = registry_for(id)?;
    registry.borrow().runtime.require_outside_transaction()?;
    if registry.borrow().configuration_open {
        return Err(SteelErr::new(
            ErrorKind::Generic,
            "session operations are unavailable while loading configuration".into(),
        ));
    }
    Ok(registry)
}

pub(super) fn configuration_registry(
    id: usize,
) -> steel::rvals::Result<Rc<RefCell<ScriptRegistry>>> {
    let registry = registry_for(id)?;
    registry.borrow().runtime.require_outside_transaction()?;
    if !registry.borrow().configuration_open {
        return Err(SteelErr::new(
            ErrorKind::Generic,
            "configure is only available while loading configuration".into(),
        ));
    }
    Ok(registry)
}

fn status_element(value: SteelVal) -> steel::rvals::Result<zess_plugin::StatusElement> {
    use zess_plugin::StatusElement;
    match value {
        SteelVal::StringV(text) => Ok(StatusElement::Literal(text.to_string())),
        SteelVal::SymbolV(name) => Ok(StatusElement::Component(name.to_string())),
        value @ SteelVal::ListV(_) => {
            let mut values = Vec::<SteelVal>::from_steelval(&value)?.into_iter();
            let name = values.next().ok_or_else(|| {
                SteelErr::new(ErrorKind::TypeMismatch, "empty statusline element".into())
            })?;
            if name_string(name)? != "join" {
                return Err(SteelErr::new(
                    ErrorKind::TypeMismatch,
                    "invalid statusline element".into(),
                ));
            }
            let separator = values.next().ok_or_else(|| {
                SteelErr::new(
                    ErrorKind::TypeMismatch,
                    "missing statusline separator".into(),
                )
            })?;
            let separator = String::from_steelval(&separator)?;
            Ok(StatusElement::Join {
                separator,
                elements: values
                    .map(status_element)
                    .collect::<steel::rvals::Result<_>>()?,
            })
        }
        _ => Err(SteelErr::new(
            ErrorKind::TypeMismatch,
            "invalid statusline element".into(),
        )),
    }
}

fn key_sequence(value: SteelVal) -> steel::rvals::Result<KeySequence> {
    let positions = match value {
        value @ (SteelVal::ListV(_) | SteelVal::VectorV(_)) => {
            Vec::<SteelVal>::from_steelval(&value)?
        }
        key => vec![key],
    };
    let choices = positions
        .into_iter()
        .map(|position| match position {
            value @ (SteelVal::ListV(_) | SteelVal::VectorV(_)) => {
                Vec::<SteelVal>::from_steelval(&value)?
                    .into_iter()
                    .map(name_string)
                    .collect()
            }
            key => Ok(vec![name_string(key)?]),
        })
        .collect::<steel::rvals::Result<Vec<_>>>()?;
    KeySequence::from_choices(&choices)
        .map_err(|error| SteelErr::new(ErrorKind::Generic, error.to_string()))
}

fn unsigned_integer(value: &SteelVal) -> Option<u64> {
    match value {
        SteelVal::IntV(value) => u64::try_from(*value).ok(),
        SteelVal::BigNum(value) => u64::try_from(value.as_ref()).ok(),
        _ => None,
    }
}
