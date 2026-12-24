use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use zess_platform::FileSystem;

pub const STANDARD_MODULES: [(&str, &str); 7] = [
    (
        "zess/buffer",
        include_str!("../../../plugins/zess/buffer.w"),
    ),
    ("zess/keys", include_str!("../../../plugins/zess/keys.w")),
    ("zess/state", include_str!("../../../plugins/zess/state.w")),
    ("zess/ui", include_str!("../../../plugins/zess/ui.w")),
    (
        "zess/config",
        include_str!("../../../plugins/zess/config.w"),
    ),
    (
        "zess/status-layout",
        include_str!("../../../plugins/zess/status-layout.w"),
    ),
    (
        "zess/status",
        include_str!("../../../plugins/zess/status.w"),
    ),
];

/// Resolve the same extensionless module names for Steel and the language loader.
pub fn module_paths(filesystem: &dyn FileSystem, root: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let mut modules = BTreeMap::new();
    collect_modules(filesystem, root, root, &mut modules)?;
    Ok(modules)
}

fn collect_modules(
    filesystem: &dyn FileSystem,
    root: &Path,
    directory: &Path,
    modules: &mut BTreeMap<String, PathBuf>,
) -> Result<()> {
    let mut entries = filesystem
        .read_dir(directory)
        .with_context(|| format!("read module directory {}", directory.display()))?;
    entries.sort_by_key(zess_platform::DirectoryEntry::file_name);
    for entry in entries {
        if entry.file_type.is_dir() {
            collect_modules(filesystem, root, &entry.path, modules)?;
        } else if entry.file_type.is_file()
            && entry.path.extension().is_some_and(|extension| {
                extension == "wisp" || extension == "w" || extension == "scm"
            })
        {
            let path = entry.path;
            let name = path
                .strip_prefix(root)?
                .with_extension("")
                .to_string_lossy()
                .replace('\\', "/");
            if let Some(previous) = modules.get(&name) {
                ensure!(
                    filesystem.read(previous)? == filesystem.read(&path)?,
                    "duplicate module {name}: {} conflicts with {}",
                    previous.display(),
                    path.display()
                );
            } else {
                modules.insert(name, path);
            }
        }
    }
    Ok(())
}
