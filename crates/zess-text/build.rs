use std::{
    env,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use helix_loader::grammar::{self, GrammarConfiguration};

fn collect(directory: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            collect(&path, files);
        } else {
            files.push(path);
        }
    }
}

fn build_query_installer(manifest: &Path, output: &Path, queries: &[PathBuf]) {
    let mut resources = String::from("&[\n");
    for path in queries {
        let relative = path.strip_prefix(manifest).unwrap().to_str().unwrap();
        writeln!(
            resources,
            "({relative:?}, include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/\", {relative:?}))),"
        )
        .expect("writing a query installer entry to a String should succeed");
    }
    resources.push_str("]\n");
    fs::write(output.join("queries.rs"), resources).unwrap();
}

fn build_runtime(manifest: &Path, runtime: &Path, queries: &[PathBuf]) {
    let languages = helix_loader::config::default_lang_config();
    let rust: GrammarConfiguration = languages["grammar"]
        .as_array()
        .unwrap()
        .iter()
        .find(|grammar| grammar["name"].as_str() == Some("rust"))
        .expect("the default language configuration must define the Rust grammar")
        .clone()
        .try_into()
        .expect("invalid Rust grammar configuration");
    helix_loader::initialize_runtime_dirs(vec![runtime.to_owned()]).unwrap();
    grammar::fetch_grammar_source(rust.clone()).expect("failed to fetch the pinned Rust grammar");
    let target = env::var("TARGET").unwrap();
    grammar::build_grammar_library(rust, Some(&target)).expect("failed to build the Rust grammar");
    fs::copy(
        runtime.join("grammars/sources/rust/LICENSE"),
        runtime.join("grammars/LICENSE-rust"),
    )
    .expect("failed to copy the Rust grammar license");

    for path in queries {
        let relative = path.strip_prefix(manifest).unwrap();
        if relative.starts_with("queries/rust")
            || relative == Path::new("queries/LICENSE")
            || relative == Path::new("queries/NOTICE")
        {
            let destination = runtime.join(relative);
            fs::create_dir_all(destination.parent().unwrap()).unwrap();
            fs::copy(path, &destination).unwrap();
        }
    }
}

fn main() {
    println!("cargo:rerun-if-changed=queries");
    println!("cargo:rerun-if-env-changed=ZESS_DISABLE_AUTO_GRAMMAR_BUILD");
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let mut queries = Vec::new();
    collect(&manifest.join("queries"), &mut queries);
    queries.sort();
    build_query_installer(&manifest, &output, &queries);

    if env::var_os("ZESS_DISABLE_AUTO_GRAMMAR_BUILD").is_none() {
        let runtime = output.join("runtime");
        build_runtime(&manifest, &runtime, &queries);
        println!("cargo:rustc-env=ZESS_CARGO_RUNTIME={}", runtime.display());
    }
}
