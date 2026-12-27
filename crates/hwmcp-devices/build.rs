//! Finds the device folders, so that adding one edits no list.
//!
//! Every folder `src/devices/<name>/` with a `mod.rs` becomes a module, and its
//! `ADAPTER` joins `ADAPTERS`.

use std::fmt::Write;
use std::path::{Path, PathBuf};

fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let devices = root.join("src/devices");
    println!("cargo::rerun-if-changed={}", devices.display());

    let mut names: Vec<String> = std::fs::read_dir(&devices)
        .unwrap_or_else(|e| panic!("{}: {e}", devices.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("mod.rs").is_file())
        .map(|path| name(&path))
        .collect();
    // The order of a directory listing is up to the file system.
    names.sort();

    let mut code = String::new();
    for name in &names {
        let file = devices.join(name).join("mod.rs");
        writeln!(
            code,
            "#[path = {:?}]\npub mod {name};",
            file.display().to_string()
        )
        .unwrap();
    }
    writeln!(code, "/// Every adapter, sorted by folder name.").unwrap();
    writeln!(code, "pub static ADAPTERS: &[&dyn Adapter] = &[").unwrap();
    for name in &names {
        writeln!(code, "    &{name}::ADAPTER,").unwrap();
    }
    writeln!(code, "];").unwrap();
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("devices.rs");
    std::fs::write(out, code).unwrap();
}

fn name(path: &Path) -> String {
    let name = path.file_name().unwrap().to_str().unwrap_or_default().to_string();
    let valid = name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    assert!(
        valid,
        "{}: a device folder is named with a-z, 0-9 and _, starting with a letter",
        path.display()
    );
    name
}
