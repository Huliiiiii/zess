use std::{cell::RefCell, rc::Rc};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use zess_git::mutation::GitCommand;
use zess_script::ScriptRuntime;
use zess_services::{NativeServices, ScriptJobs};

use super::{Buffer, Session, Theme, commands};

struct RuntimeHost {
    services: Rc<RefCell<NativeServices>>,
    jobs: RefCell<ScriptJobs>,
}

impl RuntimeHost {
    fn call(&self, operation: &str, argument: &Value) -> Value {
        self.services
            .borrow_mut()
            .call_script(&mut self.jobs.borrow_mut(), operation, argument)
    }
}

impl Session {
    pub(super) fn configure_view(
        runtime: &ScriptRuntime,
        kind: Option<&str>,
        overrides: &mut Map<String, Value>,
        fields: Value,
    ) -> Result<Value> {
        let Value::Object(fields) = fields else {
            bail!("view options must be an object");
        };
        let mut candidate = overrides.clone();
        zess_plugin::merge_options(&mut candidate, fields);
        let effective = kind.map_or_else(
            || Value::Object(candidate.clone()),
            |kind| runtime.view_options_with_overrides(kind, Some(&candidate)),
        );
        runtime.validate_view_options_value(kind, &effective)?;
        *overrides = candidate;
        Ok(effective)
    }

    pub(super) fn plugin_buffers(&self) -> impl Iterator<Item = (&str, bool)> {
        self.buffers
            .values()
            .filter_map(|buffer| match buffer {
                Buffer::Data { kind, modified, .. } => Some((kind.as_str(), *modified)),
                _ => None,
            })
            .chain(self.client_state.resources.plugin_buffers())
            .chain(
                self.parked_clients
                    .values()
                    .flat_map(|client| client.resources.plugin_buffers()),
            )
    }

    pub(super) fn build_runtime(&self, with_config: bool) -> Result<ScriptRuntime> {
        let host = RuntimeHost {
            services: self.services.clone(),
            jobs: RefCell::new(ScriptJobs::default()),
        };
        let mut runtime = ScriptRuntime::with_identities_and_filesystem(
            move |operation, argument| host.call(&operation, &argument),
            self.identities.clone(),
            self.services.borrow().file_system(),
        )?;
        for (id, description) in commands::command_infos() {
            runtime.register_native_action(id, description, commands::native_scope(id));
        }
        for (id, description) in commands::command_line_infos() {
            runtime.register_native_command(id, description, commands::native_scope(id));
        }
        for (after, values) in GitCommand::completions() {
            runtime.set_command_argument_completions_after("git", after, values);
        }
        runtime.set_command_argument_completions(
            "theme",
            Theme::ALL
                .iter()
                .map(|theme| theme.name().to_owned())
                .collect(),
        );
        for (alias, name) in commands::ALIASES {
            runtime.register_command_alias(alias, name);
        }
        self.builtins.register(&mut runtime);
        runtime.load_builtin_plugins()?;
        if with_config && let Some(config) = &self.config {
            if let Some(directory) = config.parent() {
                runtime.preload_modules(directory)?;
            }
            runtime.load(config)?;
        }
        runtime.finish_configuration()?;
        for name in runtime.theme_overrides().keys() {
            anyhow::ensure!(Theme::named(name).is_some(), "unknown theme {name:?}");
        }
        self.validate_open_buffers(&runtime)?;
        let mut modes = vec![
            "normal".to_owned(),
            "select".into(),
            "insert".into(),
            "prompt".into(),
            "help".into(),
        ];
        modes.extend(
            runtime
                .modes()
                .into_iter()
                .map(|mode| self.identities.mode_name(mode.name).to_string()),
        );
        let kinds = runtime.buffer_kinds();
        for mode in &modes {
            runtime.validate_bindings_for(&["global", "text"], mode)?;
            runtime.validate_bindings_for(&["global", "text", "preview"], mode)?;
            runtime.validate_bindings_for(&["global", "preview", "diff"], mode)?;
            runtime.validate_bindings_for(&["global", "preview", "preview-rows"], mode)?;
            runtime.validate_bindings_for(&["global", "data", "help"], mode)?;
            runtime.validate_bindings_for(&["global", "data", "stack-manager"], mode)?;
            runtime.validate_bindings_for(&["global", "minibuffer"], mode)?;
            for kind in &kinds {
                runtime.validate_bindings_for(&["global", "data", kind], mode)?;
            }
        }
        Ok(runtime)
    }

