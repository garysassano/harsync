//! Single-file global instructions syncing (e.g. `~/.agents/AGENTS.md` ->
//! `~/.claude/CLAUDE.md`, `~/.kiro/steering/AGENTS.md`, etc.) with pre-attach
//! origin backups, bounded drift backups, and clean restore on detach.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::Serialize;

use crate::config::Config;
use crate::files::{Access, atomic_write};
use crate::paths::{Env, expand_home, lexical_clean, same_path, sha256_hex};
use crate::resolve::Resolution;
use crate::state::{InstructionRecord, State};
use crate::{Code, Coded};

/// Maximum number of drift backups retained per instruction destination path.
const MAX_DRIFT_BACKUPS: usize = 10;

/// Planned action for one instruction target file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum InstructionAction {
    /// Target is disabled (`instructions = false`) or unsupported by this harness.
    Disabled {
        /// Target name.
        target: String,
    },
    /// Create a new symlink to `source_file` (target does not exist yet).
    Link {
        /// Target name.
        target: String,
        /// Destination file path.
        target_path: PathBuf,
    },
    /// Symlink already points at `source_file`.
    Unchanged {
        /// Target name.
        target: String,
        /// Destination file path.
        target_path: PathBuf,
        /// True when already linked on disk but not yet recorded in `state.json`.
        adopt: bool,
    },
    /// First attach over an existing file or foreign symlink: record pre-attach
    /// origin backup, then replace with a symlink to `source_file`.
    BackupAndLink {
        /// Target name.
        target: String,
        /// Destination file path.
        target_path: PathBuf,
        /// Whether the existing entry is a symlink (vs regular file).
        was_symlink: bool,
    },
    /// Target was already attached, then hand-replaced or repointed: record a
    /// drift backup (keeping origin intact), then re-link to `source_file`.
    DriftBackupAndLink {
        /// Target name.
        target: String,
        /// Destination file path.
        target_path: PathBuf,
        /// Whether the drifted entry is a symlink (vs regular file).
        was_symlink: bool,
    },
    /// Existing directory occupies the destination path; skipped with warning.
    SkipDirectory {
        /// Target name.
        target: String,
        /// Destination path occupied by a directory.
        target_path: PathBuf,
    },
    /// Target no longer takes instructions, or its file moved: unlink and restore its
    /// pre-attach origin state (saving any hand edits to `drift/` first).
    Restore {
        /// Target name.
        target: String,
        /// Destination file path.
        target_path: PathBuf,
    },
}

/// Complete read-only plan for global instructions syncing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstructionsPlan {
    /// Expanded root source instruction file path (empty when only scoped or restoring).
    pub source_file: PathBuf,
    /// Per-target source instruction file (populated for every active target, including scoped targets).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub target_sources: BTreeMap<String, PathBuf>,
    /// Planned actions in deterministic order.
    pub actions: Vec<InstructionAction>,
}

impl InstructionsPlan {
    /// Returns the instruction source file applicable to `target`.
    pub fn source_for_target(&self, target: &str) -> &Path {
        self.target_sources
            .get(target)
            .map(PathBuf::as_path)
            .unwrap_or(&self.source_file)
    }

    /// Returns true if applying this plan will mutate any file or symlink.
    pub fn has_changes(&self) -> bool {
        self.actions.iter().any(|a| {
            matches!(
                a,
                InstructionAction::Link { .. }
                    | InstructionAction::BackupAndLink { .. }
                    | InstructionAction::DriftBackupAndLink { .. }
                    | InstructionAction::Restore { .. }
            )
        })
    }
}

/// Summary of applying an [`InstructionsPlan`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct InstructionsApplyReport {
    /// Newly linked targets.
    pub linked: usize,
    /// Targets backed up and linked (origin or drift).
    pub replaced_with_backup: usize,
    /// Targets restored after removal from config.
    pub restored: usize,
    /// Targets already in sync.
    pub unchanged: usize,
    /// Targets whose instructions are turned off in config.
    pub disabled: usize,
    /// Targets skipped because a directory occupies the instruction file's path.
    pub skipped: usize,
}

