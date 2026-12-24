use zess_protocol::bindings::BindingCatalog;
use zess_ui::ThemeStyleLayer;

use super::{Session, Theme};

impl Session {
    pub fn binding_revision(&self) -> (u64, u64) {
        (
            self.generation,
            self.scripts
                .as_ref()
                .map_or(0, zess_script::ScriptRuntime::binding_revision),
        )
    }

    pub fn binding_catalog(&self) -> BindingCatalog {
        let Some(runtime) = &self.scripts else {
            return BindingCatalog::default();
        };
        let mut config = runtime.configuration();
        let mut catalog = config.bindings;
        catalog.themes = Theme::ALL
            .into_iter()
            .map(|theme| {
                let name = theme.name();
                let overrides = config.theme_overrides.remove(name);
                let (palette, terminal_blends) = theme.palette(overrides.as_ref());
                let layer = ThemeStyleLayer {
                    palette,
                    terminal_blends,
                    overrides: overrides.unwrap_or_default(),
                };
                (name.to_owned(), layer)
            })
            .collect();
        catalog
    }
}
