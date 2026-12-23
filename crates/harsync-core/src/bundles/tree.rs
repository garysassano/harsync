//! Reading skill directories out of a bundle source and putting them in place.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;

use super::ensure_inside_root;
use crate::links;
use crate::paths::{canonical_or_clean, lexical_clean, sha256_hex};
use crate::{Code, Coded};

/// Relative file path (forward slashes) -> `sha256:` digest.
pub(super) type FileHashes = BTreeMap<String, String>;

/// Every file of one upstream skill, with symlinks inside the skill resolved.
#[derive(Debug)]
pub(super) struct SkillTree {
    /// Relative path -> file to copy.
    files: BTreeMap<String, PathBuf>,
    /// Digests of what [`SkillTree::install`] writes.
    pub(super) hashes: FileHashes,
}

impl SkillTree {
    /// Reads `root`, refusing symlinks that leave it or loop.
    pub(super) fn read(root: &Path) -> anyhow::Result<Self> {
        let mut files = BTreeMap::new();
        collect_source_files(root, root, "", &mut Vec::new(), &mut files)?;
        let mut hashes = FileHashes::new();
        for (rel, path) in &files {
            hashes.insert(rel.clone(), hash_file(path)?);
        }
        Ok(Self { files, hashes })
    }

    /// Puts the skill at `dest`, replacing whatever is there.
    ///
    /// The copy is completed beside `dest` before anything is replaced, so a
    /// failure leaves the previous content in place.
    pub(super) fn install(&self, dest: &Path) -> anyhow::Result<()> {
        let parent = dest.parent().context("skill destination has no parent")?;
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        let staged = hidden_sibling(dest, "new")?;
        let result = self
            .copy_to(&staged)
            .and_then(|()| swap_into_place(&staged, dest));
        if result.is_err() {
            let _ = fs::remove_dir_all(&staged);
        }
        result
    }

    fn copy_to(&self, dir: &Path) -> anyhow::Result<()> {
        fs::create_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
        for (rel, from) in &self.files {
            let to = dir.join(rel);
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            fs::copy(from, &to)
                .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
        }
        Ok(())
    }
}

fn collect_source_files(
    root: &Path,
    dir: &Path,
    prefix: &str,
    ancestors: &mut Vec<PathBuf>,
    out: &mut BTreeMap<String, PathBuf>,
) -> anyhow::Result<()> {
    let real = canonical_or_clean(dir);
    if ancestors.contains(&real) {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("symlink loop in bundle skill at {}", dir.display()),
        )));
    }
    ancestors.push(real);
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_symlink() {
            ensure_inside_root(root, &path)?;
        }
        let rel = format!("{prefix}{name}");
        let meta = fs::metadata(&path).with_context(|| format!("reading {}", path.display()))?;
        if meta.is_dir() {
            collect_source_files(root, &path, &format!("{rel}/"), ancestors, out)?;
        } else if meta.is_file() {
            out.insert(rel, path);
        }
    }
    ancestors.pop();
    Ok(())
}

/// Moves `staged` to `dest`, putting the previous content back if that fails.
fn swap_into_place(staged: &Path, dest: &Path) -> anyhow::Result<()> {
    if !exists(dest) {
        return fs::rename(staged, dest).with_context(|| format!("creating {}", dest.display()));
    }
    let previous = hidden_sibling(dest, "old")?;
    fs::rename(dest, &previous).with_context(|| format!("replacing {}", dest.display()))?;
    if let Err(err) = fs::rename(staged, dest) {
        let _ = fs::rename(&previous, dest);
        return Err(err).with_context(|| format!("replacing {}", dest.display()));
    }
    remove_entry(&previous)
}

/// Removes an installed skill and any parent directories this leaves empty,
/// up to `root`.
pub(super) fn remove_installed(dest: &Path, root: &Path) -> anyhow::Result<()> {
    remove_entry(dest)?;
    let stop = lexical_clean(root);
    let mut dir = dest.parent().map(lexical_clean);
    while let Some(d) = dir {
        if d == stop || !d.starts_with(&stop) || fs::remove_dir(&d).is_err() {
            break;
        }
        dir = d.parent().map(Path::to_path_buf);
    }
    Ok(())
}

/// Returns whether anything, even a broken symlink, sits at `path`.
pub(super) fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn remove_entry(path: &Path) -> anyhow::Result<()> {
    let kind = fs::symlink_metadata(path)
        .with_context(|| format!("inspecting {}", path.display()))?
        .file_type();
    if kind.is_symlink() {
        return links::remove(path);
    }
    let removed = if kind.is_file() {
        fs::remove_file(path)
    } else {
        fs::remove_dir_all(path)
    };
    removed.with_context(|| format!("removing {}", path.display()))
}