/// Builds a pure read-only [`InstructionsPlan`] from config, resolution, state, and backups.
pub fn plan_instructions(
    config: &Config,
    resolution: &Resolution,
    state: &State,
    backups_root: &Path,
    env: &Env,
) -> anyhow::Result<Option<InstructionsPlan>> {
    let has_any_instr =
        config.instructions.is_some() || !config.provenance.scope_instructions.is_empty();
    if !has_any_instr {
        // If [instructions] was removed completely while state still owns links,
        // plan Restore for every previously owned target.
        if state.instructions.is_empty() {
            return Ok(None);
        }
        let actions = state
            .instructions
            .iter()
            .map(|(target, rec)| InstructionAction::Restore {
                target: target.clone(),
                target_path: PathBuf::from(&rec.target_path),
            })
            .collect();
        return Ok(Some(InstructionsPlan {
            source_file: PathBuf::new(),
            target_sources: BTreeMap::new(),
            actions,
        }));
    }

    let validate_source = |raw: &str| -> anyhow::Result<PathBuf> {
        let source_file = lexical_clean(&expand_home(raw, &env.home));
        let meta = fs::metadata(&source_file).map_err(|err| {
            anyhow::Error::new(
                Coded::wrap(
                    Code::ConfigInvalid,
                    format!(
                        "instructions source file unavailable: {}",
                        source_file.display()
                    ),
                    err.into(),
                )
                .with("path", source_file.display().to_string()),
            )
        })?;
        if !meta.is_file() {
            return Err(anyhow::Error::new(
                Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "instructions source is not a file: {}",
                        source_file.display()
                    ),
                )
                .with("path", source_file.display().to_string()),
            ));
        }
        Ok(source_file)
    };

    let root_source_file = match &config.instructions {
        Some(ic) => validate_source(&ic.source)?,
        None => PathBuf::new(),
    };

    let mut validated_scope_sources: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (scope_id, ic) in &config.provenance.scope_instructions {
        validated_scope_sources.insert(scope_id.clone(), validate_source(&ic.source)?);
    }

    let mut actions = Vec::new();
    let mut active_names = BTreeSet::new();
    let mut active_paths: Vec<PathBuf> = Vec::new();
    let mut restores: Vec<(String, PathBuf)> = Vec::new();
    let mut target_sources = BTreeMap::new();

    for resolved in resolution.targets.values() {
        if !resolved.instructions_enabled {
            actions.push(InstructionAction::Disabled {
                target: resolved.name.clone(),
            });
            continue;
        }
        let Some(target_path) = &resolved.instructions_file else {
            actions.push(InstructionAction::Disabled {
                target: resolved.name.clone(),
            });
            continue;
        };
        let source_file = if resolved.scope_id == crate::config::ROOT_SCOPE {
            if config.instructions.is_none() {
                actions.push(InstructionAction::Disabled {
                    target: resolved.name.clone(),
                });
                continue;
            }
            root_source_file.clone()
        } else {
            let Some(sf) = validated_scope_sources.get(&resolved.scope_id) else {
                actions.push(InstructionAction::Disabled {
                    target: resolved.name.clone(),
                });
                continue;
            };
            sf.clone()
        };

        active_names.insert(resolved.name.clone());
        active_paths.push(target_path.clone());
        target_sources.insert(resolved.name.clone(), source_file.clone());

        let record = state.instructions.get(&resolved.name);
        let is_owned =
            record.is_some_and(|r| same_location(Path::new(&r.target_path), target_path));
        if let Some(old) = record
            && !is_owned
            && resolved.is_profile
        {
            // Only a config edit moves a profile, so clean up where it used to be.
            // A plain harness also moves while an environment variable redirects it.
            restores.push((resolved.name.clone(), PathBuf::from(&old.target_path)));
        }
        let has_origin = has_origin_record(backups_root, target_path);

        let action = match fs::symlink_metadata(target_path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => InstructionAction::Link {
                target: resolved.name.clone(),
                target_path: target_path.clone(),
            },
            Err(err) => {
                return Err(err).with_context(|| format!("inspecting {}", target_path.display()));
            }
            Ok(lmeta) => {
                if lmeta.file_type().is_dir() {
                    InstructionAction::SkipDirectory {
                        target: resolved.name.clone(),
                        target_path: target_path.clone(),
                    }
                } else if lmeta.file_type().is_symlink() {
                    if symlink_points_to(target_path, &source_file) && target_path.exists() {
                        InstructionAction::Unchanged {
                            target: resolved.name.clone(),
                            target_path: target_path.clone(),
                            adopt: !is_owned,
                        }
                    } else if is_owned || has_origin {
                        InstructionAction::DriftBackupAndLink {
                            target: resolved.name.clone(),
                            target_path: target_path.clone(),
                            was_symlink: true,
                        }
                    } else {
                        InstructionAction::BackupAndLink {
                            target: resolved.name.clone(),
                            target_path: target_path.clone(),
                            was_symlink: true,
                        }
                    }
                } else if same_path(target_path, &source_file) {
                    // The harness file is the source itself. Replacing it would
                    // leave a link pointing at itself and lose the content.
                    InstructionAction::Unchanged {
                        target: resolved.name.clone(),
                        target_path: target_path.clone(),
                        adopt: false,
                    }
                } else if is_owned || has_origin {
                    InstructionAction::DriftBackupAndLink {
                        target: resolved.name.clone(),
                        target_path: target_path.clone(),
                        was_symlink: false,
                    }
                } else {
                    InstructionAction::BackupAndLink {
                        target: resolved.name.clone(),
                        target_path: target_path.clone(),
                        was_symlink: false,
                    }
                }
            }
        };

        actions.push(action);
    }

    // Any previously owned target removed from config gets cleanly restored.
    for (owned_target, rec) in &state.instructions {
        if !active_names.contains(owned_target) {
            restores.push((owned_target.clone(), PathBuf::from(&rec.target_path)));
        }
    }
    // A harness file that now serves as a source is the user's to manage.
    active_paths.push(root_source_file.clone());
    active_paths.extend(validated_scope_sources.values().cloned());
    // Restores run first: applying one clears the target's record, which a link
    // at the target's new path then writes again. A file that another target
    // still links stays.
    actions.splice(
        0..0,
        restores
            .into_iter()
            .filter(|(_, path)| !active_paths.iter().any(|used| same_location(used, path)))
            .map(|(target, target_path)| InstructionAction::Restore {
                target,
                target_path,
            }),
    );

    Ok(Some(InstructionsPlan {
        source_file: root_source_file,
        target_sources,
        actions,
    }))
}

