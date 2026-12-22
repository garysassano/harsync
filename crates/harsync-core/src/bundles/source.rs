//! Resolving a bundle's `source` to a local directory or a Git checkout.

use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Context;

use super::ensure_inside_root;
use crate::paths::{Env, canonical_or_clean, expand_home};
use crate::{Code, Coded};

/// Variables that point Git at an existing repository. They are set when harsync
/// runs from a Git hook, and would redirect its commands away from the
/// temporary checkout.
const GIT_REPOSITORY_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
];

/// Where a bundle comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BundleSource {
    /// A directory on this machine.
    Local(PathBuf),
    /// A Git repository, optionally at a ref and below a subdirectory.
    Remote {
        url: String,
        git_ref: Option<String>,
        subdir: Option<String>,
    },
}

/// A source ready to be read; a checkout is deleted when this is dropped.
pub(super) struct AcquiredSource {
    pub(super) scan_root: PathBuf,
    /// Commit SHA (empty for a local directory outside Git).
    pub(super) commit: String,
    _checkout: Option<TempDir>,
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl BundleSource {
    /// Parses a local path, `owner/repo`, Git URL, or GitHub `/tree/<ref>/<dir>` URL.
    ///
    /// `owner/repo` always means GitHub, whatever the working directory holds.
    pub(super) fn parse(source: &str, git_ref: Option<&str>, env: &Env) -> anyhow::Result<Self> {
        let source = source.trim();
        let git_ref = git_ref.filter(|r| !r.is_empty());
        if let Some(r) = git_ref {
            validate_git_ref(r)?;
        }
        if source.starts_with('-') {
            return Err(invalid(format!("unsafe bundle source '{source}'")));
        }

        let is_url = source.contains("://") || source.starts_with("git@");
        let is_shorthand = !is_url && is_github_shorthand(source);
        let path = expand_home(source, &env.home);
        let looks_local = source.starts_with(['.', '~']) || path.is_absolute();
        if !is_url && !is_shorthand && (looks_local || path.is_dir()) {
            if !path.is_dir() {
                return Err(invalid(format!(
                    "bundle source directory does not exist: {}",
                    path.display()
                )));
            }
            if git_ref.is_some() {
                return Err(invalid(
                    "a Git ref cannot be used with a local directory source".into(),
                ));
            }
            return Ok(Self::Local(canonical_or_clean(&path)));
        }

        if let Some((repo, tree)) = source
            .strip_prefix("https://github.com/")
            .and_then(|rest| rest.split_once("/tree/"))
        {
            let (tree_ref, subdir) = tree.split_once('/').unwrap_or((tree, ""));
            let git_ref = git_ref.unwrap_or(tree_ref);
            validate_git_ref(git_ref)?;
            return Ok(Self::Remote {
                url: format!("https://github.com/{repo}.git"),
                git_ref: Some(git_ref.to_string()),
                subdir: (!subdir.is_empty()).then(|| subdir.to_string()),
            });
        }
        Ok(Self::Remote {
            url: if is_shorthand {
                format!("https://github.com/{source}.git")
            } else {
                source.to_string()
            },
            git_ref: git_ref.map(str::to_string),
            subdir: None,
        })
    }

    /// Returns the commit the source currently resolves to without fetching it,
    /// or `None` when that cannot be told.
    pub(super) fn upstream_commit(&self) -> Option<String> {
        let Self::Remote { url, git_ref, .. } = self else {
            return None;
        };
        let wanted = match git_ref.as_deref() {
            Some(sha) if is_full_sha(sha) => return Some(sha.to_ascii_lowercase()),
            None | Some("HEAD") => vec!["HEAD".to_string()],
            Some(full) if full.starts_with("refs/") => vec![format!("{full}^{{}}"), full.into()],
            // Same precedence as `git fetch`; `^{}` is an annotated tag's commit.
            Some(name) => vec![
                format!("refs/tags/{name}^{{}}"),
                format!("refs/tags/{name}"),
                format!("refs/heads/{name}"),
            ],
        };
        let mut args = vec!["ls-remote", url];
        args.extend(wanted.iter().map(String::as_str));
        let listing = run_git(None, &args).ok()?;
        let refs: Vec<(&str, &str)> = listing
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .collect();
        wanted.iter().find_map(|name| {
            refs.iter()
                .find(|(_, found)| found == name)
                .map(|(sha, _)| (*sha).to_string())
        })
    }

    /// Makes the source readable, checking out a remote one into a temporary directory.
    pub(super) fn acquire(&self) -> anyhow::Result<AcquiredSource> {
        let (url, git_ref, subdir) = match self {
            Self::Local(dir) => {
                return Ok(AcquiredSource {
                    scan_root: dir.clone(),
                    commit: head_commit(dir).unwrap_or_default(),
                    _checkout: None,
                });
            }
            Self::Remote {
                url,
                git_ref,
                subdir,
            } => (url, git_ref.as_deref().unwrap_or("HEAD"), subdir),
        };

        let checkout = make_temp_dir()?;
        let dir = checkout.0.as_path();
        run_git(Some(dir), &["init", "--quiet"])?;
        run_git(
            Some(dir),
            &[
                "fetch",
                "--quiet",
                "--depth",
                "1",
                "--no-tags",
                url,
                git_ref,
            ],
        )
        .with_context(|| format!("fetching '{git_ref}' from {}", without_credentials(url)))?;
        run_git(
            Some(dir),
            &["checkout", "--quiet", "--detach", "FETCH_HEAD"],
        )?;

        let scan_root = match subdir {
            Some(sub) => {
                let joined = dir.join(sub);
                ensure_inside_root(dir, &joined)?;
                joined
            }
            None => dir.to_path_buf(),
        };
        Ok(AcquiredSource {
            scan_root,
            commit: head_commit(dir)?,
            _checkout: Some(checkout),
        })
    }
}

fn invalid(message: String) -> anyhow::Error {
    anyhow::Error::new(Coded::new(Code::ConfigInvalid, message))
}

fn is_github_shorthand(source: &str) -> bool {
    let is_name = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    source
        .split_once('/')
        .is_some_and(|(owner, repo)| is_name(owner) && is_name(repo))
}

fn is_full_sha(git_ref: &str) -> bool {
    matches!(git_ref.len(), 40 | 64) && git_ref.chars().all(|c| c.is_ascii_hexdigit())
}

fn validate_git_ref(r: &str) -> anyhow::Result<()> {
    // `:` would make it a refspec that writes to a local ref.
    if r.is_empty()
        || r.starts_with(['-', '+'])
        || r.contains(':')
        || r.contains(char::is_whitespace)
    {
        return Err(invalid(format!("unsafe git ref '{r}'")));
    }
    Ok(())
}

/// Drops `user:token@` from a URL so it can be shown.
fn without_credentials(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let authority_end = rest.find('/').unwrap_or(rest.len());
            let host_start = rest[..authority_end].rfind('@').map_or(0, |at| at + 1);
            format!("{scheme}://{}", &rest[host_start..])
        }
        None => url.to_string(),
    }
}

