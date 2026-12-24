use std::{io::ErrorKind, path::Path};

use anyhow::{Context, Result, bail, ensure};
use steel_parser::{
    ast::ExprKind,
    interner::InternedString,
    tokens::{IntLiteral, NumberLiteral, RealLiteral, TokenType},
};
use toml::{Table, Value};
use zess_platform::{FileSystem, Platform};

mod modules;

pub(crate) fn bundled_config() -> Value {
    let mut config = helix_loader::config::default_lang_config();
    modules::apply_bundled(&mut config, include_str!("../../languages.w"))
        .expect("bundled Zess language configuration should be valid");
    config
}

pub(crate) fn load_user_config<T>(
    platform: &dyn Platform,
    filesystem: &dyn FileSystem,
    entry: Option<&Path>,
    load: impl FnOnce(Value) -> Result<T>,
) -> Result<T> {
    let mut config = bundled_config();
    let (path, source) = if let Some(path) = entry {
        let source = filesystem
            .read_to_string(path)
            .with_context(|| format!("read configuration {}", path.display()))?;
        (path.to_owned(), source)
    } else {
        let paths = platform.user_dirs()?.zess_init_files();
        let Some((path, source)) = paths
            .into_iter()
            .find_map(|path| match filesystem.read_to_string(&path) {
                Err(error) if error.kind() == ErrorKind::NotFound => None,
                result => Some(result.map(|source| (path, source))),
            })
            .transpose()?
        else {
            return load(config);
        };
        (path, source)
    };
    modules::apply(&mut config, filesystem, &path, &source)
        .and_then(|()| load(config))
        .with_context(|| format!("load language configuration {}", path.display()))
}

fn list(form: &ExprKind) -> Result<&[ExprKind]> {
    let list = form.list().context("expected a list")?;
    ensure!(!list.improper, "expected a proper list");
    Ok(&list.args)
}

fn call(form: &ExprKind) -> Result<(&str, &[ExprKind])> {
    let [head, rest @ ..] = list(form)? else {
        bail!("expected a nonempty declaration");
    };
    let head = head.atom_identifier().context("expected an identifier")?;
    Ok((head.resolve(), rest))
}

fn name(form: &ExprKind) -> Result<&str> {
    let name = form
        .string_literal()
        .or_else(|| form.atom_identifier().map(InternedString::resolve))
        .context("expected a string or symbol")?;
    ensure!(!name.is_empty(), "expected a nonempty name");
    Ok(name)
}

fn names(selector: &ExprKind) -> Result<Vec<&str>> {
    if selector.list().is_some() {
        let items = list(selector)?;
        ensure!(!items.is_empty(), "expected at least one name");
        ensure!(
            !matches!(
                items[0].atom_identifier().map(InternedString::resolve),
                Some("#%unquote" | "#%unquote-splicing" | "unquote")
            ),
            "language configuration requires literal names"
        );
        return items.iter().map(name).collect();
    }
    Ok(vec![name(selector)?])
}

fn field(form: &ExprKind) -> Result<(&str, &ExprKind)> {
    let [key, value] = list(form)? else {
        bail!("each setting requires a key and one value");
    };
    Ok((name(key)?, value))
}

fn apply_declaration(config: &mut Value, form: &ExprKind) -> Result<()> {
    let (kind, arguments) = call(form)?;
    let (selector, settings) = if kind == "use-grammars" {
        (None, arguments)
    } else {
        let (selector, settings) = arguments
            .split_first()
            .context("expected a configuration target")?;
        (Some(selector), settings)
    };
    ensure!(!settings.is_empty(), "configure requires settings");
    let fields = settings.iter().map(field).collect::<Result<Vec<_>>>()?;

    let Some(selector) = selector else {
        let mut selection = Table::new();
        for (key, expression) in fields {
            ensure!(matches!(key, "only" | "except"), "expected only or except");
            let value = literal(expression)?;
            ensure!(
                value.as_array().is_some_and(|values| values
                    .iter()
                    .all(|value| value.as_str().is_some_and(|name| !name.is_empty()))),
                "{key} expects an array of grammar names"
            );
            selection.insert(key.into(), value);
        }
        ensure!(
            selection.len() == 1,
            "use-grammars expects either only or except"
        );
        config["use-grammars"] = Value::Table(selection);
        return Ok(());
    };
    let file_types = fields.iter().any(|(key, _)| *key == "file-types");
    for name in names(selector)? {
        let entry = named_entry(config, kind, name, file_types)?;
        let previous_source = if kind == "grammar" {
            entry.remove("source")
        } else {
            None
        };
        for &(key, expression) in &fields {
            ensure!(key != "name", "set the name in the selector");
            if kind == "language" && matches!(key, "comment-token" | "comment-tokens") {
                entry.remove("comment-token");
                entry.remove("comment-tokens");
            }
            set_field(entry, key, expression)?;
        }
        if kind == "grammar" {
            merge_source(entry, previous_source)?;
        }
    }
    Ok(())
}