/// Applies an [`InstructionsPlan`], updating `state.instructions` in memory.
pub fn apply_instructions(
    plan: &InstructionsPlan,
    state: &mut State,
    backups_root: &Path,
) -> anyhow::Result<InstructionsApplyReport> {
    let mut report = InstructionsApplyReport::default();

    for action in &plan.actions {
        match action {
            InstructionAction::Disabled { .. } => report.disabled += 1,
            InstructionAction::SkipDirectory { .. } => report.skipped += 1,
            InstructionAction::Unchanged {
                target,
                target_path,
                adopt,
            } => {
                if *adopt {
                    let src = plan.source_for_target(target);
                    state.instructions.insert(
                        target.clone(),
                        InstructionRecord {
                            source_path: src.display().to_string(),
                            target_path: target_path.display().to_string(),
                        },
                    );
                }
                report.unchanged += 1;
            }
            InstructionAction::Link {
                target,
                target_path,
            } => {
                let src = plan.source_for_target(target);
                if !has_origin_record(backups_root, target_path) {
                    record_origin_created(backups_root, target_path)?;
                }
                ensure_parent_dir(target_path)?;
                create_file_symlink(src, target_path)?;
                state.instructions.insert(
                    target.clone(),
                    InstructionRecord {
                        source_path: src.display().to_string(),
                        target_path: target_path.display().to_string(),
                    },
                );
                report.linked += 1;
            }
            InstructionAction::BackupAndLink {
                target,
                target_path,
                was_symlink,
            } => {
                let src = plan.source_for_target(target);
                record_origin_existing(backups_root, target_path, *was_symlink)?;
                remove_file_or_symlink(target_path)?;
                ensure_parent_dir(target_path)?;
                create_file_symlink(src, target_path)?;
                state.instructions.insert(
                    target.clone(),
                    InstructionRecord {
                        source_path: src.display().to_string(),
                        target_path: target_path.display().to_string(),
                    },
                );
                report.replaced_with_backup += 1;
            }
            InstructionAction::DriftBackupAndLink {
                target,
                target_path,
                was_symlink,
            } => {
                let src = plan.source_for_target(target);
                record_drift_backup(backups_root, target_path, *was_symlink)?;
                remove_file_or_symlink(target_path)?;
                ensure_parent_dir(target_path)?;
                create_file_symlink(src, target_path)?;
                state.instructions.insert(
                    target.clone(),
                    InstructionRecord {
                        source_path: src.display().to_string(),
                        target_path: target_path.display().to_string(),
                    },
                );
                report.replaced_with_backup += 1;
            }
            InstructionAction::Restore {
                target,
                target_path,
            } => {
                let expected_source = state
                    .instructions
                    .get(target)
                    .map(|r| PathBuf::from(&r.source_path));
                restore_target(backups_root, target_path, expected_source.as_deref())?;
                state.instructions.remove(target);
                report.restored += 1;
            }
        }
    }

    Ok(report)
}