fn head_commit(dir: &Path) -> anyhow::Result<String> {
    Ok(run_git(Some(dir), &["rev-parse", "HEAD"])?
        .trim()
        .to_string())
}

/// Runs Git and returns its standard output; an error carries what Git reported.
fn run_git(dir: Option<&Path>, args: &[&str]) -> anyhow::Result<String> {
    let mut git = Command::new("git");
    git.args([
        "-c",
        "core.hooksPath=/dev/null",
        // Digests must not depend on the platform's line endings.
        "-c",
        "core.autocrlf=false",
    ])
    .args(args)
    .stdin(Stdio::null());
    for var in GIT_REPOSITORY_VARS {
        git.env_remove(var);
    }
    if !std::io::stdin().is_terminal() {
        git.env("GIT_TERMINAL_PROMPT", "0");
    }
    if let Some(dir) = dir {
        git.current_dir(dir);
    }
    let out = git.output().context("running git")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let mut reason: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
        reason.truncate(3);
        let mut reason = reason.join("; ");
        for url in args.iter().filter(|arg| arg.contains("://")) {
            reason = reason.replace(url, &without_credentials(url));
        }
        return Err(anyhow::Error::new(Coded::new(
            Code::Other,
            format!("git {} failed: {reason}", args[0]),
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn make_temp_dir() -> anyhow::Result<TempDir> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let path = std::env::temp_dir().join(format!("harsync-bundle-{pid}-{nanos}"));
    // Not `create_dir_all`: an existing directory could belong to someone else.
    fs::create_dir(&path).with_context(|| format!("creating {}", path.display()))?;
    Ok(TempDir(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(url: &str, git_ref: Option<&str>, subdir: Option<&str>) -> BundleSource {
        BundleSource::Remote {
            url: url.into(),
            git_ref: git_ref.map(Into::into),
            subdir: subdir.map(Into::into),
        }
    }

    #[test]
    fn sources_parse_without_depending_on_the_working_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::isolated(tmp.path());
        let parse = |s: &str, r: Option<&str>| BundleSource::parse(s, r, &env);

        assert_eq!(
            parse("owner/repo", Some("v1")).unwrap(),
            remote("https://github.com/owner/repo.git", Some("v1"), None)
        );
        // The crate's own `src/bundles` exists relative to the test's directory.
        assert_eq!(
            parse("src/bundles", None).unwrap(),
            remote("https://github.com/src/bundles.git", None, None)
        );
        assert_eq!(
            parse("https://github.com/o/r/tree/main/packs/a", None).unwrap(),
            remote("https://github.com/o/r.git", Some("main"), Some("packs/a"))
        );
        assert_eq!(
            parse("~", None).unwrap(),
            BundleSource::Local(canonical_or_clean(tmp.path()))
        );
        let missing = parse("~/nope", None).unwrap_err().to_string();
        assert!(missing.contains("does not exist"), "{missing}");
        for (source, git_ref) in [
            ("--upload-pack=x", None),
            ("owner/repo", Some("--output=x")),
            ("owner/repo", Some("main:refs/heads/x")),
            ("~", Some("main")),
        ] {
            assert!(parse(source, git_ref).is_err(), "{source} {git_ref:?}");
        }
    }

    #[test]
    fn credentials_are_dropped_from_displayed_urls() {
        assert_eq!(
            without_credentials("https://user:token@example.com/a@b.git"),
            "https://example.com/a@b.git"
        );
        assert_eq!(
            without_credentials("git@example.com:a/b"),
            "git@example.com:a/b"
        );
    }

    #[test]
    fn remote_refs_resolve_and_check_out_the_same_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let mut full = vec!["-c", "user.name=t", "-c", "user.email=t@example.com"];
            full.extend(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"]);
            full.extend(args);
            run_git(Some(&repo), &full).unwrap()
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        fs::write(repo.join("one"), "1").unwrap();
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "one"]);
        git(&["tag", "-a", "v1", "-m", "v1"]);
        let first = head_commit(&repo).unwrap();
        fs::write(repo.join("two"), "2").unwrap();
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "two"]);
        let second = head_commit(&repo).unwrap();

        let path = repo.display().to_string().replace('\\', "/");
        let url = format!("file:///{}", path.trim_start_matches('/'));
        for (git_ref, want) in [
            (None, &second),
            (Some("main"), &second),
            (Some("v1"), &first),
            (Some(first.as_str()), &first),
        ] {
            let source = remote(&url, git_ref, None);
            assert_eq!(source.upstream_commit().as_ref(), Some(want), "{git_ref:?}");
            let acquired = source.acquire().unwrap();
            assert_eq!(&acquired.commit, want, "{git_ref:?}");
            let checkout = acquired.scan_root.clone();
            assert!(checkout.join("one").is_file());
            drop(acquired);
            assert!(!checkout.exists());
        }

        let err = remote(&url, Some("nope"), None).acquire().err().unwrap();
        let message = format!("{err:#}");
        assert!(message.contains("fetching 'nope'"), "{message}");
        assert!(message.contains("git fetch failed: "), "{message}");
    }
}
