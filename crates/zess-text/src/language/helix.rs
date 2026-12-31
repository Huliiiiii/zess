use std::{
    collections::HashSet,
    ops::Range,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
};

use anyhow::{Context, Result, anyhow, ensure};
use helix_core::{
    ChangeSet, Language, Rope, RopeSlice,
    movement::{self, Direction},
    syntax::{Highlight, LanguageLoader, Loader, QueryMatchIterEvent, Syntax},
};
use zess_platform::{FileSystem, NativeFileSystem, NativePlatform, Platform};
use zess_plugin::OutlineSymbol;

use super::{
    SyntaxProvider,
    config::{bundled_config, load_user_config},
};

fn language_loader(config: toml::Value) -> Result<Loader> {
    let config = config.try_into().context("invalid language settings")?;
    Loader::new(config).context("invalid language file types")
}

#[derive(Default)]
struct HighlightScopes {
    names: Arc<Vec<String>>,
    locals_version: usize,
}

/// Loads Helix grammars and queries from the host runtime.
pub struct HelixSyntaxProvider {
    platform: Arc<dyn Platform>,
    filesystem: Arc<dyn FileSystem>,
    loader: Loader,
    locals_registered_at: Box<[OnceLock<Option<usize>>]>,
    scopes: Mutex<HighlightScopes>,
    configuration_error: Option<anyhow::Error>,
}

static SHARED: OnceLock<Arc<HelixSyntaxProvider>> = OnceLock::new();

impl Default for HelixSyntaxProvider {
    fn default() -> Self {
        Self::with_platform(Arc::new(NativePlatform), Arc::new(NativeFileSystem))
    }
}

impl HelixSyntaxProvider {
    /// Loads the host's language configuration, falling back to the bundled catalog on error.
    pub fn with_platform(platform: Arc<dyn Platform>, filesystem: Arc<dyn FileSystem>) -> Self {
        Self::with_config(platform, filesystem, None)
    }

    pub fn with_config(
        platform: Arc<dyn Platform>,
        filesystem: Arc<dyn FileSystem>,
        entry: Option<&Path>,
    ) -> Self {
        let (loader, configuration_error) = match load_user_config(
            platform.as_ref(),
            filesystem.as_ref(),
            entry,
            language_loader,
        ) {
            Ok(loader) => (loader, None),
            Err(error) => (
                language_loader(bundled_config()).expect("bundled language configuration is valid"),
                Some(error),
            ),
        };
        Self {
            platform,
            filesystem,
            locals_registered_at: loader.languages().map(|_| OnceLock::new()).collect(),
            loader,
            scopes: Mutex::default(),
            configuration_error,
        }
    }

    pub const fn configuration_error(&self) -> Option<&anyhow::Error> {
        self.configuration_error.as_ref()
    }

    /// Returns the language catalog shared by buffers on this host.
    pub fn shared() -> Arc<Self> {
        SHARED.get_or_init(|| Arc::new(Self::default())).clone()
    }

    /// Selects the local client's startup file before it creates any buffers.
    pub fn initialize_shared(entry: &Path) -> Result<()> {
        let provider = Self::with_config(
            Arc::new(NativePlatform),
            Arc::new(NativeFileSystem),
            Some(entry),
        );
        SHARED
            .set(Arc::new(provider))
            .map_err(|_| anyhow!("client language settings have already been loaded"))
    }

    pub(crate) fn language_for_filename(&self, filename: &Path) -> Option<Language> {
        self.loader.language_for_filename(filename)
    }

    fn initialize_runtime(&self) -> Result<()> {
        crate::runtime::initialize_with_platform(
            None,
            self.platform.as_ref(),
            self.filesystem.as_ref(),
        )
        .map(|_| ())
    }

    // Appending preserves highlight IDs while other buffers are being rendered.
    fn register_scopes(&self, language: Language) -> Option<usize> {
        *self.locals_registered_at[language.idx()].get_or_init(|| {
            let config = self.loader.get_config(language)?;
            let mut scopes = self.scopes.lock().unwrap();
            let mut has_locals = false;
            config.configure(|name| {
                has_locals |= name.starts_with("local.definition.");
                let index = scopes
                    .names
                    .iter()
                    .position(|scope| scope == name)
                    .unwrap_or_else(|| {
                        Arc::make_mut(&mut scopes.names).push(name.to_owned());
                        scopes.names.len() - 1
                    });
                Some(Highlight::new(u32::try_from(index).unwrap()))
            });
            has_locals.then(|| {
                scopes.locals_version += 1;
                scopes.locals_version
            })
        })
    }

    fn parse_tree(&self, rope: &Rope, language: Language) -> Result<Syntax> {
        Syntax::new(rope.slice(..), language, &self.loader)
            .map_err(|error| anyhow!(error))
            .with_context(|| format!("parse {} syntax tree", self.config(language).language_id))
    }

