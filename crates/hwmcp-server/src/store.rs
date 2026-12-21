//! Where the server keeps files, and how it writes them.
//!
//! Captures and the bench file belong to one user. They go under that user's
//! own directories, never a place every account on the computer can write to:
//! there, someone else could put a link where a file is about to be written,
//! or a bench file whose addresses would be trusted.

use std::io::Write;
use std::path::{Path, PathBuf};

fn var(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// This user's directory for settings. Without one (no home directory), a
/// folder in the working directory: visible and wrong rather than shared.
pub fn config_dir() -> PathBuf {
    let base = if cfg!(windows) {
        var("APPDATA")
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|home| home.join("Library").join("Application Support"))
    } else {
        var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|home| home.join(".config")))
    };
    base.map_or_else(|| PathBuf::from(".hardware-mcp"), |dir| dir.join("hardware-mcp"))
}

/// This user's directory for saved captures, sweeps, screenshots and snapshots.
pub fn data_dir() -> PathBuf {
    let base = if cfg!(windows) {
        var("LOCALAPPDATA").or_else(|| var("APPDATA"))
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|home| home.join("Library").join("Application Support"))
    } else {
        var("XDG_DATA_HOME").or_else(|| var("HOME").map(|home| home.join(".local").join("share")))
    };
    base.map_or_else(|| PathBuf::from(".hardware-mcp"), |dir| dir.join("hardware-mcp"))
        .join("data")
}

/// Where saved files go and how much of them is kept.
#[derive(Debug, Clone)]
pub struct Saved {
    pub dir: PathBuf,
    /// The most bytes of saved files to keep; the oldest go first. 0 keeps everything.
    pub limit_bytes: u64,
}

/// How much saved data is kept unless the operator says otherwise.
pub const DEFAULT_LIMIT_MB: u64 = 1024;
/// The most saved files that are kept, whatever their size, unless everything is kept.
pub const MAX_FILES: usize = 5000;

/// Remove the oldest files the server saved until what is left fits the limits.
/// `ours` says which names are the server's own; nothing else is touched, and the
/// newest file always stays. Names start with the time they were saved, so the
/// order of names is the order of age. Returns how many were removed.
pub fn prune(dir: &Path, limit_bytes: u64, max_files: usize, ours: impl Fn(&str) -> bool) -> usize {
    if limit_bytes == 0 {
        return 0;
    }
    let mut files: Vec<(String, u64)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            // `DirEntry::metadata` does not follow links: a link is not a saved file.
            let size = entry.metadata().ok().filter(std::fs::Metadata::is_file)?.len();
            let name = entry.file_name().into_string().ok()?;
            ours(&name).then_some((name, size))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let (mut kept_bytes, mut removed) = (0u64, 0);
    for (position, (name, size)) in files.iter().enumerate() {
        kept_bytes = kept_bytes.saturating_add(*size);
        let over = kept_bytes > limit_bytes || position >= max_files;
        if position > 0 && over && std::fs::remove_file(dir.join(name)).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Make sure `dir` exists as a directory only its owner can change. A new
/// one is created private; an existing one that others can write to, or that
/// is a link, is refused.
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    let refuse = |why: &str| std::io::Error::other(format!("{} {why}", dir.display()));
    match std::fs::symlink_metadata(dir) {
        Ok(found) if found.file_type().is_symlink() => Err(refuse(
            "is a link; name the directory it points to with --data-dir instead",
        )),
        Ok(found) if !found.is_dir() => Err(refuse("is not a directory")),
        Ok(found) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if found.permissions().mode() & 0o022 != 0 {
                    return Err(refuse(
                        "can be written to by other users; use a directory of your own (chmod go-w)",
                    ));
                }
            }
            let _ = found;
            Ok(())
        }
        Err(_) => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(dir)
        }
    }
}

/// Write `name` in `dir` without following a link at that name: the bytes go
/// to a new file that must not exist yet, which then takes the name.
pub fn write_private(dir: &Path, name: &str, contents: &[u8]) -> std::io::Result<PathBuf> {
    private_dir(dir)?;
    let partial = dir.join(format!(".{name}.partial"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&partial).and_then(|mut file| {
        file.write_all(contents)?;
        file.sync_all()
    });
    let path = dir.join(name);
    match written.and_then(|()| replace(&partial, &path)) {
        Ok(()) => Ok(path),
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            Err(e)
        }
    }
}

