use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeySequence {
    keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ctrl_alias: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hide_in_which_key: bool,
}

impl KeySequence {
    pub fn with_ctrl_alias(prefix: &str, key: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !prefix.is_empty() && key.parse::<char>().is_ok_and(|ch| ch.is_ascii_lowercase()),
            "with-ctrl-alias requires a prefix and a lowercase letter"
        );
        Ok(Self {
            keys: vec![prefix.into(), key.into()],
            ctrl_alias: Some(vec![prefix.into(), format!("C-{key}")]),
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
            ctrl_alias: None,
            hide_in_which_key: false,
        }
    }
}

struct KeyMapping {
    scope: KeyScopeId,
    mode: ModeId,
    sequence: KeySequence,
    command: Option<String>,
    argument: Option<String>,
}

impl KeyMapping {
    fn binding<'a>(&'a self, keys: &'a [String]) -> ResolvedBinding<'a> {
        ResolvedBinding {
            keys,
            command: self
                .command
                .as_deref()
                .expect("compiled bindings should have a command"),
            argument: self.argument.as_deref(),
            scope: self.scope,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct NamedMapping {
    scope: String,
    mode: String,
    #[serde(flatten)]
    sequence: KeySequence,
    command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    argument: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct KeymapDefinition {
    scopes: BTreeMap<String, String>,
    mappings: Vec<NamedMapping>,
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
                    sequence: mapping.sequence.clone(),
                    command: mapping.command.clone(),
                    argument: mapping.argument.clone(),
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
        self.bindings.push(KeyMapping {
            scope: self.identities.intern_scope(scope),
            mode: self.identities.intern_mode(mode),
            sequence,
            command,
            argument,
        });
    }

    pub(crate) fn from_definition(
        definition: &KeymapDefinition,
        identities: IdentityRegistry,
    ) -> Self {
        let mut keymap = Self::with_identities(identities);
        for (scope, label) in &definition.scopes {
            keymap.register_scope(scope, label);
        }
        for mapping in &definition.mappings {
            keymap.map_sequence(
                &mapping.scope,
                &mapping.mode,
                mapping.sequence.clone(),
                mapping.command.clone(),
                mapping.argument.clone(),
            );
        }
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

    fn binding(&self, id: BindingId) -> ResolvedBinding<'_> {
        match id {
            BindingId::Primary(index) => {
                let mapping = &self.bindings[index];
                mapping.binding(&mapping.sequence.keys)
            }
            BindingId::CtrlAlias(index) => {
                let mapping = &self.bindings[index];
                let keys = mapping
                    .sequence
                    .ctrl_alias
                    .as_deref()
                    .expect("a compiled Ctrl alias must have a declared sequence");
                mapping.binding(keys)
            }
        }
    }

    pub fn effective_bindings_ids(
        &self,
        scopes: &[KeyScopeId],
        mode: ModeId,
    ) -> Vec<ResolvedBinding<'_>> {
        self.collect_bindings(scopes, mode, |_, _| true)
    }

    pub fn which_key_bindings(
        &self,
        scopes: &[KeyScopeId],
        mode: ModeId,
    ) -> Vec<ResolvedBinding<'_>> {
        self.collect_bindings(scopes, mode, |compiled, id| match id {
            BindingId::Primary(index) => !self.bindings[index].sequence.hide_in_which_key,
            BindingId::CtrlAlias(index) => {
                let sequence = &self.bindings[index].sequence;
                // Offer the alias when its primary was replaced or unbound.
                !sequence.hide_in_which_key
                    && compiled
                        .lookup(&sequence.keys)
                        .and_then(|node| node.binding)
                        != Some(BindingId::Primary(index))
            }
        })
    }

    fn collect_bindings(
        &self,
        scopes: &[KeyScopeId],
        mode: ModeId,
        include: impl Fn(&CompiledContext, BindingId) -> bool,
    ) -> Vec<ResolvedBinding<'_>> {
        let compiled = self.compiled_context(scopes, mode);
        let mut bindings = Vec::new();
        compiled.for_each_binding(NodeId(0), &mut |id| {
            if include(&compiled, id) {
                bindings.push(self.binding(id));
            }
        });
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
            Some(binding) => KeyResolution::Command(self.binding(binding)),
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
            KeyResolution::Command(self.binding(binding))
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
                let primary = (&mapping.sequence.keys, BindingId::Primary(index));
                let alias = mapping
                    .sequence
                    .ctrl_alias
                    .as_ref()
                    .map(|keys| (keys, BindingId::CtrlAlias(index)));
                for (keys, binding) in std::iter::once(primary).chain(alias) {
                    if mapping.command.is_some() {
                        root.insert(keys, binding);
                    } else {
                        root.remove(keys);
                    }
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

    fn for_each_binding(&self, node: NodeId, visit: &mut impl FnMut(BindingId)) {
        let node = &self.nodes[node.0];
        if let Some(binding) = node.binding {
            visit(binding);
        }
        for child in node.children.values() {
            self.for_each_binding(*child, visit);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BindingId {
    Primary(usize),
    CtrlAlias(usize),
}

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