    fn register_injected_scopes(
        &self,
        syntax: &mut Syntax,
        rope: &Rope,
        locals_version: usize,
    ) -> Result<()> {
        let mut reparse = false;
        let mut visited = HashSet::new();
        let mut pending = Vec::new();
        let mut layer = syntax.layer(syntax.root_layer());
        loop {
            for injection in layer.injections_at_byte_idx(0) {
                if visited.insert(injection.layer) {
                    pending.push(injection.layer);
                }
            }
            let Some(next) = pending.pop() else {
                break;
            };
            layer = syntax.layer(next);
            // Local references are resolved during parsing, before injected languages
            // can be discovered. Reparse if this layer's locals were configured since
            // parsing began, even if another thread configured them.
            reparse |= self
                .register_scopes(layer.language)
                .is_some_and(|version| version > locals_version);
        }
        if reparse {
            *syntax = self.parse_tree(rope, syntax.root_language())?;
        }
        Ok(())
    }
}

impl SyntaxProvider for HelixSyntaxProvider {
    fn language_for_path(&self, path: &Path) -> Option<Language> {
        self.loader
            .language_for_filename(&helix_stdx::path::canonicalize(path))
    }

    fn language_for_name(&self, name: &str) -> Option<Language> {
        self.loader.language_for_name(name)
    }

    fn config(&self, language: Language) -> &helix_core::syntax::config::LanguageConfiguration {
        self.loader.language(language).config()
    }

    fn language_server(
        &self,
        name: &str,
    ) -> Option<&helix_core::syntax::config::LanguageServerConfiguration> {
        self.loader.language_server_configs().get(name)
    }

    fn has_outline(&self, language: Language) -> bool {
        self.initialize_runtime().is_ok() && self.loader.tag_query(language).is_some()
    }

    fn parse(&self, rope: &Rope, language: Language) -> Result<Syntax> {
        ensure!(
            u32::try_from(rope.len_bytes()).is_ok(),
            "document exceeds the maximum size supported by Helix syntax"
        );
        self.initialize_runtime()?;
        self.register_scopes(language);
        let locals_version = self.scopes.lock().unwrap().locals_version;
        let mut syntax = self.parse_tree(rope, language)?;
        self.register_injected_scopes(&mut syntax, rope, locals_version)?;
        Ok(syntax)
    }

    fn update(
        &self,
        syntax: &mut Syntax,
        old: &Rope,
        new: &Rope,
        changes: &ChangeSet,
    ) -> Result<()> {
        ensure!(
            u32::try_from(new.len_bytes()).is_ok(),
            "document exceeds the maximum size supported by Helix syntax"
        );
        let locals_version = self.scopes.lock().unwrap().locals_version;
        syntax
            .update(old.slice(..), new.slice(..), changes, &self.loader)
            .map_err(|error| anyhow!(error))
            .context("update syntax tree")?;
        self.register_injected_scopes(syntax, new, locals_version)
    }

    fn highlights(
        &self,
        syntax: &Syntax,
        rope: &Rope,
        range: Range<usize>,
    ) -> Vec<(Range<usize>, usize)> {
        let (Ok(start), Ok(end)) = (u32::try_from(range.start), u32::try_from(range.end)) else {
            return Vec::new();
        };
        let mut highlighter = syntax.highlighter(rope.slice(..), &self.loader, start..end);
        let mut position = range.start;
        let mut spans = Vec::new();
        while position < range.end {
            while highlighter.next_event_offset() as usize <= position {
                highlighter.advance();
            }
            let end = (highlighter.next_event_offset() as usize).min(range.end);
            if let Some(highlight) = highlighter.active_highlights().next_back() {
                spans.push((position..end, highlight.idx()));
            }
            position = end;
        }
        spans
    }

    fn outline(&self, syntax: &Syntax, rope: &Rope) -> Vec<OutlineSymbol> {
        let mut symbols = Vec::new();
        let mut tags = syntax.tags(rope.slice(..), &self.loader, ..);
        while let Some(event) = tags.next() {
            let QueryMatchIterEvent::Match(matched) = event else {
                continue;
            };
            let Some(query) = self.loader.tag_query(tags.current_language()) else {
                continue;
            };
            let mut definition = None;
            let mut name = None;
            for captured in &matched.nodes {
                let capture = query.query.capture_name(captured.capture);
                if capture.starts_with("definition.") {
                    definition = Some(&captured.node);
                } else if capture == "name" {
                    name = Some(&captured.node);
                }
            }
            let Some(definition) = definition else {
                continue;
            };
            let name = name.unwrap_or(definition);
            let byte = definition.start_byte() as usize;
            let line = rope.byte_to_line(byte);
            let mut depth = 0;
            let mut parent = definition.parent();
            while let Some(node) = parent {
                depth += 1;
                parent = node.parent();
            }
            symbols.push(OutlineSymbol {
                id: format!("{}:{byte}", definition.kind()),
                name: rope
                    .byte_slice(name.start_byte() as usize..name.end_byte() as usize)
                    .to_string(),
                kind: definition.kind().into(),
                line,
                column: byte - rope.line_to_byte(line),
                depth,
            });
        }
        symbols
    }

    fn move_to_text_object(
        &self,
        syntax: &Syntax,
        text: RopeSlice<'_>,
        range: helix_core::Range,
        capture: &str,
        direction: Direction,
        count: usize,
    ) -> helix_core::Range {
        movement::goto_treesitter_object(
            text,
            range,
            capture,
            direction,
            syntax,
            &self.loader,
            count,
        )
    }

    fn scopes(&self) -> Arc<Vec<String>> {
        Arc::clone(&self.scopes.lock().unwrap().names)
    }
}
