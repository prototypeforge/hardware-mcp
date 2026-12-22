//! Compiles every descriptor below `drivers/` into the library, so that adding
//! one edits no list.

use std::fmt::Write;
use std::path::{Path, PathBuf};

fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let drivers = root.join("../../drivers");
    println!("cargo::rerun-if-changed={}", drivers.display());

    let mut files = Vec::new();
    collect(&drivers, &mut files);
    // The order of a directory listing is up to the file system.
    files.sort();
    assert!(!files.is_empty(), "no descriptors in {}", drivers.display());

    let mut code = String::from("const BUILTIN: &[(&str, &str)] = &[\n");
    for file in &files {
        let short: Vec<_> = file
            .strip_prefix(&drivers)
            .unwrap()
            .iter()
            .map(|part| part.to_str().expect("descriptor paths are plain text"))
            .collect();
        let full = file.canonicalize().unwrap();
        writeln!(
            code,
            "    ({:?}, include_str!({:?})),",
            short.join("/"),
            full.to_str().unwrap()
        )
        .unwrap();
    }
    code.push_str("];\n");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("library.rs");
    std::fs::write(out, code).unwrap();
}

fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(&path, files);
        } else if path.extension().is_some_and(|e| e == "toml") {
            files.push(path);
        }
    }
}
