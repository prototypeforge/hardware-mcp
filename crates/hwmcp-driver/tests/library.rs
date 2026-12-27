//! Checks over the whole driver library in `drivers/`. New descriptors are
//! picked up automatically; these tests fail until they are valid and built in.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use hwmcp_core::Identity;
use hwmcp_driver::{Driver, Registry, Status};

fn library_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../drivers")
}

fn descriptor_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            descriptor_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "toml") {
            out.push(path);
        }
    }
}

fn library() -> Vec<(PathBuf, Driver)> {
    let mut files = Vec::new();
    descriptor_files(&library_dir(), &mut files);
    files.sort();
    assert!(!files.is_empty());
    files
        .into_iter()
        .map(|path| {
            let source = std::fs::read_to_string(&path).unwrap();
            let driver =
                Driver::from_toml(&source, &path.display().to_string()).unwrap_or_else(|e| panic!("{e}"));
            (path, driver)
        })
        .collect()
}

#[test]
fn every_descriptor_is_compiled_into_the_binary() {
    let on_disk: BTreeSet<String> = library().into_iter().map(|(_, d)| d.id).collect();
    let builtin: BTreeSet<String> = Registry::builtin()
        .unwrap()
        .drivers()
        .iter()
        .map(|d| d.id.clone())
        .collect();
    assert_eq!(
        on_disk, builtin,
        "the build script compiles in every descriptor below drivers/"
    );
}

/// `docs/devices/<id>.md` begins with the driver's row of the README's support table.
#[test]
fn every_driver_for_real_hardware_has_its_page() {
    let pages = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/devices");
    let mut expected = BTreeSet::new();
    for (_, driver) in library() {
        if driver.fallback || driver.status == Status::Simulated {
            continue;
        }
        let page = pages.join(format!("{}.md", driver.id));
        let text = std::fs::read_to_string(&page).unwrap_or_else(|e| panic!("{}: {e}", page.display()));
        let row = text
            .lines()
            .find(|line| line.starts_with(&format!("| `{}` |", driver.id)))
            .unwrap_or_else(|| panic!("{}: no row for the support table", page.display()));
        let status = format!("**{}**", driver.status.name().replace('_', " "));
        assert!(
            row.split(" | ")
                .nth(2)
                .is_some_and(|cell| cell.starts_with(&status)),
            "{}: the status in the row must begin with {status}, as the descriptor says",
            driver.id
        );
        assert_eq!(
            text.lines().any(|line| line == "## Tested on hardware"),
            driver.status != Status::Untested,
            "{}: a page says what was \"Tested on hardware\" if anything was, and only then",
            driver.id
        );
        expected.insert(page.file_name().unwrap().to_owned());
    }
    let present: BTreeSet<_> = std::fs::read_dir(&pages)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(present, expected, "one page per driver in docs/devices");
}

#[test]
fn ids_are_unique_and_match_the_vendor_folder() {
    let mut seen = BTreeSet::new();
    for (path, driver) in library() {
        assert!(
            seen.insert(driver.id.clone()),
            "duplicate driver id {}",
            driver.id
        );
        let vendor = path.parent().unwrap().file_name().unwrap().to_str().unwrap();
        assert!(
            driver.id.starts_with(&format!("{vendor}.")),
            "{}: id {:?} should start with \"{vendor}.\"",
            path.display(),
            driver.id
        );
        let valid = driver
            .id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c));
        assert!(valid, "driver id {:?} must be lowercase ascii", driver.id);
    }
}

#[test]
fn exactly_one_fallback_driver() {
    let fallbacks: Vec<_> = library()
        .into_iter()
        .filter(|(_, d)| d.fallback)
        .map(|(_, d)| d.id)
        .collect();
    assert_eq!(fallbacks, ["generic.scpi"]);
}

#[test]
fn every_example_identity_resolves_to_its_own_driver() {
    // Guards against two drivers claiming the same instrument.
    let registry = Registry::builtin().unwrap();
    for (_, driver) in library() {
        for example in &driver.idn_examples {
            let identity = Identity::parse_idn(example).unwrap();
            // Instruments are only ever matched against drivers for the protocol they speak.
            let claimants: Vec<String> = registry
                .speaking(driver.protocol)
                .iter()
                .filter(|d| !d.fallback && d.matches(&identity))
                .map(|d| d.id.clone())
                .collect();
            let expected = if driver.fallback {
                vec![]
            } else {
                vec![driver.id.clone()]
            };
            assert_eq!(claimants, expected, "{example:?}");
            if driver.protocol == hwmcp_driver::Protocol::Scpi {
                let found = registry.find(&identity).unwrap();
                assert_eq!(found.id, driver.id, "{example:?} is claimed by {}", found.id);
            }
        }
    }
}

#[test]
fn measure_capabilities_are_documented_and_named_consistently() {
    for (_, driver) in library() {
        for measure in &driver.measures {
            let named = measure
                .quantity
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            assert!(
                named,
                "{}: quantity {:?} must be snake_case",
                driver.id, measure.quantity
            );
            assert!(
                !measure.doc.is_empty(),
                "{}: {} needs a doc string",
                driver.id,
                measure.quantity
            );
        }
    }
}

#[test]
fn load_dir_reads_nested_folders_and_overrides_builtins() {
    let mut registry = Registry::builtin().unwrap();
    let before = registry.drivers().len();
    assert_eq!(registry.load_dir(&library_dir()).unwrap(), before);
    assert_eq!(
        registry.drivers().len(),
        before,
        "same ids replace, not duplicate"
    );
}

#[test]
fn load_dir_reports_the_broken_file() {
    let dir = std::env::temp_dir().join(format!("hwmcp-driver-test-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("acme")).unwrap();
    std::fs::write(dir.join("acme/broken.toml"), "[driver]\nid = 1\n").unwrap();
    std::fs::write(dir.join("notes.txt"), "not a descriptor").unwrap();

    let error = Registry::default().load_dir(&dir).unwrap_err().to_string();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(error.contains("broken.toml"), "{error}");

    assert!(Registry::default()
        .load_dir(Path::new("/nonexistent/hwmcp"))
        .is_err());
}