fn restore_target(
    backups_root: &Path,
    target_path: &Path,
    expected_source: Option<&Path>,
) -> anyhow::Result<()> {
    let origin = read_origin_record(backups_root, target_path)?;

    match fs::symlink_metadata(target_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("inspecting {}", target_path.display()));
        }
        Ok(lmeta) => {
            let is_our_link = lmeta.file_type().is_symlink()
                && expected_source.is_some_and(|src| symlink_points_to(target_path, src));
            if is_our_link {
                remove_file_or_symlink(target_path)?;
            } else if origin.is_some() {
                // Target was modified by hand while attached: save drift backup before restoring.
                record_drift_backup(backups_root, target_path, lmeta.file_type().is_symlink())?;
                remove_file_or_symlink(target_path)?;
            } else {
                // Unowned and no attach record: leave user's file untouched.
                return Ok(());
            }
        }
    }

    if let Some(origin) = origin {
        match origin {
            OriginRecord::Created => {}
            OriginRecord::RestoreFile { bytes, permissions } => {
                atomic_write(target_path, &bytes, Access::Preserve)?;
                fs::set_permissions(target_path, permissions).with_context(|| {
                    format!("restoring permissions of {}", target_path.display())
                })?;
            }
            OriginRecord::RestoreLink(dest) => {
                ensure_parent_dir(target_path)?;
                create_file_symlink(&dest, target_path)?;
            }
        }
        clear_origin_record(backups_root, target_path)?;
        prune_empty_bucket(backups_root, target_path);
    }

    Ok(())
}

enum OriginRecord {
    Created,
    RestoreFile {
        bytes: Vec<u8>,
        permissions: fs::Permissions,
    },
    RestoreLink(PathBuf),
}

fn bucket_dir(backups_root: &Path, target_path: &Path) -> PathBuf {
    let clean = lexical_clean(target_path);
    let key = &sha256_hex(clean.to_string_lossy().as_bytes())[..16];
    backups_root.join("instructions").join(key)
}

fn verify_or_init_bucket(backups_root: &Path, target_path: &Path) -> anyhow::Result<PathBuf> {
    let dir = bucket_dir(backups_root, target_path);
    let sentinel = dir.join("path");
    let clean_str = lexical_clean(target_path).to_string_lossy().into_owned();
    if sentinel.exists() {
        let recorded = fs::read_to_string(&sentinel)
            .with_context(|| format!("reading {}", sentinel.display()))?;
        if recorded.trim() != clean_str {
            return Err(anyhow::Error::new(Coded::new(
                Code::Conflict,
                format!(
                    "backup bucket sentinel mismatch for {}",
                    target_path.display()
                ),
            )));
        }
    } else {
        atomic_write(&sentinel, clean_str.as_bytes(), Access::Private)?;
    }
    Ok(dir)
}

fn has_origin_record(backups_root: &Path, target_path: &Path) -> bool {
    let dir = bucket_dir(backups_root, target_path);
    if !bucket_matches_path(&dir, target_path) {
        return false;
    }
    dir.join("created").exists()
        || dir.join("restore").exists()
        || dir.join("restore-link").exists()
}

fn bucket_matches_path(dir: &Path, target_path: &Path) -> bool {
    let Ok(recorded) = fs::read_to_string(dir.join("path")) else {
        return false;
    };
    recorded.trim() == lexical_clean(target_path).to_string_lossy()
}

