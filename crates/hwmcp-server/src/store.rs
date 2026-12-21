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
    match written.and_then(|()| std::fs::rename(&partial, &path)) {
        Ok(()) => Ok(path),
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            Err(e)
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
