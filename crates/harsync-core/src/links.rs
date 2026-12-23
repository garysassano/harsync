//! Links to folders and files: the one place that knows how each platform makes,
//! reads and removes them.
//!
//! Windows lets everyone create a junction, but a symbolic link only with Developer
//! Mode or as an administrator. So a folder link there is always a junction, and a
//! file link may be refused, which [`create_file`] reports apart from other errors.
//! The standard library calls a junction a symlink, so reading needs no special case.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::paths::{lexical_clean, same_path};

/// Outcome of [`create_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum FileLink {
    /// The symlink exists now.
    Created,
    /// Windows refused, because this account may not create symlinks. Nothing was written.
    NotPermitted,
}

/// Creates a link at `link` to the folder `source`: a junction on Windows, a symlink elsewhere.
///
/// Fails without touching anything that already sits at `link`.
pub fn create_dir(source: &Path, link: &Path) -> anyhow::Result<()> {
    check_dir_source(source)?;
    make_dir_link(source, link)
        .with_context(|| format!("creating link {} -> {}", link.display(), source.display()))
}

#[cfg(unix)]
fn make_dir_link(source: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, link)
}

#[cfg(windows)]
fn make_dir_link(source: &Path, link: &Path) -> std::io::Result<()> {
    let occupied = fs::symlink_metadata(link).is_ok();
    junction::create(source, link).inspect_err(|_| {
        // A junction starts out as an empty folder, which a failure leaves behind.
        if !occupied {
            let _ = fs::remove_dir(link);
        }
    })
}

/// Checks that [`create_dir`] can link to `source`, so that a plan can refuse before
/// anything is written: on Windows, a junction only reaches folders on a local drive.
#[cfg(windows)]
pub fn check_dir_source(source: &Path) -> anyhow::Result<()> {
    use std::path::{Component, Prefix};

    use crate::paths::canonical_or_clean;
    use crate::{Code, Coded};

    let on_network = |path: &Path| {
        matches!(
            path.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
        )
    };
    // Resolving the path also finds a drive letter that stands for a network share.
    if on_network(source) || on_network(&canonical_or_clean(source)) {
        return Err(anyhow::Error::new(
            Coded::new(
                Code::ConfigInvalid,
                format!(
                    "cannot link to {}: Windows junctions only reach folders on a local drive, not a network or \\\\wsl$ path",
                    source.display()
                ),
            )
            .with("path", source.display().to_string()),
        ));
    }
    Ok(())
}

/// Checks that [`create_dir`] can link to `source`, so that a plan can refuse before
/// anything is written. A symlink reaches any folder.
#[cfg(not(windows))]
pub fn check_dir_source(_source: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// Creates a symlink at `link` to the file `source`, unless Windows does not permit it.
pub fn create_file(source: &Path, link: &Path) -> anyhow::Result<FileLink> {
    #[cfg(test)]
    if REFUSE_FILE_LINKS.get() {
        return Ok(FileLink::NotPermitted);
    }
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(source, link);
    #[cfg(windows)]
    let created = {
        const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
        let created = std::os::windows::fs::symlink_file(source, link);
        if created
            .as_ref()
            .is_err_and(|err| err.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD))
        {
            return Ok(FileLink::NotPermitted);
        }
        created
    };
    created.with_context(|| {
        format!(
            "creating symlink {} -> {}",
            link.display(),
            source.display()
        )
    })?;
    Ok(FileLink::Created)
}

/// Removes the link at `link`, never what it points to. Refuses anything that is not a link.
pub fn remove(link: &Path) -> anyhow::Result<()> {
    let kind = fs::symlink_metadata(link)
        .with_context(|| format!("inspecting {}", link.display()))?
        .file_type();
    anyhow::ensure!(
        kind.is_symlink(),
        "refusing to remove {}: it is not a link",
        link.display()
    );
    #[cfg(windows)]
    let removed = {
        use std::os::windows::fs::FileTypeExt;
        if kind.is_symlink_dir() {
            fs::remove_dir(link)
        } else {
            fs::remove_file(link)
        }
    };
    #[cfg(not(windows))]
    let removed = fs::remove_file(link);
    removed.with_context(|| format!("removing link {}", link.display()))
}

