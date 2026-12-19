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

fn name_string(value: SteelVal) -> steel::rvals::Result<String> {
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
    Buffer,
    Api,
    Event,
    Statusline { builtin: bool },
    StatuslineComponent { builtin: bool },
}

pub(super) fn register(engine: &mut Engine, registry: &Rc<RefCell<ScriptRegistry>>) -> usize {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

    REGISTRIES.with_borrow_mut(|registries| registries.insert(id, Rc::downgrade(registry)));

    register_handlers(engine, id);
    register_statusline(engine, id);
    register_editor_options(engine, id);
    register_theme_colors(engine, id);
    register_session_options(engine, id);
    register_view_options(engine, id);
    register_commands(engine, id);
    register_keymap(engine, id);
    register_host_bindings(engine, id);
    id
}

fn register_handlers(engine: &mut Engine, id: usize) {
    for (function, kind) in [
        ("register-buffer", HandlerKind::Buffer),
        ("%register-api", HandlerKind::Api),
        ("%register-event", HandlerKind::Event),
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

                if !handler.is_function() {
                    return Err(SteelErr::new(
                        ErrorKind::TypeMismatch,
                        "registration requires a function".into(),
                    ));
                }

                let registry = registry_for(id)?;
                let mut registry = registry.borrow_mut();
                let handler = Handler { function: handler };
                match kind {
                    HandlerKind::Buffer => {
                        registry
                            .plugins
                            .register_buffer(&name, BufferBackend::External(handler));
                    }
                    HandlerKind::Api => {
                        registry.plugins.apis.insert(name, handler);
                    }
                    HandlerKind::Event => {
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
            if !function.is_function() {
                return Err(SteelErr::new(
                    ErrorKind::TypeMismatch,
                    "registration requires a function".into(),
                ));
            }
            registry_for(id)?
                .borrow_mut()
                .plugins
                .register_builtin_outline(Handler { function });
            Ok(())
        },
    );
}

fn register_statusline(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "%make-statusline-region",
        |function: SteelVal,
         components: Vec<String>,
         elements: Vec<SteelVal>|
         -> steel::rvals::Result<StatuslineRegion> {
            if !function.is_function() {
                return Err(SteelErr::new(
                    ErrorKind::TypeMismatch,
                    "statusline region requires a function".into(),
                ));
            }
            Ok(StatuslineRegion {
                handler: Handler { function },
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
            let registry = registry_for(id)?;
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
            let registry = registry_for(id)?;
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
                .map(|handler| handler.function.clone())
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
            "set-editor-options!",
            move |options: SteelVal| -> steel::rvals::Result<()> {
                let SteelVal::HashMapV(options) = options else {
                    return Err(SteelErr::new(ErrorKind::TypeMismatch, "editor options must be an object".into()));
                };
                let registry = registry_for(id)?;
                let mut registry = registry.borrow_mut();
                let mut configured = registry.plugins.editor_options;
                for (name, value) in options.iter() {
                    let name = name_string(name.clone())?;
                    match name.as_str() {
                        "mouse" => configured.mouse = bool::from_steelval(value).map_err(|_| SteelErr::new(ErrorKind::TypeMismatch, "mouse must be a boolean".into()))?,
                        "scroll-lines" => configured.scroll_lines = unsigned_integer(value).and_then(|value| usize::try_from(value).ok()).filter(|value| *value > 0 && isize::try_from(*value).is_ok()).ok_or_else(|| SteelErr::new(ErrorKind::TypeMismatch, "scroll-lines must be a positive integer no greater than isize::MAX".into()))?,
                        "preview-debounce-ms" => {
                            let milliseconds = unsigned_integer(value).ok_or_else(|| {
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
                        _ => return Err(SteelErr::new(ErrorKind::TypeMismatch, format!("unknown editor option {name}"))),
                    }
                }
                registry.plugins.editor_options = configured;
                Ok(())
            },
        );
}

fn register_theme_colors(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "%set-theme-colors!",
        move |theme: SteelVal, colors: Vec<Vec<SteelVal>>| -> steel::rvals::Result<()> {
            let theme = name_string(theme)?;
            let mut styles = BTreeMap::<String, TextStyle>::new();
            for fields in colors {
                let [scope, channel, color] = fields.as_slice() else {
                    return Err(SteelErr::new(
                        ErrorKind::TypeMismatch,
                        "theme colors require a scope, a channel and a color".into(),
                    ));
                };
                let scope = name_string(scope.clone())?;
                let channel = name_string(channel.clone())?;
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
                let style = styles.entry(scope).or_default();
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

            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            let configured = registry.theme_overrides.entry(theme).or_default();
            for (scope, style) in styles {
                let previous = configured.entry(scope).or_default();
                *previous = std::mem::take(previous).patch(&style);
            }
            Ok(())
        },
    );
}

fn register_session_options(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "set-session-options!",
        move |options: SteelVal| -> steel::rvals::Result<()> {
            let SteelVal::HashMapV(options) = options else {
                return Err(SteelErr::new(
                    ErrorKind::TypeMismatch,
                    "session options must be an object".into(),
                ));
            };
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            let mut on_client_exit = registry.plugins.on_client_exit;
            for (name, value) in options.iter() {
                let name = name_string(name.clone())?;
                match name.as_str() {
                    "on-client-exit" => {
                        on_client_exit = match name_string(value.clone())?.as_str() {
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
    engine.register_fn(
        "set-view-options!",
        move |kind: SteelVal, options: SteelVal| -> steel::rvals::Result<()> {
            let kinds = match kind {
                kind @ (SteelVal::ListV(_) | SteelVal::VectorV(_)) => {
                    Vec::<SteelVal>::from_steelval(&kind)?
                        .into_iter()
                        .map(name_string)
                        .collect::<steel::rvals::Result<Vec<_>>>()?
                }
                kind => vec![name_string(kind)?],
            };
            let options = Json::from_steelval(&options)?.0;

            if !options.is_object() {
                return Err(SteelErr::new(
                    ErrorKind::TypeMismatch,
                    "view options must be an object".into(),
                ));
            }

            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            for kind in kinds {
                registry.plugins.set_view_options(&kind, options.clone());
            }
            registry.status_revision += 1;

            Ok(())
        },
    );
}

fn register_commands(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "register-command-alias",
        move |alias: SteelVal, name: SteelVal| -> steel::rvals::Result<()> {
            registry_for(id)?
                .borrow_mut()
                .plugins
                .register_command_alias(&name_string(alias)?, &name_string(name)?);
            Ok(())
        },
    );

    engine.register_fn(
        "%register-command",
        move |name: SteelVal,
              scope: SteelVal,
              description: String,
              function: SteelVal|
              -> steel::rvals::Result<()> {
            if !function.is_function() {
                return Err(SteelErr::new(
                    ErrorKind::TypeMismatch,
                    "command registration requires a function".into(),
                ));
            }

            registry_for(id)?.borrow_mut().plugins.register_command(
                &name_string(name)?,
                &description,
                command_scope(scope)?,
                CommandImplementation::External(Handler { function }),
            );

            Ok(())
        },
    );

    engine.register_fn(
        "%register-action",
        move |name: SteelVal,
              scope: SteelVal,
              description: String,
              function: SteelVal|
              -> steel::rvals::Result<()> {
            if !function.is_function() {
                return Err(SteelErr::new(
                    ErrorKind::TypeMismatch,
                    "command registration requires a function".into(),
                ));
            }

            registry_for(id)?.borrow_mut().plugins.register_action(
                &name_string(name)?,
                &description,
                command_scope(scope)?,
                CommandImplementation::External(Handler { function }),
            );

            Ok(())
        },
    );

    engine.register_fn(
        "register-buffer-command",
        move |name: SteelVal,
              description: String,
              kind: SteelVal,
              event: SteelVal|
              -> steel::rvals::Result<()> {
            registry_for(id)?.borrow_mut().plugins.buffer_command(
                &name_string(name)?,
                &description,
                &name_string(kind)?,
                &name_string(event)?,
            );

            Ok(())
        },
    );
}

fn register_keymap(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "%register-key-scope",
        move |scope: SteelVal, label: String| -> steel::rvals::Result<()> {
            registry_for(id)?
                .borrow_mut()
                .plugins
                .keymap
                .register_scope(&name_string(scope)?, &label);
            Ok(())
        },
    );

    engine.register_fn(
        "map-key",
        move |scope: SteelVal,
              mode: SteelVal,
              keys: SteelVal,
              command: SteelVal|
              -> steel::rvals::Result<()> {
            let (command, argument) = match command {
                value @ SteelVal::ListV(_) => {
                    let values = Vec::<SteelVal>::from_steelval(&value)?;
                    let [name, argument] = values.as_slice() else {
                        return Err(SteelErr::new(
                            ErrorKind::TypeMismatch,
                            "expected a command name and one argument".into(),
                        ));
                    };
                    (
                        name_string(name.clone())?,
                        Some(name_string(argument.clone())?),
                    )
                }
                name => (name_string(name)?, None),
            };
            registry_for(id)?
                .borrow_mut()
                .plugins
                .keymap
                .map_with_argument(
                    &name_string(scope)?,
                    &name_string(mode)?,
                    key_sequence(keys)?,
                    Some(command),
                    argument,
                );

            Ok(())
        },
    );

    engine.register_fn(
        "unmap-key",
        move |scope: SteelVal, mode: SteelVal, keys: SteelVal| -> steel::rvals::Result<()> {
            registry_for(id)?.borrow_mut().plugins.keymap.map(
                &name_string(scope)?,
                &name_string(mode)?,
                key_sequence(keys)?,
                None,
            );

            Ok(())
        },
    );

    engine.register_fn(
        "register-mode",
        move |kind: SteelVal, name: SteelVal| -> steel::rvals::Result<()> {
            registry_for(id)?
                .borrow_mut()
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

            Json((registry.host)(operation, argument)).into_steelval()
        },
    );
}

pub(super) fn remove(id: usize) {
    REGISTRIES.with_borrow_mut(|registries| registries.remove(&id));
}

fn registry_for(id: usize) -> steel::rvals::Result<Rc<RefCell<ScriptRegistry>>> {
    REGISTRIES
        .with_borrow(|registries| registries.get(&id).and_then(Weak::upgrade))
        .ok_or_else(|| {
            SteelErr::new(
                ErrorKind::Generic,
                "script runtime is no longer available".into(),
            )
        })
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

fn key_sequence(value: SteelVal) -> steel::rvals::Result<Vec<String>> {
    let keys = match value {
        SteelVal::StringV(key) => vec![key.to_string()],
        value @ (SteelVal::ListV(_) | SteelVal::VectorV(_)) => {
            Vec::<SteelVal>::from_steelval(&value)?
                .into_iter()
                .map(name_string)
                .collect::<steel::rvals::Result<Vec<_>>>()?
        }
        _ => {
            return Err(SteelErr::new(
                ErrorKind::TypeMismatch,
                "keys must be a string, list, or vector of key tokens".into(),
            ));
        }
    };

    if keys.is_empty() || keys.iter().any(String::is_empty) {
        return Err(SteelErr::new(
            ErrorKind::Generic,
            "key sequences and their tokens must not be empty".into(),
        ));
    }

    Ok(keys)
}

fn unsigned_integer(value: &SteelVal) -> Option<u64> {
    match value {
        SteelVal::IntV(value) => u64::try_from(*value).ok(),
        SteelVal::BigNum(value) => u64::try_from(value.as_ref()).ok(),
        _ => None,
    }
}
