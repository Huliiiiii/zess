use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use steel_parser::{ast::ExprKind, interner::InternedString, parser::Parser};
use toml::Value;
use zess_platform::FileSystem;
use zess_wisp::modules::{STANDARD_MODULES, module_paths};

use super::{apply_declaration, call};

#[derive(Default)]
struct Module<'a> {
    imports: Vec<&'a str>,
    declarations: Vec<&'a ExprKind>,
}

impl<'a> Module<'a> {
    fn collect(&mut self, forms: &'a [ExprKind]) -> Result<()> {
        for form in forms {
            let Some(list) = form.list() else { continue };
            if list.is_require() {
                for spec in &list.args[1..] {
                    self.imports.push(module_name(spec)?);
                }
            } else if list.is_begin() {
                self.collect(&list.args[1..])?;
            } else if list
                .first_ident()
                .is_some_and(|head| head.resolve() == "configure")
            {
                for section in &list.args[1..] {
                    if language_section(section) {
                        self.declarations.push(section);
                    } else {
                        reject_nested_declarations(section)?;
                    }
                }
            } else {
                reject_nested_declarations(form)?;
            }
        }
        Ok(())
    }

    fn apply(&self, config: &mut Value) -> Result<()> {
        for (index, declaration) in self.declarations.iter().enumerate() {
            apply_declaration(config, declaration)
                .with_context(|| format!("language declaration {}", index + 1))?;
        }
        Ok(())
    }
}

fn language_section(section: &ExprKind) -> bool {
    matches!(
        section
            .list()
            .and_then(|list| list.first_ident())
            .map(InternedString::resolve),
        Some("language" | "language-server" | "grammar" | "use-grammars")
    )
}

fn reject_nested_declarations(form: &ExprKind) -> Result<()> {
    let Some(list) = form.list() else {
        return Ok(());
    };
    if list.is_quote() {
        return Ok(());
    }
    if list
        .first_ident()
        .is_some_and(|head| head.resolve() == "configure")
    {
        ensure!(
            !list.args[1..].iter().any(language_section),
            "language settings require a top-level configure block"
        );
    }
    for child in &list.args {
        reject_nested_declarations(child)?;
    }
    Ok(())
}

fn module_name(spec: &ExprKind) -> Result<&str> {
    if let Some(name) = spec.string_literal() {
        return Ok(name);
    }
    match call(spec)? {
        ("only-in", [module, ..]) | ("prefix-in", [_, module]) | ("for-syntax", [module]) => {
            module_name(module)
        }
        _ => bail!("expected a module name in require"),
    }
}

fn parse_script(path: &Path, source: &str) -> Result<Vec<ExprKind>> {
    if path.extension().is_some_and(|ext| ext == "scm") {
        parse_scheme(source)
    } else {
        parse_scheme(&zess_wisp::read(source)?)
    }
}

fn parse_scheme(source: &str) -> Result<Vec<ExprKind>> {
    Parser::parse_without_lowering(source)
        .map_err(|error| anyhow::anyhow!("parse configuration: {error}"))
}

pub(super) fn apply_bundled(config: &mut Value, source: &str) -> Result<()> {
    let forms = parse_scheme(&zess_wisp::read(source)?)?;
    let mut module = Module::default();
    module.collect(&forms)?;
    module.apply(config)
}

enum State {
    Loading,
    Loaded,
}

#[derive(Clone, Copy)]
enum Origin<'a> {
    Registered { name: &'a str, path: &'a Path },
    File(&'a Path),
}

impl<'a> Origin<'a> {
    fn id(self) -> &'a Path {
        match self {
            Self::Registered { name, .. } => Path::new(name),
            Self::File(path) => path,
        }
    }
}

struct Loader<'a> {
    filesystem: &'a dyn FileSystem,
    root: &'a Path,
    paths: Option<BTreeMap<String, PathBuf>>,
    states: BTreeMap<PathBuf, State>,
}

impl Loader<'_> {
    fn load(&mut self, config: &mut Value, origin: Origin<'_>, forms: &[ExprKind]) -> Result<()> {
        self.states.insert(origin.id().to_owned(), State::Loading);
        let mut module = Module::default();
        module.collect(forms)?;

        // Steel initializes named modules before filesystem imports and before
        // the importing module's own top-level expressions.
        let mut files = Vec::new();
        for &name in &module.imports {
            if steel::compiler::modules::BUILT_INS
                .iter()
                .chain(&STANDARD_MODULES)
                .any(|(builtin, _)| *builtin == name)
            {
                continue;
            }
            if self.paths.is_none() {
                self.paths = Some(module_paths(self.filesystem, self.root)?);
            }
            if let Some(path) = self
                .paths
                .as_ref()
                .and_then(|paths| paths.get(name))
                .cloned()
            {
                self.require(config, Origin::Registered { name, path: &path })?;
            } else {
                files.push(
                    self.resolve_file(origin, name)
                        .with_context(|| format!("resolve required module {name:?}"))?,
                );
            }
        }
        for file in files {
            self.require(config, Origin::File(&file))?;
        }
        module.apply(config)?;
        self.states.insert(origin.id().to_owned(), State::Loaded);
        Ok(())
    }

    fn resolve_file(&self, origin: Origin<'_>, name: &str) -> Result<PathBuf> {
        let mut path = origin.id().to_owned();
        if self
            .filesystem
            .metadata(&path)
            .is_ok_and(|meta| meta.is_file())
        {
            path.pop();
        }
        path.push(name);
        if self.filesystem.metadata(&path).is_err() {
            let home =
                steel::compiler::modules::steel_home().map(|path| PathBuf::from(path).join("cogs"));
            let search_dirs = match origin {
                Origin::File(_) => steel::compiler::modules::steel_search_dirs(),
                Origin::Registered { .. } => Vec::new(),
            };
            if let Some(found) = home
                .into_iter()
                .chain(search_dirs)
                .map(|dir| dir.join(name))
                .find(|candidate| self.filesystem.metadata(candidate).is_ok())
            {
                path = found;
            }
        }
        Ok(self.filesystem.canonicalize(&path)?)
    }

    fn require(&mut self, config: &mut Value, origin: Origin<'_>) -> Result<()> {
        match self.states.get(origin.id()) {
            Some(State::Loaded) => return Ok(()),
            Some(State::Loading) => bail!("cyclic require of {}", origin.id().display()),
            None => {}
        }
        let path = match origin {
            Origin::Registered { path, .. } | Origin::File(path) => path,
        };
        let source = self
            .filesystem
            .read_to_string(path)
            .with_context(|| format!("read module {}", path.display()))?;

        // Zess translates registered modules. Steel reads file imports as Scheme.
        let forms = match origin {
            Origin::Registered { .. } => parse_script(path, &source),
            Origin::File(_) => parse_scheme(&source),
        }
        .with_context(|| format!("parse module {}", path.display()))?;
        self.load(config, origin, &forms)
            .with_context(|| format!("require {}", path.display()))
    }
}

pub(super) fn apply(
    config: &mut Value,
    filesystem: &dyn FileSystem,
    path: &Path,
    source: &str,
) -> Result<()> {
    let mut loader = Loader {
        filesystem,
        root: path.parent().context("configuration has no directory")?,
        paths: None,
        states: BTreeMap::new(),
    };
    let entry = filesystem.canonicalize(path)?;
    let forms = parse_script(&entry, source)?;
    loader.load(config, Origin::File(&entry), &forms)
}
