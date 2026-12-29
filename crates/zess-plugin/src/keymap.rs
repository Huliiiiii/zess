use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use crate::{IdentityRegistry, KeyScopeId, ModeId};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

#[cfg(test)]
mod tests;

#[derive(PartialEq, Eq)]
pub struct ResolvedBinding<'a> {
    pub keys: &'a [String],
    pub command: &'a str,
    pub argument: Option<&'a str>,
    pub scope: KeyScopeId,
}

pub enum KeyResolution<C = String> {
    Command(C),
    Prefix,
    Unbound,
}

impl<C> KeyResolution<C> {
    pub fn map<T>(self, f: impl FnOnce(C) -> T) -> KeyResolution<T> {
        match self {
            Self::Command(command) => KeyResolution::Command(f(command)),
            Self::Prefix => KeyResolution::Prefix,
            Self::Unbound => KeyResolution::Unbound,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct NodeId(usize);

#[derive(Clone, Default)]
pub struct KeyState {
    context: Option<Rc<CompiledContext>>,
    node: NodeId,
}

impl KeyState {
    pub const fn reset(&mut self) {
        self.node = NodeId(0);
    }

    pub fn scopes_for_mode(&self, mode: ModeId) -> Option<&[KeyScopeId]> {
        self.context
            .as_ref()
            .filter(|context| context.mode == mode)
            .map(|context| context.scopes.as_slice())
    }

    pub fn shares_context(&self, other: &Self) -> bool {
        match (&self.context, &other.context) {
            (Some(current), Some(previous)) => Rc::ptr_eq(current, previous),
            (None, None) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct KeySequence {
    keys: Vec<String>,
    alternatives: Vec<Vec<String>>,
    hide_in_which_key: bool,
}

impl KeySequence {
    /// The first token at each position defines the preferred sequence.
    /// A declaration may register up to 256 distinct sequences.
    pub fn from_choices(positions: &[Vec<String>]) -> anyhow::Result<Self> {
        const MAX_SEQUENCES: usize = 256;

        anyhow::ensure!(!positions.is_empty(), "a key sequence must not be empty");
        let mut count = 1;
        for choices in positions {
            anyhow::ensure!(
                !choices.is_empty() && !choices.iter().any(String::is_empty),
                "each position requires at least one non-empty key"
            );
            anyhow::ensure!(
                choices.len() <= MAX_SEQUENCES / count,
                "a binding can expand to at most {MAX_SEQUENCES} key sequences"
            );
            anyhow::ensure!(
                choices.len() == 1
                    || choices.iter().collect::<BTreeSet<_>>().len() == choices.len(),
                "a key cannot appear twice at the same position"
            );
            count *= choices.len();
        }

        // Vary the last position fastest so each prefix starts with its preferred suffix.
        let keys = positions.iter().map(|choices| choices[0].clone()).collect();
        let alternatives = (1..count)
            .map(|mut index| {
                let mut keys = Vec::with_capacity(positions.len());
                for choices in positions.iter().rev() {
                    keys.push(choices[index % choices.len()].clone());
                    index /= choices.len();
                }
                keys.reverse();
                keys
            })
            .collect();
        Ok(Self {
            keys,
            alternatives,
            hide_in_which_key: false,
        })
    }

    #[must_use]
    pub const fn hide_in_which_key(mut self, hide: bool) -> Self {
        self.hide_in_which_key = hide;
        self
    }
}

impl From<Vec<String>> for KeySequence {
    fn from(keys: Vec<String>) -> Self {
        Self {
            keys,
            alternatives: Vec::new(),
            hide_in_which_key: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Binding {
    keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alias_of: Option<BindingId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hide_in_which_key: bool,
    command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    argument: Option<String>,
}

struct KeyMapping {
    scope: KeyScopeId,
    mode: ModeId,
    binding: Binding,
}

impl KeyMapping {
    fn resolve(&self) -> ResolvedBinding<'_> {
        ResolvedBinding {
            keys: &self.binding.keys,
            command: self
                .binding
                .command
                .as_deref()
                .expect("compiled bindings must have a command"),
            argument: self.binding.argument.as_deref(),
            scope: self.scope,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct NamedMapping {
    scope: String,
    mode: String,
    #[serde(flatten)]
    binding: Binding,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct KeymapDefinition {
    scopes: BTreeMap<String, String>,
    #[serde(deserialize_with = "deserialize_mappings")]
    mappings: Vec<NamedMapping>,
}

fn deserialize_mappings<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<NamedMapping>, D::Error> {
    // Early protocol 37 catalogs embedded the second sequence in its primary.
    #[derive(Deserialize)]
    struct WireMapping {
        #[serde(flatten)]
        mapping: NamedMapping,
        #[serde(default, rename = "ctrl_alias")]
        legacy_alias: Option<Vec<String>>,
    }

    let incoming = Vec::<WireMapping>::deserialize(deserializer)?;
    let mut mappings = Vec::with_capacity(incoming.len());
    for wire in incoming {
        let primary = BindingId(mappings.len());
        mappings.push(wire.mapping);
        if let Some(keys) = wire.legacy_alias {
            let mut alias = mappings[primary.0].clone();
            alias.binding.keys = keys;
            alias.binding.alias_of = Some(primary);
            mappings.push(alias);
        }
    }
    Ok(mappings)
}

pub struct Keymap {
    identities: IdentityRegistry,
    scopes: BTreeMap<KeyScopeId, String>,
    scope_revision: u64,
    bindings: Vec<KeyMapping>,
    revision: Rc<Cell<u64>>,
    compiled: RefCell<Vec<Rc<CompiledContext>>>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::with_identities(IdentityRegistry::default())
    }
}

impl Keymap {
    pub fn with_identities(identities: IdentityRegistry) -> Self {
        Self {
            identities,
            scopes: BTreeMap::new(),
            scope_revision: 0,
            bindings: Vec::new(),
            revision: Rc::new(Cell::new(0)),
            compiled: RefCell::new(Vec::new()),
        }
    }

    pub const fn identities(&self) -> &IdentityRegistry {
        &self.identities
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision.get() + self.scope_revision
    }

    pub(crate) fn definition(&self) -> KeymapDefinition {
        KeymapDefinition {
            scopes: self
                .scopes
                .iter()
                .map(|(&id, label)| (self.identities.scope_name(id).to_string(), label.clone()))
                .collect(),
            mappings: self
                .bindings
                .iter()
                .map(|mapping| NamedMapping {
                    scope: self.identities.scope_name(mapping.scope).to_string(),
                    mode: self.identities.mode_name(mapping.mode).to_string(),
                    binding: mapping.binding.clone(),
                })
                .collect(),
        }
    }

    pub fn register_scope(&mut self, scope: &str, label: &str) {
        self.scope_revision += 1;
        self.scopes
            .insert(self.identities.intern_scope(scope), label.to_owned());
    }

    pub fn scope_label<'a>(&'a self, scope: &'a str) -> &'a str {
        self.identities
            .scope(scope)
            .and_then(|id| self.scopes.get(&id))
            .map_or(scope, String::as_str)
    }

    pub fn scope_label_id(&self, scope: KeyScopeId) -> Option<&str> {
        self.scopes.get(&scope).map(String::as_str)
    }

    pub fn map(&mut self, scope: &str, mode: &str, keys: Vec<String>, command: Option<String>) {
        self.map_with_argument(scope, mode, keys, command, None);
    }

    pub fn map_with_argument(
        &mut self,
        scope: &str,
        mode: &str,
        keys: Vec<String>,
        command: Option<String>,
        argument: Option<String>,
    ) {
        self.map_sequence(scope, mode, keys.into(), command, argument);
    }

    pub fn map_sequence(
        &mut self,
        scope: &str,
        mode: &str,
        sequence: KeySequence,
        command: Option<String>,
        argument: Option<String>,
    ) {
        self.compiled.get_mut().clear();
        self.revision.set(self.revision.get() + 1);
        let scope = self.identities.intern_scope(scope);
        let mode = self.identities.intern_mode(mode);
        let primary = BindingId(self.bindings.len());
        self.bindings.push(KeyMapping {
            scope,
            mode,
            binding: Binding {
                keys: sequence.keys,
                alias_of: None,
                hide_in_which_key: sequence.hide_in_which_key,
                command,
                argument,
            },
        });
        for keys in sequence.alternatives {
            let binding = &self.bindings[primary.0].binding;
            self.bindings.push(KeyMapping {
                scope,
                mode,
                binding: Binding {
                    keys,
                    alias_of: Some(primary),
                    hide_in_which_key: sequence.hide_in_which_key,
                    command: binding.command.clone(),
                    argument: binding.argument.clone(),
                },
            });
        }
    }

    pub(crate) fn from_definition(
        definition: &KeymapDefinition,
        identities: IdentityRegistry,
    ) -> Self {
        let mut keymap = Self::with_identities(identities);
        for (scope, label) in &definition.scopes {
            keymap.register_scope(scope, label);
        }
        keymap.bindings = definition
            .mappings
            .iter()
            .map(|mapping| KeyMapping {
                scope: keymap.identities.intern_scope(&mapping.scope),
                mode: keymap.identities.intern_mode(&mapping.mode),
                binding: mapping.binding.clone(),
            })
            .collect();
        keymap
    }

    pub fn effective_bindings<'a>(
        &'a self,
        scopes: &[&str],
        mode: &str,
    ) -> Vec<ResolvedBinding<'a>> {
        let scopes = scopes
            .iter()
            .filter_map(|scope| self.identities.scope(scope))
            .collect::<SmallVec<[_; 4]>>();
        let Some(mode) = self.identities.mode(mode) else {
            return Vec::new();
        };
        self.effective_bindings_ids(&scopes, mode)
    }

    pub fn effective_bindings_ids(
        &self,
        scopes: &[KeyScopeId],
        mode: ModeId,
    ) -> Vec<ResolvedBinding<'_>> {
        let compiled = self.compiled_context(scopes, mode);
        let mut bindings = Vec::new();
        compiled.for_each_binding(&compiled.nodes[0], &mut |id| {
            bindings.push(self.bindings[id.0].resolve());
        });
        bindings
    }

    pub fn which_key_bindings(
        &self,
        scopes: &[KeyScopeId],
        mode: ModeId,
        prefix: &[String],
        original_scopes: &[KeyScopeId],
    ) -> Vec<ResolvedBinding<'_>> {
        let compiled = self.compiled_context(scopes, mode);
        let Some(node) = compiled.lookup(prefix) else {
            return Vec::new();
        };
        let previous =
            (original_scopes != scopes).then(|| self.compiled_context(original_scopes, mode));
        // Trie order is lexical. The registration order picks the first surviving
        // sequence of each declaration under the prefix the user actually typed.
        let mut preferred = BTreeMap::new();
        compiled.for_each_binding(node, &mut |id| {
            let mapping = &self.bindings[id.0];
            if mapping.binding.hide_in_which_key {
                return;
            }
            if let Some(previous) = &previous {
                let original = previous
                    .lookup(&mapping.binding.keys)
                    .and_then(|node| node.binding);
                if original.is_none_or(|old| self.bindings[old.0].resolve() != mapping.resolve()) {
                    return;
                }
            }
            let group = mapping.binding.alias_of.unwrap_or(id);
            let first = preferred.entry(group).or_insert(id);
            *first = (*first).min(id);
        });
        let mut bindings = preferred
            .into_values()
            .map(|id| self.bindings[id.0].resolve())
            .collect::<Vec<_>>();
        bindings.sort_unstable_by_key(|binding| binding.keys);
        bindings
    }

    pub fn resolve<'a>(
        &'a self,
        scopes: &[&str],
        mode: &str,
        keys: &[String],
    ) -> KeyResolution<&'a str> {
        let scopes = scopes
            .iter()
            .filter_map(|scope| self.identities.scope(scope))
            .collect::<SmallVec<[_; 4]>>();
        let Some(mode) = self.identities.mode(mode) else {
            return KeyResolution::Unbound;
        };
        self.resolve_ids(&scopes, mode, keys)
    }

    pub fn resolve_ids<'a>(
        &'a self,
        scopes: &[KeyScopeId],
        mode: ModeId,
        keys: &[String],
    ) -> KeyResolution<&'a str> {
        self.resolve_binding_ids(scopes, mode, keys)
            .map(|binding| binding.command)
    }

    pub fn resolve_binding_ids<'a>(
        &'a self,
        scopes: &[KeyScopeId],
        mode: ModeId,
        keys: &[String],
    ) -> KeyResolution<ResolvedBinding<'a>> {
        let compiled = self.compiled_context(scopes, mode);
        let Some(node) = compiled.lookup(keys) else {
            return KeyResolution::Unbound;
        };
        match node.binding {
            Some(binding) => KeyResolution::Command(self.bindings[binding.0].resolve()),
            None if !node.children.is_empty() => KeyResolution::Prefix,
            None => KeyResolution::Unbound,
        }
    }

    pub fn advance<'a>(
        &'a self,
        state: &mut KeyState,
        scopes: &[&str],
        mode: &str,
        key: &str,
    ) -> KeyResolution<&'a str> {
        let scopes = scopes
            .iter()
            .filter_map(|scope| self.identities.scope(scope))
            .collect::<SmallVec<[_; 4]>>();
        let Some(mode) = self.identities.mode(mode) else {
            state.context = None;
            state.reset();
            return KeyResolution::Unbound;
        };
        self.advance_ids(state, &scopes, mode, key)
    }

    /// Resets a pending sequence when its effective keymap context changes.
    pub fn synchronize(&self, state: &mut KeyState, scopes: &[&str], mode: &str) -> bool {
        let scopes = scopes
            .iter()
            .filter_map(|scope| self.identities.scope(scope))
            .collect::<SmallVec<[_; 4]>>();
        let Some(mode) = self.identities.mode(mode) else {
            let changed = state.context.take().is_some();
            state.reset();
            return changed;
        };
        self.synchronize_ids(state, &scopes, mode)
    }

    pub fn synchronize_ids(
        &self,
        state: &mut KeyState,
        scopes: &[KeyScopeId],
        mode: ModeId,
    ) -> bool {
        let current = state.context.as_ref().is_some_and(|context| {
            Rc::ptr_eq(&context.revision, &self.revision)
                && context.built_at == self.revision.get()
                && context.mode == mode
                && context.scopes == scopes
        });
        if !current {
            state.context = Some(self.compiled_context(scopes, mode));
            state.reset();
        }
        !current
    }

    pub fn advance_ids<'a>(
        &'a self,
        state: &mut KeyState,
        scopes: &[KeyScopeId],
        mode: ModeId,
        key: &str,
    ) -> KeyResolution<&'a str> {
        self.advance_binding_ids(state, scopes, mode, key)
            .map(|binding| binding.command)
    }

    pub fn advance_binding_ids<'a>(
        &'a self,
        state: &mut KeyState,
        scopes: &[KeyScopeId],
        mode: ModeId,
        key: &str,
    ) -> KeyResolution<ResolvedBinding<'a>> {
        self.synchronize_ids(state, scopes, mode);
        let context = state.context.as_ref().unwrap();
        let Some(&next) = context.nodes[state.node.0].children.get(key) else {
            state.reset();
            return KeyResolution::Unbound;
        };
        let node = &context.nodes[next.0];
        if let Some(binding) = node.binding {
            state.reset();
            KeyResolution::Command(self.bindings[binding.0].resolve())
        } else {
            state.node = next;
            KeyResolution::Prefix
        }
    }

    fn compiled_context(&self, scopes: &[KeyScopeId], mode: ModeId) -> Rc<CompiledContext> {
        let compiled = self.compiled.borrow();
        if let Some(context) = compiled
            .iter()
            .find(|context| context.mode == mode && context.scopes == scopes)
        {
            return context.clone();
        }
        drop(compiled);

        let mut root = KeyTrie::default();
        for scope in scopes {
            for (index, mapping) in self.bindings.iter().enumerate() {
                if mapping.scope != *scope || mapping.mode != mode {
                    continue;
                }
                if mapping.binding.command.is_some() {
                    root.insert(&mapping.binding.keys, BindingId(index));
                } else {
                    root.remove(&mapping.binding.keys);
                }
            }
        }
        let mut nodes = Vec::new();
        root.flatten(&mut nodes);
        let context = Rc::new(CompiledContext {
            scopes: scopes.to_owned(),
            mode,
            revision: self.revision.clone(),
            built_at: self.revision.get(),
            nodes,
        });
        self.compiled.borrow_mut().push(context.clone());
        context
    }

    pub(super) fn scopes_and_modes(&self) -> impl Iterator<Item = (KeyScopeId, ModeId)> {
        self.bindings
            .iter()
            .map(|mapping| (mapping.scope, mapping.mode))
    }

    pub fn has_mappings(&self, scope: &str) -> bool {
        self.identities
            .scope(scope)
            .is_some_and(|id| self.bindings.iter().any(|mapping| mapping.scope == id))
    }
}