fn read_origin_record(
    backups_root: &Path,
    target_path: &Path,
) -> anyhow::Result<Option<OriginRecord>> {
    let dir = bucket_dir(backups_root, target_path);
    if !bucket_matches_path(&dir, target_path) {
        return Ok(None);
    }
    if dir.join("created").exists() {
        return Ok(Some(OriginRecord::Created));
    }
    if dir.join("restore-link").exists() {
        let dest = fs::read_to_string(dir.join("restore-link"))?;
        return Ok(Some(OriginRecord::RestoreLink(PathBuf::from(dest.trim()))));
    }
    if dir.join("restore").exists() {
        let path = dir.join("restore");
        return Ok(Some(OriginRecord::RestoreFile {
            bytes: fs::read(&path)?,
            permissions: fs::metadata(&path)?.permissions(),
        }));
    }
    Ok(None)
}

fn clear_origin_record(backups_root: &Path, target_path: &Path) -> anyhow::Result<()> {
    let dir = bucket_dir(backups_root, target_path);
    for name in ["created", "restore", "restore-link"] {
        let p = dir.join(name);
        if p.exists() {
            fs::remove_file(&p)?;
        }
    }
    Ok(())
}

fn prune_empty_bucket(backups_root: &Path, target_path: &Path) {
    let dir = bucket_dir(backups_root, target_path);
    if !dir.join("drift").exists() {
        let sentinel = dir.join("path");
        if sentinel.exists() {
            let _ = fs::remove_file(&sentinel);
        }
        let _ = fs::remove_dir(&dir);
    }
}

fn record_origin_created(backups_root: &Path, target_path: &Path) -> anyhow::Result<()> {
    let dir = verify_or_init_bucket(backups_root, target_path)?;
    clear_origin_record(backups_root, target_path)?;
    atomic_write(&dir.join("created"), b"", Access::Private)
}

fn record_origin_existing(
    backups_root: &Path,
    target_path: &Path,
    was_symlink: bool,
) -> anyhow::Result<()> {
    let dir = verify_or_init_bucket(backups_root, target_path)?;
    clear_origin_record(backups_root, target_path)?;
    if was_symlink {
        let dest = fs::read_link(target_path)
            .with_context(|| format!("reading symlink {}", target_path.display()))?;
        atomic_write(
            &dir.join("restore-link"),
            dest.to_string_lossy().as_bytes(),
            Access::Private,
        )
    } else {
        let bytes =
            fs::read(target_path).with_context(|| format!("reading {}", target_path.display()))?;
        let backup = dir.join("restore");
        atomic_write(&backup, &bytes, Access::Private)?;
        // The backup carries the original's mode for the restore; it sits in the
        // owner-only state directory, so this exposes nothing.
        #[cfg(unix)]
        fs::set_permissions(&backup, fs::metadata(target_path)?.permissions())
            .with_context(|| format!("setting permissions on {}", backup.display()))?;
        Ok(())
    }
}

fn record_drift_backup(
    backups_root: &Path,
    target_path: &Path,
    was_symlink: bool,
) -> anyhow::Result<()> {
    let dir = verify_or_init_bucket(backups_root, target_path)?;
    let drift_dir = dir.join("drift");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dest_file = drift_dir.join(format!("{nanos:020}.bak"));

    let payload = if was_symlink {
        let dest = fs::read_link(target_path)
            .with_context(|| format!("reading symlink {}", target_path.display()))?;
        format!("symlink: {}\n", dest.display()).into_bytes()
    } else {
        fs::read(target_path).with_context(|| format!("reading {}", target_path.display()))?
    };

    atomic_write(&dest_file, &payload, Access::Private)?;
    prune_drift_backups(&drift_dir)?;
    Ok(())
}

fn prune_drift_backups(drift_dir: &Path) -> anyhow::Result<()> {
    let mut files: Vec<PathBuf> = fs::read_dir(drift_dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "bak"))
        .collect();
    files.sort();
    while files.len() > MAX_DRIFT_BACKUPS {
        let oldest = files.remove(0);
        let _ = fs::remove_file(oldest);
    }
    Ok(())
}

/// Compares where two paths sit, without following a final symlink: every managed
/// instruction file is a link to the same source, so [`same_path`] would treat
/// them all as one.
fn same_location(a: &Path, b: &Path) -> bool {
    a.file_name() == b.file_name()
        && match (a.parent(), b.parent()) {
            (Some(a), Some(b)) => same_path(a, b),
            _ => false,
        }
}