/// Picks an unused hidden name beside `dest`; skill discovery skips dotted names.
fn hidden_sibling(dest: &Path, tag: &str) -> anyhow::Result<PathBuf> {
    let base = dest.file_name().and_then(|n| n.to_str()).unwrap_or("skill");
    let pid = std::process::id();
    (0..64u32)
        .map(|n| dest.with_file_name(format!(".{base}.harsync-{tag}-{pid}-{n}")))
        .find(|candidate| !exists(candidate))
        .with_context(|| format!("no free temporary name beside {}", dest.display()))
}

/// Computes per-file SHA-256 digests of an installed skill directory.
///
/// harsync never installs symlinks, so one that shows up here is a local edit
/// and is recorded as such instead of being followed.
pub fn compute_dir_file_hashes(root: &Path) -> anyhow::Result<FileHashes> {
    let mut out = FileHashes::new();
    collect_installed_hashes(root, "", &mut out)?;
    Ok(out)
}

fn collect_installed_hashes(path: &Path, rel: &str, out: &mut FileHashes) -> anyhow::Result<()> {
    let kind = fs::symlink_metadata(path)
        .with_context(|| format!("reading {}", path.display()))?
        .file_type();
    if kind.is_symlink() {
        let dest = fs::read_link(path)?;
        out.insert(rel.to_string(), format!("symlink:{}", dest.display()));
    } else if kind.is_file() {
        out.insert(rel.to_string(), hash_file(path)?);
    } else if kind.is_dir() {
        for entry in fs::read_dir(path).with_context(|| format!("reading {}", path.display()))? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name == ".git" {
                continue;
            }
            let child = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            collect_installed_hashes(&path.join(&name), &child, out)?;
        }
    }
    Ok(())
}

fn hash_file(path: &Path) -> anyhow::Result<String> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(format!("sha256:{}", sha256_hex(&bytes)))
}

/// Compares two per-file hash maps while ignoring an optional `sha256:` prefix
/// so legacy unprefixed records compare equal to prefixed `sha256:` digests.
pub(super) fn file_hashes_equal(a: &FileHashes, b: &FileHashes) -> bool {
    a.len() == b.len()
        && a.iter().all(|(rel, ha)| {
            b.get(rel).is_some_and(|hb| {
                ha.strip_prefix("sha256:").unwrap_or(ha) == hb.strip_prefix("sha256:").unwrap_or(hb)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_use_sha256_prefix_and_compare_equal_to_legacy_unprefixed() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("SKILL.md"), "example doc").unwrap();
        let hashes = compute_dir_file_hashes(tmp.path()).unwrap();
        let digest = &hashes["SKILL.md"];
        let bare = digest.strip_prefix("sha256:").unwrap().to_string();
        let legacy = BTreeMap::from([("SKILL.md".to_string(), bare)]);
        assert!(file_hashes_equal(&hashes, &legacy));
    }

    #[test]
    fn links_inside_a_skill_are_copied_as_files_and_loops_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("docs")).unwrap();
        fs::write(src.join("docs/a.md"), "a").unwrap();
        let relative = Path::new("docs").join("a.md");
        if links::create_file(&relative, &src.join("SKILL.md")).unwrap()
            == links::FileLink::NotPermitted
        {
            fs::copy(src.join(relative), src.join("SKILL.md")).unwrap();
        }

        let tree = SkillTree::read(&src).unwrap();
        let dest = tmp.path().join("skills/one");
        tree.install(&dest).unwrap();
        assert_eq!(compute_dir_file_hashes(&dest).unwrap(), tree.hashes);

        // Replacing leaves nothing of the old version and no temporary names.
        fs::write(dest.join("stale.md"), "old").unwrap();
        tree.install(&dest).unwrap();
        assert_eq!(compute_dir_file_hashes(&dest).unwrap(), tree.hashes);
        assert_eq!(fs::read_dir(dest.parent().unwrap()).unwrap().count(), 1);

        // Replacing a link leaves what it points to alone.
        let mine = tmp.path().join("mine");
        fs::rename(&dest, &mine).unwrap();
        links::create_dir(&mine, &dest).unwrap();
        tree.install(&dest).unwrap();
        assert!(!dest.is_symlink());
        assert_eq!(compute_dir_file_hashes(&mine).unwrap(), tree.hashes);

        links::create_dir(&src, &src.join("docs/up")).unwrap();
        let err = SkillTree::read(&src).unwrap_err();
        assert!(err.to_string().contains("symlink loop"), "{err}");

        links::remove(&src.join("docs/up")).unwrap();
        links::create_dir(tmp.path(), &src.join("out")).unwrap();
        assert!(SkillTree::read(&src).is_err());
    }
}
