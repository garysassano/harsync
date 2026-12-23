//! Crash-safe file writes shared by every subsystem.
//!
//! A write goes to a temporary sibling that is synced and then renamed over the
//! destination, so a reader sees either the old content or the new one.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::{Code, Coded};

/// Who may read a file that a write creates.
///
/// Neither variant touches the permissions of a directory that already exists,
/// because most destinations sit in directories harsync does not own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Always `0600`, with missing parent directories created `0700`: state,
    /// caches, journals and backups.
    Private,
    /// Keeps an existing file's permissions; a new file is `0600`, because it may
    /// hold credentials. Missing parent directories follow the umask: native MCP
    /// configs.
    Preserve,
    /// Keeps an existing file's permissions; a new file follows the umask: files
    /// meant to be read or tracked, such as `harsync.lock`.
    Shared,
}

/// Atomically replaces `path` with `bytes`.
///
/// Refuses with [`Code::Conflict`] when `path` exists and is not a regular file,
/// so a symlink is never silently turned into a file.
pub fn atomic_write(path: &Path, bytes: &[u8], access: Access) -> anyhow::Result<()> {
    let existing = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Some(meta.permissions()),
        Ok(_) => {
            return Err(anyhow::Error::new(
                Coded::new(
                    Code::Conflict,
                    format!("refusing to overwrite non-regular file {}", path.display()),
                )
                .with("path", path.display().to_string()),
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err).with_context(|| format!("inspecting {}", path.display())),
    };

    let parent = match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        None => anyhow::bail!("path {} has no parent directory", path.display()),
    };
    create_dirs(parent, access == Access::Private)?;

    let (tmp_path, mut file) = create_temp_sibling(path, parent, access != Access::Shared)?;
    let written = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        if access != Access::Private
            && let Some(permissions) = existing
        {
            file.set_permissions(permissions)?;
        }
        file.sync_all()
    })();
    drop(file);

    if let Err(err) = written.and_then(|()| fs::rename(&tmp_path, path)) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("writing {}", path.display()));
    }

    // Make the rename itself durable. Not every filesystem allows this, and the
    // content is already in place, so a failure is not an error.
    #[cfg(unix)]
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Creates `dir` and its missing ancestors, readable by the owner alone when
/// `private`. Existing directories are left as they are.
pub fn create_dirs(dir: &Path, private: bool) -> anyhow::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    #[cfg(not(unix))]
    let _ = private;
    builder
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

fn create_temp_sibling(
    path: &Path,
    parent: &Path,
    private: bool,
) -> anyhow::Result<(PathBuf, File)> {
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let pid = std::process::id();
    for attempt in 0..64u32 {
        let candidate = parent.join(format!(".{base}.harsync-tmp-{pid}-{attempt}"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        match options.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("creating temp file {}", candidate.display()));
            }
        }
    }
    anyhow::bail!(
        "could not allocate a temporary file beside {}",
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn existing_directories_and_shared_files_keep_their_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("tree");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

        for access in [Access::Private, Access::Preserve, Access::Shared] {
            let path = dir.join(format!("{access:?}"));
            fs::write(&path, "old").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
            atomic_write(&path, b"new", access).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "new");
            let want = if access == Access::Private {
                0o600
            } else {
                0o640
            };
            assert_eq!(mode(&path), want, "{access:?}");
            assert_eq!(mode(&dir), 0o755, "{access:?} changed the directory");
        }
    }

    #[cfg(unix)]
    #[test]
    fn new_private_and_native_files_are_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let private = tmp.path().join("state/backups/one");
        atomic_write(&private, b"x", Access::Private).unwrap();
        assert_eq!(mode(&private), 0o600);
        assert_eq!(mode(&tmp.path().join("state")), 0o700);
        assert_eq!(mode(&tmp.path().join("state/backups")), 0o700);

        let native = tmp.path().join("mcp.json");
        atomic_write(&native, b"x", Access::Preserve).unwrap();
        assert_eq!(mode(&native), 0o600);
    }

    #[test]
    fn symlinks_are_refused_and_no_temp_file_is_left() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        crate::links::create_dir(&real, &link).unwrap();
        let err = atomic_write(&link, b"new", Access::Shared).unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::Conflict);
        assert!(link.is_symlink());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
    }
}
