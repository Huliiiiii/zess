use std::{
    cell::{Ref, RefCell},
    fmt,
    num::NonZeroU32,
    rc::Rc,
};

use serde::{Deserialize, Serialize};
use string_interner::{StringInterner, backend::StringBackend, symbol::Symbol};

/// The open buffer kind name shared across processes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BufferKindName(String);

impl BufferKindName {
    pub const fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl From<String> for BufferKindName {
    fn from(name: String) -> Self {
        Self(name)
    }
}

impl From<&str> for BufferKindName {
    fn from(name: &str) -> Self {
        Self(name.to_owned())
    }
}

impl fmt::Display for BufferKindName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct IdentitySymbol(NonZeroU32);

impl IdentitySymbol {
    const fn reserved(id: u32) -> Self {
        Self(NonZeroU32::new(id).unwrap())
    }
}

impl Symbol for IdentitySymbol {
    fn try_from_usize(index: usize) -> Option<Self> {
        let id = u32::try_from(index).ok()?.checked_add(1)?;
        NonZeroU32::new(id).map(Self)
    }

    fn to_usize(self) -> usize {
        self.0.get() as usize - 1
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BufferKindId(IdentitySymbol);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ModeId(IdentitySymbol);

impl ModeId {
    pub const NORMAL: Self = Self(IdentitySymbol::reserved(1));
    pub const SELECT: Self = Self(IdentitySymbol::reserved(2));
    pub const INSERT: Self = Self(IdentitySymbol::reserved(3));
    pub const PROMPT: Self = Self(IdentitySymbol::reserved(4));
    pub const FILTER: Self = Self(IdentitySymbol::reserved(5));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct KeyScopeId(IdentitySymbol);

impl KeyScopeId {
    pub const FILTER_LIST: Self = Self(IdentitySymbol::reserved(6));
}

/// Extension IDs belong to this registry. Its reserved identities are shared
/// across registries, and cloned registries retain IDs across config reloads.
#[derive(Clone, Debug)]
pub struct IdentityRegistry(Rc<RefCell<StringInterner<StringBackend<IdentitySymbol>>>>);

impl Default for IdentityRegistry {
    fn default() -> Self {
        let mut names = StringInterner::new();
        for (id, name) in [
            (ModeId::NORMAL.0, "normal"),
            (ModeId::SELECT.0, "select"),
            (ModeId::INSERT.0, "insert"),
            (ModeId::PROMPT.0, "prompt"),
            (ModeId::FILTER.0, crate::ITEM_FILTER_MODE),
            (KeyScopeId::FILTER_LIST.0, crate::FILTER_LIST_KEY_SCOPE),
        ] {
            assert_eq!(names.get_or_intern(name), id);
        }
        Self(Rc::new(RefCell::new(names)))
    }
}

impl IdentityRegistry {
    pub fn intern_buffer_kind(&self, name: &str) -> BufferKindId {
        BufferKindId(self.0.borrow_mut().get_or_intern(name))
    }

    pub fn buffer_kind(&self, name: &str) -> Option<BufferKindId> {
        self.0.borrow().get(name).map(BufferKindId)
    }

    pub fn buffer_kind_name(&self, id: BufferKindId) -> Ref<'_, str> {
        Ref::map(self.0.borrow(), |names| names.resolve(id.0).unwrap())
    }

    pub fn intern_mode(&self, name: &str) -> ModeId {
        ModeId(self.0.borrow_mut().get_or_intern(name))
    }

    pub fn mode(&self, name: &str) -> Option<ModeId> {
        self.0.borrow().get(name).map(ModeId)
    }

    pub fn mode_name(&self, id: ModeId) -> Ref<'_, str> {
        Ref::map(self.0.borrow(), |names| names.resolve(id.0).unwrap())
    }

    pub fn intern_scope(&self, name: &str) -> KeyScopeId {
        KeyScopeId(self.0.borrow_mut().get_or_intern(name))
    }

    pub fn scope(&self, name: &str) -> Option<KeyScopeId> {
        self.0.borrow().get(name).map(KeyScopeId)
    }

    pub fn scope_name(&self, id: KeyScopeId) -> Ref<'_, str> {
        Ref::map(self.0.borrow(), |names| names.resolve(id.0).unwrap())
    }
}
