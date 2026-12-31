use serde_json::Value;
use steel::{
    SteelVal,
    rvals::{Custom, Result as ScriptResult},
    steel_vm::{engine::Engine, register_fn::RegisterFn},
};
use zess_plugin::{BufferId, HostRequest, SessionRequest};

use crate::bridge::{Request, json::Json};
use crate::registration::{active_registry, name_string, script_error};
use crate::{ApiHandler, ScriptRegistry, ScriptRuntime, plugin_namespace};

pub struct DraftSnapshot {
    pub id: BufferId,
    pub key: String,
    pub text: String,
    pub version: u64,
    pub context: Value,
}

impl Custom for DraftSnapshot {}

impl ScriptRegistry {
    fn validate_draft_handler(&self, handler: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            matches!(self.plugins.api(handler)?, ApiHandler::Script(_)),
            "draft save handler {handler} must be a script API"
        );
        Ok(())
    }
}

impl ScriptRuntime {
    pub fn validate_draft_handler(&self, handler: &str) -> anyhow::Result<()> {
        self.registry.borrow().validate_draft_handler(handler)
    }

    pub fn save_draft(&mut self, handler: &str, snapshot: DraftSnapshot) -> anyhow::Result<()> {
        self.api::<_, SteelVal>(handler, snapshot)?;
        Ok(())
    }
}

pub(super) fn register(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "%request-open-draft",
        move |plugin: SteelVal,
              key: String,
              initial_text: String,
              on_save: SteelVal,
              context: Json|
              -> ScriptResult<Request> {
            let namespace = plugin_namespace(id, &plugin)?;
            let on_save = format!("{namespace}@{}", name_string(on_save)?);
            active_registry(id)?
                .borrow()
                .validate_draft_handler(&on_save)
                .map_err(script_error)?;
            Ok(Request(HostRequest::Session(SessionRequest::OpenDraft {
                namespace,
                key,
                initial_text,
                on_save,
                context: context.0,
            })))
        },
    );
    engine.register_fn(
        "request-release-draft",
        move |plugin: SteelVal,
              key: String,
              buffer: BufferId,
              version: u64|
              -> ScriptResult<Request> {
            let namespace = plugin_namespace(id, &plugin)?;
            active_registry(id)?;
            Ok(Request(HostRequest::Session(
                SessionRequest::ReleaseDraft {
                    namespace,
                    key,
                    id: buffer,
                    version,
                },
            )))
        },
    );
    engine.register_fn("draft-id", |snapshot: &DraftSnapshot| snapshot.id);
    engine.register_fn("draft-key", |snapshot: &DraftSnapshot| snapshot.key.clone());
    engine.register_fn("draft-version", |snapshot: &DraftSnapshot| snapshot.version);
    engine.register_fn("draft-text", |snapshot: &DraftSnapshot| {
        snapshot.text.clone()
    });
    engine.register_fn("draft-context", |snapshot: &DraftSnapshot| {
        Json(snapshot.context.clone())
    });
}