fn symlink_points_to(link_path: &Path, expected_source: &Path) -> bool {
    let Ok(raw) = fs::read_link(link_path) else {
        return false;
    };
    let resolved = if raw.is_absolute() {
        raw
    } else {
        match link_path.parent() {
            Some(parent) => parent.join(raw),
            None => raw,
        }
    };
    same_path(&resolved, expected_source)
}

fn ensure_parent_dir(path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating parent directory {}", parent.display()))?;
    }
    Ok(())
}

fn create_file_symlink(source: &Path, link: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(source, link).with_context(|| {
            format!(
                "creating symlink {} -> {}",
                link.display(),
                source.display()
            )
        })
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(source, link).with_context(|| {
            format!(
                "creating file symlink {} -> {}",
                link.display(),
                source.display()
            )
        })
    }
}

fn remove_file_or_symlink(path: &Path) -> anyhow::Result<()> {
    fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::resolve::resolve_targets;

    #[test]
    fn links_global_instructions_backs_up_origin_preserves_drift_and_restores() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let backups = tmp.path().join("backups");
        let agents_md = home.join(".agents").join("AGENTS.md");
        fs::create_dir_all(agents_md.parent().unwrap()).unwrap();
        fs::write(&agents_md, "# Global rules\n").unwrap();

        // Pre-existing user file at ~/.claude/CLAUDE.md and foreign symlink at ~/.codex/AGENTS.md.
        let claude_md = home.join(".claude").join("CLAUDE.md");
        fs::create_dir_all(claude_md.parent().unwrap()).unwrap();
        fs::write(&claude_md, "# Pre-existing Claude rules\n").unwrap();

        let foreign = home.join("other-rules.md");
        fs::write(&foreign, "# Foreign\n").unwrap();
        let codex_md = home.join(".codex").join("AGENTS.md");
        fs::create_dir_all(codex_md.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&foreign, &codex_md).unwrap();

        let cfg = Config::parse(
            r#"
[instructions]
source = "~/.agents/AGENTS.md"

[harnesses.claude]
[harnesses.codex]
[harnesses.kiro]
"#,
        )
        .unwrap();
        let env = Env::isolated(&home);
        let res = resolve_targets(&cfg, &env).unwrap();
        let mut state = State::default();

        // Initial attach backs up claude file & codex foreign symlink, creates kiro link.
        let plan = plan_instructions(&cfg, &res, &state, &backups, &env)
            .unwrap()
            .unwrap();
        let rep = apply_instructions(&plan, &mut state, &backups).unwrap();
        assert_eq!(rep.linked, 1);
        assert_eq!(rep.replaced_with_backup, 2);
        assert!(claude_md.is_symlink());
        assert!(codex_md.is_symlink());
        assert!(home.join(".kiro/steering/AGENTS.md").is_symlink());

        // User hand-replaces ~/.claude/CLAUDE.md -> goes to drift/, NOT overwriting origin!
        fs::remove_file(&claude_md).unwrap();
        fs::write(&claude_md, "# Hand-edited drift\n").unwrap();
        let plan2 = plan_instructions(&cfg, &res, &state, &backups, &env)
            .unwrap()
            .unwrap();
        assert!(plan2
            .actions
            .iter()
            .any(|a| matches!(a, InstructionAction::DriftBackupAndLink { target, .. } if target == "claude")));
        apply_instructions(&plan2, &mut state, &backups).unwrap();
        assert!(claude_md.is_symlink());

        // Remove all three harnesses -> claude restores original file, codex restores foreign link, kiro is deleted!
        let cfg_empty = Config::parse(
            r#"
[instructions]
source = "~/.agents/AGENTS.md"
"#,
        )
        .unwrap();
        let res_empty = resolve_targets(&cfg_empty, &env).unwrap();
        let plan3 = plan_instructions(&cfg_empty, &res_empty, &state, &backups, &env)
            .unwrap()
            .unwrap();
        let rep3 = apply_instructions(&plan3, &mut state, &backups).unwrap();
        assert_eq!(rep3.restored, 3);
        assert!(!claude_md.is_symlink());
        assert_eq!(
            fs::read_to_string(&claude_md).unwrap(),
            "# Pre-existing Claude rules\n"
        );
        assert!(codex_md.is_symlink());
        assert_eq!(fs::read_link(&codex_md).unwrap(), foreign);
        assert!(!home.join(".kiro/steering/AGENTS.md").exists());
    }

    #[test]
    fn skips_directory_in_the_way_and_honors_account_instructions_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let backups = tmp.path().join("backups");
        let agents_md = home.join(".agents").join("AGENTS.md");
        fs::create_dir_all(agents_md.parent().unwrap()).unwrap();
        fs::write(&agents_md, "# Global\n").unwrap();

        // Directory blocking ~/.pi/agent/AGENTS.md
        fs::create_dir_all(home.join(".pi/agent/AGENTS.md")).unwrap();

        let cfg = Config::parse(
            r#"
[instructions]
source = "~/.agents/AGENTS.md"

[harnesses.pi]
[harnesses.claude-work]
agent = "claude"
config_dir = "~/.claude-work"
instructions = false
"#,
        )
        .unwrap();
        let env = Env::isolated(&home);
        let res = resolve_targets(&cfg, &env).unwrap();
        let mut state = State::default();

        let plan = plan_instructions(&cfg, &res, &state, &backups, &env)
            .unwrap()
            .unwrap();
        assert!(plan.actions.iter().any(
            |a| matches!(a, InstructionAction::SkipDirectory { target, .. } if target == "pi")
        ));
        assert!(plan.actions.iter().any(
            |a| matches!(a, InstructionAction::Disabled { target } if target == "claude-work")
        ));

        let rep = apply_instructions(&plan, &mut state, &backups).unwrap();
        assert_eq!(rep.disabled, 1);
        assert_eq!(rep.skipped, 1);
    }

    #[test]
    fn a_harness_file_used_as_the_source_is_never_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let backups = home.join("backups");
        let claude_md = home.join(".claude/CLAUDE.md");
        fs::create_dir_all(claude_md.parent().unwrap()).unwrap();
        fs::write(&claude_md, "# Mine\n").unwrap();
        let env = Env::isolated(home);
        let mut state = State::default();

        // Directly, and through a link that leads back to the harness file.
        let alias = home.join("AGENTS.md");
        std::os::unix::fs::symlink(&claude_md, &alias).unwrap();
        for source in ["~/.claude/CLAUDE.md", "~/AGENTS.md"] {
            let cfg = Config::parse(&format!(
                "[instructions]\nsource = \"{source}\"\n[harnesses]\nclaude = true\ncodex = true\n"
            ))
            .unwrap();
            let res = resolve_targets(&cfg, &env).unwrap();
            let plan = plan_instructions(&cfg, &res, &state, &backups, &env)
                .unwrap()
                .unwrap();
            apply_instructions(&plan, &mut state, &backups).unwrap();
            assert!(!claude_md.is_symlink(), "{source}");
            assert_eq!(fs::read_to_string(&claude_md).unwrap(), "# Mine\n");
            assert_eq!(
                fs::read_to_string(home.join(".codex/AGENTS.md")).unwrap(),
                "# Mine\n"
            );
            assert!(!state.instructions.contains_key("claude"));
        }
    }

    #[test]
    fn moving_a_profile_restores_the_file_it_leaves() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let backups = home.join("backups");
        fs::write(home.join("AGENTS.md"), "# Global\n").unwrap();
        fs::create_dir_all(home.join(".old")).unwrap();
        fs::write(home.join(".old/CLAUDE.md"), "# Before\n").unwrap();
        let env = Env::isolated(home);
        let mut state = State::default();
        for dir in [".old", ".new"] {
            let cfg = Config::parse(&format!(
                "[instructions]\nsource = \"~/AGENTS.md\"\n[harnesses]\nwork = {{ agent = \"claude\", config_dir = \"~/{dir}\" }}\n"
            ))
            .unwrap();
            let res = resolve_targets(&cfg, &env).unwrap();
            let plan = plan_instructions(&cfg, &res, &state, &backups, &env)
                .unwrap()
                .unwrap();
            apply_instructions(&plan, &mut state, &backups).unwrap();
        }
        assert_eq!(
            fs::read_to_string(home.join(".old/CLAUDE.md")).unwrap(),
            "# Before\n"
        );
        assert!(home.join(".new/CLAUDE.md").is_symlink());
        assert!(
            state.instructions["work"]
                .target_path
                .ends_with(".new/CLAUDE.md")
        );
    }
}