/// Put `from` in the place of `to`. Windows refuses while another program has `to` open, which a
/// reader does for a moment; that is waited out for up to a second.
pub fn replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = if cfg!(windows) { 100 } else { 1 };
    loop {
        tries -= 1;
        match std::fs::rename(from, to) {
            Err(e) if tries > 0 && e.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            done => return done,
        }
    }
}

/// Read a regular file by name; a link is not followed.
pub fn read_plain(dir: &Path, name: &str, limit: u64) -> std::io::Result<Result<Vec<u8>, u64>> {
    let path = dir.join(name);
    let found = std::fs::symlink_metadata(&path)?;
    if !found.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    if found.len() > limit {
        return Ok(Err(found.len()));
    }
    std::fs::read(&path).map(Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hwmcp-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn defaults_are_the_users_own_directories() {
        for dir in [config_dir(), data_dir()] {
            assert!(!dir.starts_with(std::env::temp_dir()), "{}", dir.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_new_directory_and_its_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("private").join("deep").join("data");
        let path = write_private(&dir, "capture.csv", b"1,2\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"1,2\n");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
        assert!(!dir.join(".capture.csv.partial").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_where_a_file_will_be_written_is_replaced_not_followed() {
        let dir = scratch("link");
        private_dir(&dir).unwrap();
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"keep me").unwrap();
        // Someone guessed the next file name, and the name of the partial file.
        std::os::unix::fs::symlink(&victim, dir.join("capture.csv")).unwrap();
        write_private(&dir, "capture.csv", b"new").unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
        assert!(std::fs::symlink_metadata(dir.join("capture.csv"))
            .unwrap()
            .is_file());

        std::os::unix::fs::symlink(&victim, dir.join(".next.csv.partial")).unwrap();
        assert!(write_private(&dir, "next.csv", b"new").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
    }

    #[cfg(unix)]
    #[test]
    fn a_shared_or_linked_directory_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let shared = scratch("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
        let refused = write_private(&shared, "a.csv", b"x").unwrap_err().to_string();
        assert!(refused.contains("other users"), "{refused}");

        let real = scratch("real");
        private_dir(&real).unwrap();
        let link = scratch("linked");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(write_private(&link, "a.csv", b"x")
            .unwrap_err()
            .to_string()
            .contains("link"));
        assert!(std::fs::read_dir(&real).unwrap().next().is_none());
    }

    #[test]
    fn the_oldest_saved_files_make_room_for_new_ones() {
        let dir = scratch("prune");
        let ours = |name: &str| name.as_bytes()[0].is_ascii_digit();
        for n in 1..=6 {
            write_private(&dir, &format!("170000000{n}-000-scope-capture.csv"), &[0u8; 100]).unwrap();
        }
        std::fs::write(dir.join("notes.txt"), vec![0u8; 1000]).unwrap();
        let names = |dir: &Path| {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        // Everything is kept when asked.
        assert_eq!(prune(&dir, 0, 2, ours), 0);
        // Room for three files' worth: the three newest stay, and so does what is not ours.
        assert_eq!(prune(&dir, 350, MAX_FILES, ours), 3);
        assert_eq!(
            names(&dir),
            [
                "1700000004-000-scope-capture.csv",
                "1700000005-000-scope-capture.csv",
                "1700000006-000-scope-capture.csv",
                "notes.txt"
            ]
        );
        // A count limit works alone, and the newest file stays even when it is over the limit.
        assert_eq!(prune(&dir, u64::MAX, 2, ours), 1);
        assert_eq!(prune(&dir, 10, MAX_FILES, ours), 1);
        assert_eq!(names(&dir), ["1700000006-000-scope-capture.csv", "notes.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn reading_does_not_follow_a_link() {
        let dir = scratch("read");
        write_private(&dir, "a.csv", b"data").unwrap();
        let secret = scratch("secret.txt");
        std::fs::write(&secret, b"secret").unwrap();
        std::os::unix::fs::symlink(&secret, dir.join("b.csv")).unwrap();
        assert_eq!(read_plain(&dir, "a.csv", 100).unwrap().unwrap(), b"data");
        assert!(read_plain(&dir, "b.csv", 100).is_err());
        assert_eq!(read_plain(&dir, "a.csv", 3).unwrap().unwrap_err(), 4);
    }
}
