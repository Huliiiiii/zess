use std::path::PathBuf;

use steel::{SteelVal, rvals::Result, steel_vm::engine::Engine};

/// Compiles a program using Steel's native module resolution and source locations.
pub(super) fn compile_and_run(
    engine: &mut Engine,
    source: String,
    path: Option<PathBuf>,
) -> Result<Vec<SteelVal>> {
    if let Some(path) = path {
        engine.compile_and_run_raw_program_with_path(source, path)
    } else {
        engine.compile_and_run_raw_program(source)
    }
}