/// Returns where the link at `link` points, as a clean path that does not depend on the
/// folder the link sits in. `None` when `link` is not a link.
pub fn destination(link: &Path) -> Option<PathBuf> {
    let raw = fs::read_link(link).ok()?;
    let resolved = if raw.is_absolute() {
        raw
    } else {
        link.parent()?.join(raw)
    };
    Some(lexical_clean(&resolved))
}

/// Returns whether `link` is a link to `expected`.
pub fn points_to(link: &Path, expected: &Path) -> bool {
    destination(link).is_some_and(|dest| same_path(&dest, expected))
}

#[cfg(test)]
thread_local! {
    /// Makes [`create_file`] act on this thread as if Windows refused, so that a test
    /// covers pointer files whatever the account may do.
    pub(crate) static REFUSE_FILE_LINKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Returns whether this account may create symlinks to files, by trying it.
#[cfg(test)]
pub(crate) fn file_links_permitted() -> bool {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    fs::write(&source, "").unwrap();
    create_file(&source, &tmp.path().join("link")).unwrap() == FileLink::Created
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_link_needs_no_rights_and_removing_it_keeps_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("SKILL.md"), "keep").unwrap();
        let link = tmp.path().join("link");

        create_dir(&source, &link).unwrap();
        assert!(link.is_symlink());
        assert!(points_to(&link, &source));
        assert_eq!(fs::read_to_string(link.join("SKILL.md")).unwrap(), "keep");

        remove(&link).unwrap();
        assert!(fs::symlink_metadata(&link).is_err());
        assert_eq!(fs::read_to_string(source.join("SKILL.md")).unwrap(), "keep");

        // Also when the target is gone.
        create_dir(&source, &link).unwrap();
        fs::remove_dir_all(&source).unwrap();
        assert!(points_to(&link, &source));
        remove(&link).unwrap();
        assert!(fs::symlink_metadata(&link).is_err());
    }

    #[test]
    fn whatever_is_already_there_survives() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let taken = tmp.path().join("taken");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&taken).unwrap();

        assert!(create_dir(&source, &taken).is_err());
        assert!(taken.is_dir() && !taken.is_symlink());
        assert!(remove(&taken).is_err());
        assert!(taken.is_dir());

        let file = tmp.path().join("file");
        fs::write(&file, "mine").unwrap();
        assert!(remove(&file).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
    }

    #[test]
    fn a_file_link_is_created_or_refused_without_a_trace() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source.md");
        fs::write(&source, "keep").unwrap();
        let link = tmp.path().join("link.md");
        match create_file(&source, &link).unwrap() {
            FileLink::Created => {
                assert!(points_to(&link, &source));
                remove(&link).unwrap();
            }
            FileLink::NotPermitted => assert_eq!(std::env::consts::OS, "windows"),
        }
        assert!(fs::symlink_metadata(&link).is_err());
        assert_eq!(fs::read_to_string(&source).unwrap(), "keep");
        // Any other failure is an error.
        assert!(create_file(&source, &tmp.path().join("no/such/folder/link")).is_err());
    }

    /// CI sets the variable where it runs the tests as an account without the right to
    /// create symlinks, so that they cannot pass there because the right came back.
    #[test]
    fn symlinks_are_refused_where_ci_expects_it() {
        if std::env::var_os("HARSYNC_TEST_EXPECTS_NO_SYMLINKS").is_some() {
            assert!(!file_links_permitted());
        }
    }

    #[cfg(windows)]
    #[test]
    fn network_folders_are_refused_with_the_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("link");
        for source in [
            r"\\server\share\skills",
            r"\\wsl$\Ubuntu\home\me\skills",
            r"\\?\UNC\server\share\skills",
        ] {
            let err = create_dir(Path::new(source), &link).unwrap_err();
            assert_eq!(crate::classify(&err).0, crate::Code::ConfigInvalid);
            assert!(err.to_string().contains("local drive"), "{err}");
            assert!(fs::symlink_metadata(&link).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_that_cannot_be_made_leaves_no_folder_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("link");
        // Longer than the buffer that holds a junction's target.
        let source = PathBuf::from(format!(r"C:\{}", r"folder\".repeat(1500)));
        assert!(create_dir(&source, &link).is_err());
        assert!(fs::symlink_metadata(&link).is_err());
    }
}