    fn validate_open_buffers(&self, runtime: &ScriptRuntime) -> Result<()> {
        for (kind, modified) in self.plugin_buffers() {
            if !runtime.has_buffer_kind(kind) {
                bail!(
                    "configuration removes the {kind} buffer plugin; close its pages before reloading"
                );
            }
            if let Some(current) = &self.scripts
                && (current.is_native_buffer(kind) || runtime.is_native_buffer(kind))
                && !current.shares_native_buffer(runtime, kind)
            {
                if modified {
                    bail!(
                        "save or undo pending {kind} buffer changes, then close its pages before switching plugins"
                    );
                }
                bail!(
                    "configuration changes the {kind} buffer plugin; close its pages before reloading"
                );
            }
        }
        for (views, resources) in
            std::iter::once((&self.client_state.views, &self.client_state.resources)).chain(
                self.parked_clients
                    .values()
                    .map(|client| (&client.views, &client.resources)),
            )
        {
            let locations = views
                .values()
                .map(|view| &view.location)
                .chain(views.pages().flat_map(|page| page.navigation.locations()));
            for location in locations {
                let kind = self.buffers[&location.buffer].plugin_kind();
                if let Some(kind) = kind {
                    let overrides = location
                        .options
                        .as_object()
                        .context("view options must be an object")?;
                    let options = runtime.view_options_with_overrides(kind, Some(overrides));
                    runtime.validate_view_options_value(Some(kind), &options)?;
                } else {
                    runtime.validate_view_options_value(None, &location.options)?;
                }
            }
            resources.validate_view_options(runtime)?;
        }
        Ok(())
    }

    pub(super) fn theme(&self) -> &Theme {
        self.theme_override
            .as_ref()
            .unwrap_or(&self.configured_theme)
    }

    pub(super) fn reload(&mut self) -> Result<()> {
        let mut runtime = self.build_runtime(true).context("reload failed")?;
        let configured_theme = runtime
            .configured_theme()
            .map(|name| Theme::named(&name).with_context(|| format!("unknown theme {name:?}")))
            .transpose()?;
        self.close_help_overlay().context("reload failed")?;
        if let Some(previous) = &mut self.scripts {
            runtime.take_session_values(previous);
        }
        self.scripts = Some(runtime);
        self.configured_theme = configured_theme.unwrap_or_default();
        self.generation += 1;
        self.client_state.client_config_generation = self.generation;
        self.reset_client_config();
        Ok(())
    }

    pub(super) fn refresh_client_config(&mut self) -> Result<()> {
        self.close_help_overlay()?;
        self.reset_client_config();
        let resource_refresh = self.reload_resource_pages();
        self.reconfigure_client_views()?;
        resource_refresh
    }

    pub(super) fn reconfigure_client_views(&mut self) -> Result<()> {
        self.cancel_input_context()
            .context("could not reset input after installing the configuration")?;
        let ids = self
            .client_state
            .views
            .iter()
            .filter_map(|(&id, view)| {
                matches!(self.buffers[&view.location.buffer], Buffer::Data { .. }).then_some(id)
            })
            .collect::<Vec<_>>();
        for id in ids {
            let Some(kind) = self
                .client_state
                .views
                .get(&id)
                .and_then(|view| self.buffers[&view.location.buffer].plugin_kind())
            else {
                continue;
            };
            let refreshed = if self
                .scripts
                .as_ref()
                .is_some_and(|runtime| runtime.is_native_buffer(kind))
            {
                self.dispatch(id, "render", Value::Null)
            } else {
                self.reinitialize_plugin_view(id)
            };
            refreshed.context("could not refresh a view after installing the configuration")?;
        }
        Ok(())
    }

    fn reset_client_config(&mut self) {
        self.client_state.key_sequence.clear();
        self.refresh_help_buffers();
        for view in self.client_state.views.values_mut() {
            view.wake_at = None;
            view.observations.clear();
        }
    }
}