struct CompiledContext {
    scopes: Vec<KeyScopeId>,
    mode: ModeId,
    revision: Rc<Cell<u64>>,
    built_at: u64,
    nodes: Vec<KeyNode>,
}

impl CompiledContext {
    fn lookup(&self, keys: &[String]) -> Option<&KeyNode> {
        let mut node = &self.nodes[0];
        for key in keys {
            let child = node.children.get(key)?;
            node = &self.nodes[child.0];
        }
        Some(node)
    }

    fn for_each_binding(&self, node: &KeyNode, visit: &mut impl FnMut(BindingId)) {
        if let Some(binding) = node.binding {
            visit(binding);
        }
        for child in node.children.values() {
            self.for_each_binding(&self.nodes[child.0], visit);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct BindingId(usize);

struct KeyNode {
    binding: Option<BindingId>,
    children: BTreeMap<String, NodeId>,
}

#[derive(Default)]
struct KeyTrie {
    binding: Option<BindingId>,
    children: BTreeMap<String, KeyTrie>,
}

impl KeyTrie {
    fn insert(&mut self, keys: &[String], binding: BindingId) {
        let mut node = self;
        for key in keys {
            node.binding = None;
            node = node.children.entry(key.clone()).or_default();
        }
        node.children.clear();
        node.binding = Some(binding);
    }

    fn remove(&mut self, keys: &[String]) {
        let Some((first, rest)) = keys.split_first() else {
            self.binding = None;
            self.children.clear();
            return;
        };
        if let Some(child) = self.children.get_mut(first) {
            child.remove(rest);
            if child.binding.is_none() && child.children.is_empty() {
                self.children.remove(first);
            }
        }
    }

    fn flatten(self, nodes: &mut Vec<KeyNode>) -> NodeId {
        let id = NodeId(nodes.len());
        nodes.push(KeyNode {
            binding: self.binding,
            children: BTreeMap::new(),
        });
        for (key, child) in self.children {
            let child = child.flatten(nodes);
            nodes[id.0].children.insert(key, child);
        }
        id
    }
}
