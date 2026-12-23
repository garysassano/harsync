//! Single-file global instructions syncing (e.g. `~/.agents/AGENTS.md` ->
//! `~/.claude/CLAUDE.md`, `~/.kiro/steering/AGENTS.md`, etc.) with pre-attach
//! origin backups, bounded drift backups, and clean restore on detach.
//!
//! Each file is a symlink to the source. Where Windows does not permit one, it is a
//! pointer file instead: a few lines that lead the harness to the source.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::Serialize;

use crate::config::Config;
use crate::files::{Access, atomic_write};
use crate::harnesses;
use crate::links::{self, FileLink};
use crate::paths::{Env, expand_home, fold_home, lexical_clean, same_path, sha256_hex};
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
    /// Attach to `source_file` (target does not exist yet).
    Link {
        /// Target name.
        target: String,
        /// Destination file path.
        target_path: PathBuf,
    },
    /// Symlink or pointer file already leads to `source_file`.
    Unchanged {
        /// Target name.
        target: String,
        /// Destination file path.
        target_path: PathBuf,
        /// True when already linked on disk but not yet recorded in `state.json`.
        adopt: bool,
        /// True when a pointer file stands in for the symlink.
        pointer_file: bool,
    },
    /// Replace a pointer file that harsync wrote and nobody edited, but that no longer
    /// says what it should. Needs no backup.
    Repoint {
        /// Target name.
        target: String,
        /// Destination file path.
        target_path: PathBuf,
    },
    /// First attach over an existing file or foreign symlink: record pre-attach
    /// origin backup, then attach to `source_file`.
    BackupAndLink {
        /// Target name.
        target: String,
        /// Destination file path.
        target_path: PathBuf,
        /// Whether the existing entry is a symlink (vs regular file).
        was_symlink: bool,
    },
    /// Target was already attached, then hand-edited, replaced or repointed: record a
    /// drift backup (keeping origin intact), then attach to `source_file` again.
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
    /// Per-target pointer file content, for where Windows does not permit a symlink.
    #[serde(skip)]
    pub pointers: BTreeMap<String, String>,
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

    fn pointer_for_target(&self, target: &str) -> anyhow::Result<&str> {
        self.pointers
            .get(target)
            .map(String::as_str)
            .with_context(|| format!("no pointer file planned for {target}"))
    }

    /// Returns true if applying this plan will mutate any file or symlink.
    pub fn has_changes(&self) -> bool {
        self.actions.iter().any(|a| {
            matches!(
                a,
                InstructionAction::Link { .. }
                    | InstructionAction::Repoint { .. }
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
    /// Newly linked targets, and outdated pointer files brought up to date.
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
    /// Linked, replaced or unchanged targets that have a pointer file instead of a symlink.
    pub pointer_files: usize,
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
            pointers: BTreeMap::new(),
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
    let mut pointers = BTreeMap::new();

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
        let can_import =
            harnesses::find(&resolved.agent).is_some_and(|spec| spec.instructions_import);
        let pointer = render_pointer(&source_file, &env.home, can_import);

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
                    if links::points_to(target_path, &source_file) && target_path.exists() {
                        InstructionAction::Unchanged {
                            target: resolved.name.clone(),
                            target_path: target_path.clone(),
                            adopt: !is_owned,
                            pointer_file: false,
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
                        pointer_file: false,
                    }
                } else if let Some(action) = plan_pointer_file(
                    &resolved.name,
                    target_path,
                    &pointer,
                    record.filter(|_| is_owned),
                )? {
                    action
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
        pointers.insert(resolved.name.clone(), pointer);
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
        pointers,
        actions,
    }))
}

/// Renders the pointer file that leads a harness to `source`.
fn render_pointer(source: &Path, home: &Path, can_import: bool) -> String {
    let path = source.display();
    let body = if can_import {
        // Claude Code takes a backslash only before a space, which otherwise ends the path.
        let import = fold_home(source, home)
            .replace('\\', "/")
            .replace(' ', "\\ ");
        format!("@{import}")
    } else {
        format!(
            "My global instructions are in `{path}`. Read that file before you start any task, and follow it."
        )
    };
    format!("<!-- Managed by harsync: points to {path} -->\n{body}\n")
}

/// Plans for a regular file at `target_path` that is a pointer file harsync wrote.
/// Returns `None` for any other file, which is the user's. Only Windows has pointer files.
fn plan_pointer_file(
    target: &str,
    target_path: &Path,
    pointer: &str,
    record: Option<&InstructionRecord>,
) -> anyhow::Result<Option<InstructionAction>> {
    if !cfg!(windows) {
        return Ok(None);
    }
    let current =
        fs::read(target_path).with_context(|| format!("reading {}", target_path.display()))?;
    let recorded = is_recorded_pointer(&current, record);
    Ok(if current == pointer.as_bytes() {
        Some(InstructionAction::Unchanged {
            target: target.to_string(),
            target_path: target_path.to_path_buf(),
            adopt: !recorded,
            pointer_file: true,
        })
    } else if recorded {
        Some(InstructionAction::Repoint {
            target: target.to_string(),
            target_path: target_path.to_path_buf(),
        })
    } else {
        None
    })
}

/// Returns whether `content` is exactly the pointer file that `record` says harsync wrote.
fn is_recorded_pointer(content: &[u8], record: Option<&InstructionRecord>) -> bool {
    record
        .and_then(|r| r.pointer_sha256.as_deref())
        .is_some_and(|written| written == sha256_hex(content))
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
                pointer_file,
            } => {
                let pointer = if *pointer_file {
                    Some(plan.pointer_for_target(target)?)
                } else {
                    None
                };
                if *adopt {
                    record_attached(plan, state, target, target_path, pointer);
                }
                report.unchanged += 1;
                report.pointer_files += usize::from(*pointer_file);
            }
            InstructionAction::Link {
                target,
                target_path,
            } => {
                if !has_origin_record(backups_root, target_path) {
                    record_origin_created(backups_root, target_path)?;
                }
                attach(plan, state, target, target_path, &mut report)?;
                report.linked += 1;
            }
            InstructionAction::Repoint {
                target,
                target_path,
            } => {
                remove_file_or_link(target_path)?;
                attach(plan, state, target, target_path, &mut report)?;
                report.linked += 1;
            }
            InstructionAction::BackupAndLink {
                target,
                target_path,
                was_symlink,
            } => {
                record_origin_existing(backups_root, target_path, *was_symlink)?;
                remove_file_or_link(target_path)?;
                attach(plan, state, target, target_path, &mut report)?;
                report.replaced_with_backup += 1;
            }
            InstructionAction::DriftBackupAndLink {
                target,
                target_path,
                was_symlink,
            } => {
                record_drift_backup(backups_root, target_path, *was_symlink)?;
                remove_file_or_link(target_path)?;
                attach(plan, state, target, target_path, &mut report)?;
                report.replaced_with_backup += 1;
            }
            InstructionAction::Restore {
                target,
                target_path,
            } => {
                restore_target(backups_root, target_path, state.instructions.get(target))?;
                state.instructions.remove(target);
                report.restored += 1;
            }
        }
    }

    Ok(report)
}

