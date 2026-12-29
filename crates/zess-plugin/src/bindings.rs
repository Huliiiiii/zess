use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    BufferKindName, CommandCatalog, HostRequest, IdentityRegistry, Keymap, keymap::KeymapDefinition,
};

pub const FILTER_LIST_KEY_SCOPE: &str = "filter-list";
pub const ITEM_FILTER_MODE: &str = "filter";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum BindingCommand {
    Native,
    OpenOutline,
    Request(HostRequest),
    BufferEvent { kind: String, event: String },
    Script,
    SelectedLines,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BindingCatalog {
    pub commands: CommandCatalog,
    #[serde(default)]
    pub which_key: WhichKeyOptions,
    pub status: crate::StatusConfig,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub themes: BTreeMap<String, zess_ui::ThemeStyleLayer>,
    pub(crate) implementations: BTreeMap<String, BindingCommand>,
    pub(crate) keymap: KeymapDefinition,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) filterable_kinds: Vec<BufferKindName>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct WhichKeyOptions {
    pub enabled: bool,
    pub expand_groups: bool,
}

impl Default for WhichKeyOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            expand_groups: false,
        }
    }
}

impl BindingCatalog {
    pub fn supports_item_filter(&self, kind: &BufferKindName) -> bool {
        self.filterable_kinds.contains(kind)
    }

    /// Resolves command scopes and mappings in the consumer's identity registry.
    pub fn bind_keymap(&mut self, identities: &IdentityRegistry) -> Keymap {
        self.commands.bind(identities, &self.implementations);
        Keymap::from_definition(&self.keymap, identities.clone())
    }

    pub fn implementation(&self, name: &str) -> Option<&BindingCommand> {
        self.implementations.get(self.commands.resolve_name(name))
    }
}
