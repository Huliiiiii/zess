use steel::steel_vm::register_fn::RegisterFn;

use super::*;

pub(super) struct Notification {
    handler: Handler,
    revision: Option<u64>,
    text: Option<String>,
}

pub(super) fn register(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "register-notification",
        move |owner: SteelVal, callback: SteelVal| -> steel::rvals::Result<()> {
            let namespace = plugin_namespace(id, &owner)?;
            let registry = registration::configuration_registry(id)?;
            let mut registry = registry.borrow_mut();
            let std::collections::btree_map::Entry::Vacant(slot) =
                registry.notifications.entry(namespace)
            else {
                return Err(SteelErr::new(
                    ErrorKind::Generic,
                    "plugin already has a notification provider".into(),
                ));
            };
            slot.insert(Notification {
                handler: Handler::new(callback)?,
                revision: None,
                text: None,
            });
            Ok(())
        },
    );
}

impl ScriptRuntime {
    pub fn page_changed_since(&self, kind: &str, revision: u64) -> bool {
        self.buffer_plugin(kind)
            .and_then(|namespace| self.plugin_revision(&namespace))
            .is_some_and(|current| current > revision)
    }

    pub fn refresh_notifications(&mut self) {
        let pending = self
            .registry
            .borrow()
            .notifications
            .iter()
            .filter_map(|(namespace, notification)| {
                let revision = self.plugin_revision(namespace)?;
                (notification.revision != Some(revision))
                    .then(|| (namespace.clone(), revision, notification.handler.clone()))
            })
            .collect::<Vec<_>>();
        for (namespace, revision, handler) in pending {
            let result = self.read_only(|runtime| {
                runtime
                    .engine
                    .call_function_with_args(handler.function(), vec![])
                    .and_then(|value| Option::<String>::from_steelval(&value))
                    .map_err(|error| runtime.source_error(error, None))
            });
            let mut registry = self.registry.borrow_mut();
            let notification = registry.notifications.get_mut(&namespace).unwrap();
            notification.revision = Some(revision);
            notification.text = result
                .unwrap_or_else(|error| Some(format!("{namespace} notification: {error:#}")))
                .filter(|message| !message.is_empty());
        }
    }

    pub fn notifications(&self) -> String {
        self.registry
            .borrow()
            .notifications
            .values()
            .filter_map(|notification| notification.text.as_deref())
            .collect::<Vec<_>>()
            .join(" · ")
    }
}
