use std::io::ErrorKind;

use anyhow::{Context, Result};
use zess_platform::{FileSystem, Platform};

pub(crate) fn bundled_config() -> toml::Value {
    helix_loader::merge_toml_values(
        helix_loader::config::default_lang_config(),
        toml::from_str(include_str!("../../languages.toml"))
            .expect("bundled Zess language configuration is valid"),
        3,
    )
}

pub(crate) fn load_user_config<T>(
    platform: &dyn Platform,
    filesystem: &dyn FileSystem,
    load: impl FnOnce(toml::Value) -> Result<T>,
) -> Result<T> {
    let path = platform
        .user_dirs()
        .context("locate Zess language configuration directory")?
        .zess_config_dir()
        .join("languages.toml");
    let bundled = bundled_config();
    let result = match filesystem.read_to_string(&path) {
        Ok(contents) => toml::from_str(&contents)
            .context("parse TOML")
            .and_then(|user| load(helix_loader::merge_toml_values(bundled, user, 3))),
        Err(error) if error.kind() == ErrorKind::NotFound => load(bundled),
        Err(error) => Err(error).context("read file"),
    };
    result.with_context(|| format!("load language configuration {}", path.display()))
}