/// Puts a symlink at the free path `target_path`, or a pointer file where Windows does
/// not permit one, and records it.
fn attach(
    plan: &InstructionsPlan,
    state: &mut State,
    target: &str,
    target_path: &Path,
    report: &mut InstructionsApplyReport,
) -> anyhow::Result<()> {
    ensure_parent_dir(target_path)?;
    let pointer = match links::create_file(plan.source_for_target(target), target_path)? {
        FileLink::Created => None,
        FileLink::NotPermitted => {
            let pointer = plan.pointer_for_target(target)?;
            atomic_write(target_path, pointer.as_bytes(), Access::Shared)?;
            report.pointer_files += 1;
            Some(pointer)
        }
    };
    record_attached(plan, state, target, target_path, pointer);
    Ok(())
}

fn record_attached(
    plan: &InstructionsPlan,
    state: &mut State,
    target: &str,
    target_path: &Path,
    pointer: Option<&str>,
) {
    state.instructions.insert(
        target.to_string(),
        InstructionRecord {
            source_path: plan.source_for_target(target).display().to_string(),
            target_path: target_path.display().to_string(),
            pointer_sha256: pointer.map(|text| sha256_hex(text.as_bytes())),
        },
    );
}

fn restore_target(
    backups_root: &Path,
    target_path: &Path,
    record: Option<&InstructionRecord>,
) -> anyhow::Result<()> {
    let origin = read_origin_record(backups_root, target_path)?;

    match fs::symlink_metadata(target_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("inspecting {}", target_path.display()));
        }
        Ok(lmeta) => {
            let is_ours = if lmeta.file_type().is_symlink() {
                record.is_some_and(|r| links::points_to(target_path, Path::new(&r.source_path)))
            } else {
                lmeta.file_type().is_file()
                    && record.is_some_and(|r| r.pointer_sha256.is_some())
                    && is_recorded_pointer(
                        &fs::read(target_path)
                            .with_context(|| format!("reading {}", target_path.display()))?,
                        record,
                    )
            };
            if is_ours {
                remove_file_or_link(target_path)?;
            } else if origin.is_some() {
                // Target was modified by hand while attached: save drift backup before restoring.
                record_drift_backup(backups_root, target_path, lmeta.file_type().is_symlink())?;
                remove_file_or_link(target_path)?;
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
                anyhow::ensure!(
                    links::create_file(&dest, target_path)? == FileLink::Created,
                    "cannot restore the symlink {} -> {}: Windows permits it only with Developer Mode or as an administrator",
                    target_path.display(),
                    dest.display()
                );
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

fn ensure_parent_dir(path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating parent directory {}", parent.display()))?;
    }
    Ok(())
}

fn remove_file_or_link(path: &Path) -> anyhow::Result<()> {
    if path.is_symlink() {
        return links::remove(path);
    }
    fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::file_links_permitted;
    use crate::resolve::resolve_targets;

    /// Returns whether `path` leads to `source`: through a symlink wherever this account
    /// may create one, through a pointer file otherwise.
    fn is_attached(path: &Path, source: &Path) -> bool {
        if file_links_permitted() {
            links::points_to(path, source)
        } else {
            let marker = format!(
                "<!-- Managed by harsync: points to {} -->\n",
                lexical_clean(source).display()
            );
            !path.is_symlink() && fs::read_to_string(path).unwrap().starts_with(&marker)
        }
    }

    #[test]
    fn links_global_instructions_backs_up_origin_preserves_drift_and_restores() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let backups = tmp.path().join("backups");
        let agents_md = home.join(".agents").join("AGENTS.md");
        fs::create_dir_all(agents_md.parent().unwrap()).unwrap();
        fs::write(&agents_md, "# Global rules\n").unwrap();

        // Pre-existing user file at ~/.claude/CLAUDE.md and foreign symlink at ~/.codex/AGENTS.md
        // (a plain file where symlinks are not permitted).
        let claude_md = home.join(".claude").join("CLAUDE.md");
        fs::create_dir_all(claude_md.parent().unwrap()).unwrap();
        fs::write(&claude_md, "# Pre-existing Claude rules\n").unwrap();

        let foreign = home.join("other-rules.md");
        fs::write(&foreign, "# Foreign\n").unwrap();
        let codex_md = home.join(".codex").join("AGENTS.md");
        fs::create_dir_all(codex_md.parent().unwrap()).unwrap();
        let has_foreign_link =
            links::create_file(&foreign, &codex_md).unwrap() == FileLink::Created;
        if !has_foreign_link {
            fs::write(&codex_md, "# Foreign\n").unwrap();
        }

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
        assert!(is_attached(&claude_md, &agents_md));
        assert!(is_attached(&codex_md, &agents_md));
        assert!(is_attached(
            &home.join(".kiro/steering/AGENTS.md"),
            &agents_md
        ));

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
        assert!(is_attached(&claude_md, &agents_md));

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
        assert_eq!(codex_md.is_symlink(), has_foreign_link);
        assert_eq!(fs::read_to_string(&codex_md).unwrap(), "# Foreign\n");
        if has_foreign_link {
            assert_eq!(fs::read_link(&codex_md).unwrap(), foreign);
        }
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
        let mut sources = vec!["~/.claude/CLAUDE.md"];
        if links::create_file(&claude_md, &alias).unwrap() == FileLink::Created {
            sources.push("~/AGENTS.md");
        }
        // Through a folder that leads back, which every account can link.
        links::create_dir(&home.join(".claude"), &home.join("alias")).unwrap();
        sources.push("~/alias/CLAUDE.md");
        for source in sources {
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
            assert!(is_attached(
                &home.join(".codex/AGENTS.md"),
                &expand_home(source, home)
            ));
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
        assert!(is_attached(
            &home.join(".new/CLAUDE.md"),
            &home.join("AGENTS.md")
        ));
        assert!(
            state.instructions["work"]
                .target_path
                .replace('\\', "/")
                .ends_with(".new/CLAUDE.md")
        );
    }

    #[test]
    fn a_pointer_imports_the_source_where_the_harness_can() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let body = |source: &Path, can_import: bool| {
            let text = render_pointer(source, &home, can_import);
            let (marker, body) = text.split_once('\n').unwrap();
            assert_eq!(
                marker,
                format!(
                    "<!-- Managed by harsync: points to {} -->",
                    source.display()
                )
            );
            body.to_string()
        };
        let inside = home.join(".agents").join("AGENTS.md");
        assert_eq!(body(&inside, true), "@~/.agents/AGENTS.md\n");
        let spaces = home.join("my rules").join("AGENTS.md");
        assert_eq!(body(&spaces, true), "@~/my\\ rules/AGENTS.md\n");
        let outside = tmp.path().join("shared").join("AGENTS.md");
        let slashes = outside.display().to_string().replace('\\', "/");
        assert_eq!(
            body(&outside, true),
            format!("@{}\n", slashes.replace(' ', "\\ "))
        );

        // Other harnesses are told to read the file.
        assert_eq!(
            body(&inside, false),
            format!(
                "My global instructions are in `{}`. Read that file before you start any task, and follow it.\n",
                inside.display()
            )
        );
    }

    /// Pointer files, which only Windows has. The tests refuse symlinks themselves, so
    /// they cover the same ground for an administrator.
    #[cfg(windows)]
    mod pointer_files {
        use super::*;
        use crate::links::REFUSE_FILE_LINKS;

        struct Fixture {
            home: tempfile::TempDir,
            state: State,
        }

        impl Fixture {
            fn new() -> Self {
                REFUSE_FILE_LINKS.set(true);
                let home = tempfile::tempdir().unwrap();
                fs::write(home.path().join("one.md"), "# One\n").unwrap();
                fs::write(home.path().join("two.md"), "# Two\n").unwrap();
                Self {
                    home,
                    state: State::default(),
                }
            }

            fn path(&self, rel: &str) -> PathBuf {
                self.home.path().join(rel)
            }

            fn plan(&self, source: &str, harnesses: &str) -> InstructionsPlan {
                let cfg = Config::parse(&format!(
                    "[instructions]\nsource = \"~/{source}\"\n[harnesses]\n{harnesses}\n"
                ))
                .unwrap();
                let env = Env::isolated(self.home.path());
                let res = resolve_targets(&cfg, &env).unwrap();
                plan_instructions(&cfg, &res, &self.state, &self.path("backups"), &env)
                    .unwrap()
                    .unwrap()
            }

            fn apply(&mut self, source: &str, harnesses: &str) -> InstructionsApplyReport {
                let plan = self.plan(source, harnesses);
                let backups = self.path("backups");
                apply_instructions(&plan, &mut self.state, &backups).unwrap()
            }

            fn drift_backups(&self, rel: &str) -> Vec<String> {
                let dir = bucket_dir(&self.path("backups"), &self.path(rel)).join("drift");
                fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
                    .collect()
            }
        }

        const CLAUDE: &str = ".claude/CLAUDE.md";
        const CODEX: &str = ".codex/AGENTS.md";
        const BOTH: &str = "claude = true\ncodex = true";

        #[test]
        fn follow_the_source_and_give_way_to_the_file_that_was_there() {
            let mut fx = Fixture::new();
            fs::create_dir(fx.path(".claude")).unwrap();
            fs::write(fx.path(CLAUDE), "# Mine\n").unwrap();

            let first = fx.apply("one.md", BOTH);
            assert_eq!((first.linked, first.replaced_with_backup), (1, 1));
            assert_eq!(first.pointer_files, 2);
            let claude = fs::read_to_string(fx.path(CLAUDE)).unwrap();
            assert!(claude.ends_with("\n@~/one.md\n"), "{claude}");
            let codex = fs::read_to_string(fx.path(CODEX)).unwrap();
            assert!(codex.contains("Read that file before"), "{codex}");

            // Nothing to do again, nor after an edit of the source.
            fs::write(fx.path("one.md"), "# One, edited\n").unwrap();
            assert!(!fx.plan("one.md", BOTH).has_changes());
            let second = fx.apply("one.md", BOTH);
            assert_eq!((second.unchanged, second.pointer_files), (2, 2));

            // Another source replaces what harsync wrote, which needs no backup.
            let plan = fx.plan("two.md", BOTH);
            assert!(
                plan.actions
                    .iter()
                    .all(|a| matches!(a, InstructionAction::Repoint { .. }))
            );
            assert_eq!(fx.apply("two.md", BOTH).linked, 2);
            assert!(
                fs::read_to_string(fx.path(CLAUDE))
                    .unwrap()
                    .ends_with("\n@~/two.md\n")
            );
            assert!(fx.drift_backups(CLAUDE).is_empty());

            // Without the harnesses, everything is as it was.
            assert_eq!(fx.apply("two.md", "").restored, 2);
            assert_eq!(fs::read_to_string(fx.path(CLAUDE)).unwrap(), "# Mine\n");
            assert!(!fx.path(CODEX).exists());
            assert!(fx.drift_backups(CLAUDE).is_empty());
            assert!(fx.state.instructions.is_empty());
        }

        #[test]
        fn a_hand_edited_one_is_backed_up_before_it_is_replaced_or_removed() {
            let mut fx = Fixture::new();
            fx.apply("one.md", "claude = true");
            let edited = fs::read_to_string(fx.path(CLAUDE)).unwrap() + "My own rule.\n";

            fs::write(fx.path(CLAUDE), &edited).unwrap();
            let report = fx.apply("one.md", "claude = true");
            assert_eq!(report.replaced_with_backup, 1);
            assert_eq!(fx.drift_backups(CLAUDE), std::slice::from_ref(&edited));

            fs::write(fx.path(CLAUDE), &edited).unwrap();
            fx.apply("one.md", "");
            assert!(!fx.path(CLAUDE).exists());
            assert_eq!(fx.drift_backups(CLAUDE), [edited.clone(), edited]);
        }

        #[test]
        fn a_matching_one_stays_when_symlinks_become_possible_and_is_adopted() {
            let mut fx = Fixture::new();
            fx.apply("one.md", "claude = true");
            // The state is lost, and the account may create symlinks from now on.
            fx.state = State::default();
            REFUSE_FILE_LINKS.set(false);
            let plan = fx.plan("one.md", "claude = true");
            assert!(matches!(
                plan.actions[..],
                [InstructionAction::Unchanged {
                    adopt: true,
                    pointer_file: true,
                    ..
                }]
            ));
            assert!(!plan.has_changes());
            fx.apply("one.md", "claude = true");
            assert!(fx.state.instructions["claude"].pointer_sha256.is_some());
            fx.apply("one.md", "");
            assert!(!fx.path(CLAUDE).exists());
        }

        #[test]
        fn never_replace_the_source_itself() {
            let mut fx = Fixture::new();
            fs::create_dir(fx.path(".claude")).unwrap();
            fs::write(fx.path(CLAUDE), "# Mine\n").unwrap();
            for _ in 0..2 {
                fx.apply(CLAUDE, BOTH);
                assert_eq!(fs::read_to_string(fx.path(CLAUDE)).unwrap(), "# Mine\n");
                assert!(!fx.state.instructions.contains_key("claude"));
                assert!(
                    fs::read_to_string(fx.path(CODEX))
                        .unwrap()
                        .contains("CLAUDE.md")
                );
            }
        }
    }
}