fn named_entry<'a>(
    config: &'a mut Value,
    kind: &str,
    name: &str,
    file_types: bool,
) -> Result<&'a mut Table> {
    let value = match kind {
        "language-server" => config[kind]
            .as_table_mut()
            .expect("Helix should provide a language-server table")
            .entry(name)
            .or_insert_with(|| Value::Table(Table::new())),
        "language" | "grammar" => {
            let entries = config[kind]
                .as_array_mut()
                .expect("Helix should provide language and grammar lists");
            let index = entries
                .iter()
                .position(|entry| entry["name"].as_str() == Some(name));

            // Helix lets the last matching extension win. Only explicit file-type
            // declarations should change the priority of an existing language.
            let index = if let Some(index) = index {
                if kind == "grammar" || file_types {
                    entries[index..].rotate_left(1);
                    entries.len() - 1
                } else {
                    index
                }
            } else {
                entries.push(Value::Table(Table::from_iter([(
                    "name".into(),
                    Value::String(name.into()),
                )])));
                entries.len() - 1
            };
            &mut entries[index]
        }
        _ => bail!("unknown configuration target {kind:?}"),
    };
    Ok(value
        .as_table_mut()
        .expect("Helix configuration entries should be tables"))
}

fn merge_source(entry: &mut Table, previous: Option<Value>) -> Result<()> {
    let source = entry
        .get_mut("source")
        .and_then(Value::as_table_mut)
        .context("expected grammar source options")?;
    let local = source.contains_key("path");
    ensure!(
        !source.is_empty()
            && source.keys().all(|key| if local {
                key == "path"
            } else {
                matches!(key.as_str(), "git" | "rev" | "subpath")
            }),
        "grammar source expects path or Git settings (git, rev, subpath)"
    );
    if let Some(Value::Table(previous)) = previous
        && previous.contains_key("path") == local
    {
        for (key, value) in previous {
            source.entry(key).or_insert(value);
        }
    }
    Ok(())
}

fn set_field(table: &mut Table, key: &str, expression: &ExprKind) -> Result<()> {
    let value = literal(expression).with_context(|| format!("setting {key:?}"))?;
    merge_field(table, key.to_owned(), value);
    Ok(())
}

fn merge_field(table: &mut Table, key: String, value: Value) {
    match (table.get_mut(&key), value) {
        (Some(Value::Table(current)), Value::Table(fields)) => {
            for (key, value) in fields {
                merge_field(current, key, value);
            }
        }
        (_, value) => {
            table.insert(key, value);
        }
    }
}

fn literal(form: &ExprKind) -> Result<Value> {
    if let ExprKind::Atom(atom) = form {
        return match &atom.syn.ty {
            TokenType::StringLiteral(text) => Ok(Value::String(text.resolve().into())),
            TokenType::BooleanLiteral(value) => Ok(Value::Boolean(*value)),
            TokenType::Number(number) => match number.resolve() {
                NumberLiteral::Real(RealLiteral::Int(IntLiteral::Small(n))) => {
                    Ok(Value::Integer(n as i64))
                }
                NumberLiteral::Real(RealLiteral::Int(IntLiteral::Big(n))) => {
                    Ok(Value::Integer(i64::try_from(*n)?))
                }
                NumberLiteral::Real(RealLiteral::Float(n)) if n.is_finite() => {
                    Ok(Value::Float(n.0))
                }
                _ => bail!("expected a finite decimal or integer"),
            },
            _ => bail!("expected a string, number or boolean"),
        };
    }

    let (head, items) = call(form)?;
    match head {
        "options" => {
            let mut table = Table::new();
            for item in items {
                let (key, expression) = field(item)?;
                set_field(&mut table, key, expression)?;
            }
            Ok(Value::Table(table))
        }
        "array" => Ok(Value::Array(
            items.iter().map(literal).collect::<Result<_>>()?,
        )),
        _ => bail!("only options and array are allowed in settings"),
    }
}
