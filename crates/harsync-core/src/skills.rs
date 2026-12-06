//! Skill discovery, first-level `follow_source_links`, merge-mode symlink
//! planning, safe orphan pruning, overlap detection, and target detachment.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Serialize;

use crate::config::Config;
use crate::harnesses;
use crate::paths::{Env, canonical_or_clean, expand_home, lexical_clean, same_path, sha256_hex};
use crate::resolve::{Resolution, ResolvedTarget};
use crate::state::{SkillLinkRecord, State};
use crate::{Code, Coded};

/// Nested harness dotdirs skipped during recursive skill discovery.
const TARGET_DOTDIRS: &[&str] = &[
    ".agents",
    ".claude",
    ".codex",
    ".config",
    ".cursor",
    ".gemini",
    ".github",
    ".kiro",
    ".omp",
    ".opencode",
    ".pi",
];

/// A single skill discovered under `skills.source`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscoveredSkill {
    /// Target link name (top-level folder name, or nested path joined with `__`).
    pub name: String,
    /// Relative path inside `skills.source` using forward slashes.
    pub rel_path: String,
    /// Logical path inside `skills.source` (`<source>/<rel_path>`), preserving
    /// first-level followed symlink identity.
    pub source_path: PathBuf,
    /// Optional `name:` field parsed from `SKILL.md` YAML frontmatter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frontmatter_name: Option<String>,
}

/// Warning emitted while walking `skills.source`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceWarning {
    /// A first-level symlink inside `skills.source` could not be resolved or read.
    UnavailableSourceLink {
        /// Entry name inside `skills.source`.
        name: String,
        /// Human-readable reason.
        reason: String,
    },
    /// A first-level symlink was refused because it points to source, an
    /// ancestor of source, or an active skill target directory.
    RefusedSourceLink {
        /// Entry name inside `skills.source`.
        name: String,
        /// Human-readable reason.
        reason: String,
    },
    /// A top-level directory inside `skills.source` contains no `SKILL.md` and
    /// no nested skills.
    EmptySkillDir {
        /// Entry name inside `skills.source`.
        name: String,
    },
}

/// Result of discovering skills in `skills.source`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Discovery {
    /// Expanded `skills.source` directory path.
    pub source_dir: PathBuf,
    /// Discovered skills sorted by link name.
    pub skills: Vec<DiscoveredSkill>,
    /// True when at least one followed first-level source link was unavailable;
    /// suppresses all orphan pruning for this run.
    pub source_incomplete: bool,
    /// Warnings encountered during discovery.
    pub warnings: Vec<SourceWarning>,
}

/// Planned action for a single entry inside one target skills directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SkillEntryAction {
    /// Create a new symlink to `source_path`.
    Link {
        /// Skill link name.
        name: String,
        /// Logical source skill directory.
        source_path: PathBuf,
    },
    /// Replace an existing broken or stale owned symlink to `source_path`.
    Relink {
        /// Skill link name.
        name: String,
        /// Logical source skill directory.
        source_path: PathBuf,
    },
    /// Symlink already points at `source_path` (adopted into state if unrecorded).
    Unchanged {
        /// Skill link name.
        name: String,
        /// Logical source skill directory.
        source_path: PathBuf,
        /// True when the link was already present on disk but not yet in `state.json`.
        adopt: bool,
    },
    /// Remove an orphan or broken owned symlink.
    Prune {
        /// Entry name being pruned.
        name: String,
        /// Reason this entry is eligible for pruning.
        reason: String,
    },
    /// Local real directory/file or foreign symlink conflicts with a source skill.
    ConflictLocal {
        /// Colliding skill name.
        name: String,
        /// Logical source skill directory that wants this name.
        source_path: PathBuf,
        /// Reason the existing entry is protected (requires `--force`).
        reason: String,
    },
    /// Unmanaged local entry kept untouched (harness-owned directory or live link).
    KeepLocal {
        /// Entry name kept on disk.
        name: String,
    },
    /// Broken symlink not created by `harsync` and not pointing into source.
    KeepForeignBroken {
        /// Entry name kept on disk.
        name: String,
    },
}

/// Planned skill operations for one configured target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TargetSkillsPlan {
    /// Target name (harness or account).
    pub target: String,
    /// Destination skills directory.
    pub target_dir: PathBuf,
    /// True when `skills = false` disables syncing on this target.
    pub disabled: bool,
    /// True when orphan pruning was suppressed because `discovery.source_incomplete` is true.
    pub prune_suppressed: bool,
    /// Whether `target_dir` will be created on apply.
    pub will_create_dir: bool,
    /// Planned actions sorted by entry name.
    pub entries: Vec<SkillEntryAction>,
}

impl TargetSkillsPlan {
    /// Returns true if applying this target plan will mutate the filesystem.
    pub fn has_changes(&self, force: bool) -> bool {
        (!self.disabled && self.will_create_dir)
            || self.entries.iter().any(|entry| match entry {
                SkillEntryAction::Link { .. }
                | SkillEntryAction::Relink { .. }
                | SkillEntryAction::Prune { .. } => true,
                SkillEntryAction::ConflictLocal { .. } => force,
                SkillEntryAction::Unchanged { .. }
                | SkillEntryAction::KeepLocal { .. }
                | SkillEntryAction::KeepForeignBroken { .. } => false,
            })
    }
}

/// Cross-target overlap warning between two enabled targets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverlapWarning {
    /// Target whose primary or scanned directory overlaps another target.
    pub target: String,
    /// Other enabled target whose primary directory is overlapped.
    pub other_target: String,
    /// Shared canonical path.
    pub path: PathBuf,
    /// Explanation of the overlap.
    pub reason: String,
}

/// Frontmatter `name:` collision between two discovered skills.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NameCollisionWarning {
    /// Shared frontmatter `name:` value.
    pub frontmatter_name: String,
    /// Skill link names that declare the same frontmatter `name:`.
    pub skills: Vec<String>,
}

/// Complete read-only plan for skill syncing across all configured targets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkillsPlan {
    /// Skill discovery output.
    pub discovery: Discovery,
    /// Per-target plans in configured order.
    pub targets: Vec<TargetSkillsPlan>,
    /// Cross-target path overlap warnings.
    pub overlaps: Vec<OverlapWarning>,
    /// Frontmatter `name:` collisions among discovered skills.
    pub name_collisions: Vec<NameCollisionWarning>,
}

/// Summary of applying a [`SkillsPlan`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct SkillsApplyReport {
    /// Number of newly linked skills.
    pub linked: usize,
    /// Number of relinked or force-replaced skills.
    pub relinked: usize,
    /// Number of pruned orphan links.
    pub pruned: usize,
    /// Number of skipped local conflicts (when `force == false`).
    pub skipped_conflicts: usize,
    /// Number of unchanged skills.
    pub unchanged: usize,
}

/// Summary of detaching `harsync`-owned links from a target directory.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct DetachReport {
    /// True when detachment was skipped because another enabled target shares the folder.
    pub shared_noop: bool,
    /// Entry names removed.
    pub removed: Vec<String>,
    /// Entry names preserved (local directories or external symlinks).
    pub kept: Vec<String>,
}

/// Discovers skills inside `source_dir`, optionally following safe first-level symlinks.
pub fn discover_skills(
    source_dir: &Path,
    follow_source_links: bool,
    active_target_dirs: &[PathBuf],
) -> anyhow::Result<Discovery> {
    let source_clean = lexical_clean(source_dir);
    let mut discovery = Discovery {
        source_dir: source_clean.clone(),
        skills: Vec::new(),
        source_incomplete: false,
        warnings: Vec::new(),
    };

    if !source_clean.exists() {
        return Err(anyhow::Error::new(
            Coded::new(
                Code::ConfigInvalid,
                format!(
                    "skills source directory does not exist: {}",
                    source_clean.display()
                ),
            )
            .with("path", source_clean.display().to_string()),
        ));
    }

    let source_meta = fs::metadata(&source_clean)
        .with_context(|| format!("reading skills source {}", source_clean.display()))?;
    if !source_meta.is_dir() {
        return Err(anyhow::Error::new(
            Coded::new(
                Code::ConfigInvalid,
                format!(
                    "skills source is not a directory: {}",
                    source_clean.display()
                ),
            )
            .with("path", source_clean.display().to_string()),
        ));
    }

    let canon_source = canonical_or_clean(&source_clean);
    let canon_targets: Vec<PathBuf> = active_target_dirs
        .iter()
        .map(|p| canonical_or_clean(p))
        .collect();

    let mut top_entries: Vec<_> = fs::read_dir(&source_clean)
        .with_context(|| format!("reading {}", source_clean.display()))?
        .filter_map(Result::ok)
        .collect();
    top_entries.sort_by_key(|e| e.file_name());

    for entry in top_entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let logical_path = source_clean.join(&name);
        let lmeta = match fs::symlink_metadata(&logical_path) {
            Ok(m) => m,
            Err(_) => continue,
        };

        let mut found_under_top = 0usize;
        if lmeta.file_type().is_symlink() {
            if !follow_source_links {
                continue;
            }
            match check_first_level_link(&logical_path, &canon_source, &canon_targets) {
                FirstLevelLink::FollowDir(real_dir) => {
                    walk_directory(
                        &real_dir,
                        &logical_path,
                        &name,
                        &mut discovery.skills,
                        &mut found_under_top,
                    )?;
                }
                FirstLevelLink::FileEntry => {
                    // Symlink to a regular file stays an ordinary non-skill entry.
                }
                FirstLevelLink::Refused(reason) => {
                    discovery
                        .warnings
                        .push(SourceWarning::RefusedSourceLink { name, reason });
                }
                FirstLevelLink::Unavailable(reason) => {
                    discovery.source_incomplete = true;
                    discovery
                        .warnings
                        .push(SourceWarning::UnavailableSourceLink { name, reason });
                }
            }
        } else if lmeta.file_type().is_dir() {
            walk_directory(
                &logical_path,
                &logical_path,
                &name,
                &mut discovery.skills,
                &mut found_under_top,
            )?;
            if found_under_top == 0 {
                discovery
                    .warnings
                    .push(SourceWarning::EmptySkillDir { name });
            }
        }
    }

    discovery.skills.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(discovery)
}

enum FirstLevelLink {
    FollowDir(PathBuf),
    FileEntry,
    Refused(String),
    Unavailable(String),
}

/// Checks safety guards for a first-level symlink inside `skills.source` BEFORE
/// calling `fs::metadata`, ensuring links onto not-yet-created targets are
/// classified as overlap refusals rather than unavailable inventories.
fn check_first_level_link(
    link_path: &Path,
    canon_source: &Path,
    canon_targets: &[PathBuf],
) -> FirstLevelLink {
    let raw_target = match fs::read_link(link_path) {
        Ok(t) => t,
        Err(err) => return FirstLevelLink::Unavailable(format!("cannot read symlink: {err}")),
    };
    let resolved_target = if raw_target.is_absolute() {
        canonical_or_clean(&raw_target)
    } else {
        let parent = link_path.parent().unwrap_or(canon_source);
        canonical_or_clean(&parent.join(&raw_target))
    };

    // Guard 1: target is source itself or an ancestor of source.
    if is_within(canon_source, &resolved_target) {
        return FirstLevelLink::Refused(format!(
            "points to skills source or an ancestor ({})",
            resolved_target.display()
        ));
    }

    // Guard 2: target overlaps any active skill target directory.
    for target_dir in canon_targets {
        if is_within(target_dir, &resolved_target) || is_within(&resolved_target, target_dir) {
            return FirstLevelLink::Refused(format!(
                "overlaps active skills target {}",
                target_dir.display()
            ));
        }
    }

    // Now stat the target: missing or unreadable marks discovery incomplete.
    let meta = match fs::metadata(link_path) {
        Ok(m) => m,
        Err(err) => {
            return FirstLevelLink::Unavailable(format!("symlink target unavailable: {err}"));
        }
    };
    if !meta.is_dir() {
        return FirstLevelLink::FileEntry;
    }

    // Verify directory is actually readable.
    if let Err(err) = fs::read_dir(&resolved_target) {
        return FirstLevelLink::Unavailable(format!("cannot read linked directory: {err}"));
    }

    FirstLevelLink::FollowDir(resolved_target)
}

fn walk_directory(
    real_dir: &Path,
    logical_dir: &Path,
    rel_prefix: &str,
    out: &mut Vec<DiscoveredSkill>,
    found_count: &mut usize,
) -> anyhow::Result<()> {
    let skill_md = real_dir.join("SKILL.md");
    if is_regular_file(&skill_md) {
        let frontmatter_name = parse_frontmatter_name(&skill_md);
        out.push(DiscoveredSkill {
            name: rel_prefix.replace('/', "__"),
            rel_path: rel_prefix.to_string(),
            source_path: logical_dir.to_path_buf(),
            frontmatter_name,
        });
        *found_count += 1;
        return Ok(());
    }

    let mut children: Vec<_> = fs::read_dir(real_dir)
        .with_context(|| format!("reading {}", real_dir.display()))?
        .filter_map(Result::ok)
        .collect();
    children.sort_by_key(|e| e.file_name());

    for child in children {
        let child_name = child.file_name().to_string_lossy().into_owned();
        if child_name.starts_with('.') || TARGET_DOTDIRS.contains(&child_name.as_str()) {
            continue;
        }
        let child_real = real_dir.join(&child_name);
        let Ok(lmeta) = fs::symlink_metadata(&child_real) else {
            continue;
        };
        // Deeper symlinks are never followed (one-hop first-level rule).
        if lmeta.file_type().is_symlink() || !lmeta.file_type().is_dir() {
            continue;
        }
        let child_logical = logical_dir.join(&child_name);
        let child_rel = format!("{rel_prefix}/{child_name}");
        walk_directory(&child_real, &child_logical, &child_rel, out, found_count)?;
    }

    Ok(())
}

/// Builds a pure read-only [`SkillsPlan`] across all targets in `config.skills`.
pub fn plan_skills(
    config: &Config,
    resolution: &Resolution,
    state: &State,
    env: &Env,
) -> anyhow::Result<Option<SkillsPlan>> {
    let Some(skills_cfg) = &config.skills else {
        return Ok(None);
    };

    let source_dir = expand_home(&skills_cfg.source, &env.home);
    let resolved_targets: Vec<&ResolvedTarget> = resolution.targets.values().collect();

    let active_dirs: Vec<PathBuf> = resolved_targets
        .iter()
        .filter(|t| t.skills_enabled)
        .map(|t| t.skills_dir.clone())
        .collect();

    let discovery = discover_skills(&source_dir, skills_cfg.follow_source_links, &active_dirs)?;

    let skill_map: BTreeMap<&str, &DiscoveredSkill> = discovery
        .skills
        .iter()
        .map(|s| (s.name.as_str(), s))
        .collect();

    let mut target_plans = Vec::new();
    let mut scope_discoveries: BTreeMap<String, Discovery> = BTreeMap::new();
    for target in &resolved_targets {
        let owned = state.skills.get(&target.name);
        if !target.skills_enabled {
            let entries = plan_detached_owned_prunes(&target.skills_dir, owned, &active_dirs);
            target_plans.push(TargetSkillsPlan {
                target: target.name.clone(),
                target_dir: target.skills_dir.clone(),
                disabled: true,
                prune_suppressed: false,
                will_create_dir: false,
                entries,
            });
            continue;
        }

        let Some(target_skills_cfg) = config.skills_for_scope(&target.scope_id) else {
            // Isolated scope with no [skills] declaration: never leak root skills into it.
            let entries = plan_detached_owned_prunes(&target.skills_dir, owned, &active_dirs);
            target_plans.push(TargetSkillsPlan {
                target: target.name.clone(),
                target_dir: target.skills_dir.clone(),
                disabled: true,
                prune_suppressed: false,
                will_create_dir: false,
                entries,
            });
            continue;
        };
        if target.scope_id == crate::config::ROOT_SCOPE {
            let plan = plan_single_target(
                target,
                &source_dir,
                &skill_map,
                owned,
                discovery.source_incomplete,
            )?;
            target_plans.push(plan);
        } else {
            let scope_source = expand_home(&target_skills_cfg.source, &env.home);
            if !scope_discoveries.contains_key(&target.scope_id) {
                let d = discover_skills(
                    &scope_source,
                    target_skills_cfg.follow_source_links,
                    &active_dirs,
                )?;
                scope_discoveries.insert(target.scope_id.clone(), d);
            }
            let scope_disc = &scope_discoveries[&target.scope_id];
            let scope_skill_map: BTreeMap<&str, &DiscoveredSkill> = scope_disc
                .skills
                .iter()
                .map(|s| (s.name.as_str(), s))
                .collect();
            let plan = plan_single_target(
                target,
                &scope_source,
                &scope_skill_map,
                owned,
                scope_disc.source_incomplete,
            )?;
            target_plans.push(plan);
        }
    }

    // Also prune owned skill symlinks for targets previously managed in state
    // that were removed from `[harnesses]`.
    for (old_target, old_owned) in &state.skills {
        if resolution.targets.contains_key(old_target) || old_owned.is_empty() {
            continue;
        }
        let Some(target_dir) = old_owned
            .values()
            .next()
            .and_then(|rec| Path::new(&rec.target_path).parent())
            .map(Path::to_path_buf)
        else {
            continue;
        };
        let entries = plan_detached_owned_prunes(&target_dir, Some(old_owned), &active_dirs);
        if !entries.is_empty() {
            target_plans.push(TargetSkillsPlan {
                target: old_target.clone(),
                target_dir,
                disabled: true,
                prune_suppressed: false,
                will_create_dir: false,
                entries,
            });
        }
    }

    let overlaps = detect_overlaps(&resolved_targets, &source_dir);
    let name_collisions = detect_name_collisions(&discovery.skills);

    Ok(Some(SkillsPlan {
        discovery,
        targets: target_plans,
        overlaps,
        name_collisions,
    }))
}

fn plan_detached_owned_prunes(
    target_dir: &Path,
    owned: Option<&BTreeMap<String, SkillLinkRecord>>,
    active_dirs: &[PathBuf],
) -> Vec<SkillEntryAction> {
    let Some(owned) = owned else {
        return Vec::new();
    };
    if owned.is_empty() || active_dirs.iter().any(|dir| same_path(dir, target_dir)) {
        return Vec::new();
    }
    let mut entries = Vec::new();
    for name in owned.keys() {
        let entry_path = target_dir.join(name);
        if fs::symlink_metadata(&entry_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            entries.push(SkillEntryAction::Prune {
                name: name.clone(),
                reason: "owned link in disabled or auto-scanned skill target".to_string(),
            });
        }
    }
    entries.sort_by(|a, b| entry_name(a).cmp(entry_name(b)));
    entries
}

fn plan_single_target(
    target: &ResolvedTarget,
    source_dir: &Path,
    desired: &BTreeMap<&str, &DiscoveredSkill>,
    owned: Option<&BTreeMap<String, SkillLinkRecord>>,
    source_incomplete: bool,
) -> anyhow::Result<TargetSkillsPlan> {
    let target_dir = &target.skills_dir;
    let mut entries = Vec::new();

    // Check target root: missing dir -> will_create_dir; broken link or non-dir -> error.
    let target_exists = match fs::symlink_metadata(target_dir) {
        Ok(lmeta) => {
            if lmeta.file_type().is_symlink() {
                match fs::metadata(target_dir) {
                    Ok(m) if m.is_dir() => true,
                    _ => {
                        return Err(anyhow::Error::new(Coded::new(
                            Code::Conflict,
                            format!(
                                "skills target {} is a broken symlink or points to a non-directory",
                                target_dir.display()
                            ),
                        )));
                    }
                }
            } else if lmeta.file_type().is_dir() {
                true
            } else {
                return Err(anyhow::Error::new(Coded::new(
                    Code::Conflict,
                    format!(
                        "skills target {} exists and is not a directory",
                        target_dir.display()
                    ),
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(err).with_context(|| format!("inspecting {}", target_dir.display()));
        }
    };

    let mut seen_on_disk = BTreeSet::new();

    if target_exists {
        let mut disk_entries: Vec<_> = fs::read_dir(target_dir)
            .with_context(|| format!("reading {}", target_dir.display()))?
            .filter_map(Result::ok)
            .collect();
        disk_entries.sort_by_key(|e| e.file_name());

        for disk_entry in disk_entries {
            let name = disk_entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            seen_on_disk.insert(name.clone());
            let entry_path = target_dir.join(&name);
            let is_owned = owned.is_some_and(|m| m.contains_key(&name));

            if let Some(skill) = desired.get(name.as_str()) {
                entries.push(classify_desired_entry(
                    &name,
                    &entry_path,
                    skill,
                    source_dir,
                    is_owned,
                ));
            } else if source_incomplete {
                // Prune suppression: keep every existing entry untouched.
                entries.push(SkillEntryAction::KeepLocal { name });
            } else {
                entries.push(classify_orphan_entry(
                    &name,
                    &entry_path,
                    source_dir,
                    is_owned,
                ));
            }
        }
    }

    for (name, skill) in desired {
        if !seen_on_disk.contains(*name) {
            entries.push(SkillEntryAction::Link {
                name: (*name).to_string(),
                source_path: skill.source_path.clone(),
            });
        }
    }

    entries.sort_by(|a, b| entry_name(a).cmp(entry_name(b)));

    Ok(TargetSkillsPlan {
        target: target.name.clone(),
        target_dir: target_dir.clone(),
        disabled: false,
        prune_suppressed: source_incomplete,
        will_create_dir: !target_exists,
        entries,
    })
}

fn classify_desired_entry(
    name: &str,
    entry_path: &Path,
    skill: &DiscoveredSkill,
    source_dir: &Path,
    is_owned: bool,
) -> SkillEntryAction {
    let Ok(lmeta) = fs::symlink_metadata(entry_path) else {
        return SkillEntryAction::Link {
            name: name.to_string(),
            source_path: skill.source_path.clone(),
        };
    };

    if lmeta.file_type().is_symlink() {
        let resolved = resolve_symlink_destination(entry_path);
        let points_at_desired = resolved
            .as_deref()
            .is_some_and(|dest| same_path(dest, &skill.source_path));
        if points_at_desired && entry_path.exists() {
            return SkillEntryAction::Unchanged {
                name: name.to_string(),
                source_path: skill.source_path.clone(),
                adopt: !is_owned,
            };
        }

        let into_source = links_into_source(entry_path, source_dir);
        let broken = !entry_path.exists();
        if is_owned || (into_source && broken) || into_source {
            return SkillEntryAction::Relink {
                name: name.to_string(),
                source_path: skill.source_path.clone(),
            };
        }

        return SkillEntryAction::ConflictLocal {
            name: name.to_string(),
            source_path: skill.source_path.clone(),
            reason: "existing symlink points outside skills source".to_string(),
        };
    }

    SkillEntryAction::ConflictLocal {
        name: name.to_string(),
        source_path: skill.source_path.clone(),
        reason: "existing local file or directory is not managed by harsync".to_string(),
    }
}

/// Applies the exact orphan link truth table:
/// - Symlink into source + broken -> Prune
/// - Symlink into source + live + owned -> Prune
/// - Symlink into source + live + unowned -> KeepLocal (user's own wiring)
/// - External symlink + broken + owned -> Prune
/// - External symlink + broken + unowned -> KeepForeignBroken
/// - External symlink + live -> KeepLocal
/// - Real directory/file -> KeepLocal
fn classify_orphan_entry(
    name: &str,
    entry_path: &Path,
    source_dir: &Path,
    is_owned: bool,
) -> SkillEntryAction {
    let Ok(lmeta) = fs::symlink_metadata(entry_path) else {
        return SkillEntryAction::KeepLocal {
            name: name.to_string(),
        };
    };

    if !lmeta.file_type().is_symlink() {
        return SkillEntryAction::KeepLocal {
            name: name.to_string(),
        };
    }

    let into_source = links_into_source(entry_path, source_dir);
    let broken = !entry_path.exists();

    match (into_source, broken, is_owned) {
        (true, true, _) => SkillEntryAction::Prune {
            name: name.to_string(),
            reason: "broken symlink to source".to_string(),
        },
        (true, false, true) => SkillEntryAction::Prune {
            name: name.to_string(),
            reason: "orphan symlink to source".to_string(),
        },
        (true, false, false) => SkillEntryAction::KeepLocal {
            name: name.to_string(),
        },
        (false, true, true) => SkillEntryAction::Prune {
            name: name.to_string(),
            reason: "broken owned external symlink".to_string(),
        },
        (false, true, false) => SkillEntryAction::KeepForeignBroken {
            name: name.to_string(),
        },
        (false, false, _) => SkillEntryAction::KeepLocal {
            name: name.to_string(),
        },
    }
}

/// Applies a [`SkillsPlan`], updating `state.skills` in memory (caller saves `state.json` once).
pub fn apply_skills(
    plan: &SkillsPlan,
    state: &mut State,
    force: bool,
) -> anyhow::Result<SkillsApplyReport> {
    let mut report = SkillsApplyReport::default();

    for target_plan in &plan.targets {
        if target_plan.disabled {
            let mut pruned_any = false;
            for entry in &target_plan.entries {
                if let SkillEntryAction::Prune { name, .. } = entry {
                    let link_path = target_plan.target_dir.join(name);
                    remove_symlink(&link_path)?;
                    if let Some(owned) = state.skills.get_mut(&target_plan.target) {
                        owned.remove(name);
                    }
                    report.pruned += 1;
                    pruned_any = true;
                }
            }
            if pruned_any || state.skills.contains_key(&target_plan.target) {
                state.skills.remove(&target_plan.target);
            }
            continue;
        }
        if target_plan.will_create_dir {
            fs::create_dir_all(&target_plan.target_dir).with_context(|| {
                format!(
                    "creating skills directory {}",
                    target_plan.target_dir.display()
                )
            })?;
        }

        let owned = state.skills.entry(target_plan.target.clone()).or_default();

        for entry in &target_plan.entries {
            match entry {
                SkillEntryAction::Link { name, source_path } => {
                    let link_path = target_plan.target_dir.join(name);
                    create_dir_symlink(source_path, &link_path)?;
                    owned.insert(
                        name.clone(),
                        SkillLinkRecord {
                            source_path: source_path.display().to_string(),
                            target_path: link_path.display().to_string(),
                        },
                    );
                    report.linked += 1;
                }
                SkillEntryAction::Relink { name, source_path } => {
                    let link_path = target_plan.target_dir.join(name);
                    remove_symlink(&link_path)?;
                    create_dir_symlink(source_path, &link_path)?;
                    owned.insert(
                        name.clone(),
                        SkillLinkRecord {
                            source_path: source_path.display().to_string(),
                            target_path: link_path.display().to_string(),
                        },
                    );
                    report.relinked += 1;
                }
                SkillEntryAction::Unchanged {
                    name,
                    source_path,
                    adopt,
                } => {
                    if *adopt {
                        let link_path = target_plan.target_dir.join(name);
                        owned.insert(
                            name.clone(),
                            SkillLinkRecord {
                                source_path: source_path.display().to_string(),
                                target_path: link_path.display().to_string(),
                            },
                        );
                    }
                    report.unchanged += 1;
                }
                SkillEntryAction::Prune { name, .. } => {
                    let link_path = target_plan.target_dir.join(name);
                    remove_symlink(&link_path)?;
                    owned.remove(name);
                    report.pruned += 1;
                }
                SkillEntryAction::ConflictLocal {
                    name, source_path, ..
                } => {
                    if force {
                        let link_path = target_plan.target_dir.join(name);
                        replace_with_link_safely(&link_path, source_path)?;
                        owned.insert(
                            name.clone(),
                            SkillLinkRecord {
                                source_path: source_path.display().to_string(),
                                target_path: link_path.display().to_string(),
                            },
                        );
                        report.relinked += 1;
                    } else {
                        report.skipped_conflicts += 1;
                    }
                }
                SkillEntryAction::KeepLocal { .. } | SkillEntryAction::KeepForeignBroken { .. } => {
                }
            }
        }
    }

    Ok(report)
}

/// Detaches `harsync`-owned skill links from `target_name` (for example when
/// `skills = false` is set), preserving local entries, external links, and
/// shared directories kept by another enabled target.
pub fn detach_skills_target(
    target_name: &str,
    config: &Config,
    resolution: &Resolution,
    state: &mut State,
    env: &Env,
) -> anyhow::Result<DetachReport> {
    let target = resolution.get(target_name).ok_or_else(|| {
        Coded::new(
            Code::HarnessNotFound,
            format!("unknown target '{target_name}'"),
        )
    })?;

    // No-op if another enabled harness shares the same canonical folder.
    for other in resolution.targets.values() {
        if other.name != target.name
            && other.skills_enabled
            && same_path(&other.skills_dir, &target.skills_dir)
        {
            return Ok(DetachReport {
                shared_noop: true,
                removed: Vec::new(),
                kept: Vec::new(),
            });
        }
    }

    let source_dir = config
        .skills
        .as_ref()
        .map(|s| expand_home(&s.source, &env.home));

    let mut report = DetachReport::default();
    if !target.skills_dir.is_dir() {
        state.skills.remove(&target.name);
        return Ok(report);
    }

    let owned = state.skills.get(&target.name).cloned().unwrap_or_default();
    let mut entries: Vec<_> = fs::read_dir(&target.skills_dir)
        .with_context(|| format!("reading {}", target.skills_dir.display()))?
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = target.skills_dir.join(&name);
        let Ok(lmeta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let is_owned = owned.contains_key(&name);
        let into_source = source_dir
            .as_deref()
            .is_some_and(|src| links_into_source(&path, src));

        if lmeta.file_type().is_symlink() && (is_owned || into_source) {
            remove_symlink(&path)?;
            report.removed.push(name);
        } else {
            report.kept.push(name);
        }
    }

    state.skills.remove(&target.name);
    Ok(report)
}

/// Replaces an existing local directory, file, or foreign symlink with a link
/// via atomic park-and-rollback so a failed link creation never loses data.
fn replace_with_link_safely(link_path: &Path, source_path: &Path) -> anyhow::Result<()> {
    let parent = link_path
        .parent()
        .context("skill link path has no parent")?;
    let base = link_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("skill");
    let hash = &sha256_hex(base.as_bytes())[..12];
    let parked = parent.join(format!(".harsync-replaced-{hash}"));
    if fs::symlink_metadata(&parked).is_ok() {
        return Err(anyhow::Error::new(Coded::new(
            Code::Conflict,
            format!(
                "refusing to replace {}: leftover parked path {} already exists",
                link_path.display(),
                parked.display()
            ),
        )));
    }

    fs::rename(link_path, &parked)
        .with_context(|| format!("parking existing entry {}", link_path.display()))?;

    if let Err(err) = create_dir_symlink(source_path, link_path) {
        let _ = fs::rename(&parked, link_path);
        return Err(err);
    }

    let parked_meta = fs::symlink_metadata(&parked)?;
    if parked_meta.file_type().is_dir() && !parked_meta.file_type().is_symlink() {
        fs::remove_dir_all(&parked)
            .with_context(|| format!("removing parked directory {}", parked.display()))?;
    } else {
        fs::remove_file(&parked)
            .with_context(|| format!("removing parked entry {}", parked.display()))?;
    }
    Ok(())
}

fn detect_overlaps(targets: &[&ResolvedTarget], source_dir: &Path) -> Vec<OverlapWarning> {
    let enabled: Vec<&ResolvedTarget> = targets
        .iter()
        .copied()
        .filter(|t| t.skills_enabled)
        .collect();
    let mut warnings = Vec::new();

    for (i, a) in enabled.iter().enumerate() {
        // Warn if a target's primary directory IS the source directory itself.
        if same_path(&a.skills_dir, source_dir) {
            warnings.push(OverlapWarning {
                target: a.name.clone(),
                other_target: "source".into(),
                path: a.skills_dir.clone(),
                reason: "target skills directory is the same as skills.source; remove it from skills.targets".into(),
            });
        }

        for b in enabled.iter().skip(i + 1) {
            if same_path(&a.skills_dir, &b.skills_dir) {
                warnings.push(OverlapWarning {
                    target: a.name.clone(),
                    other_target: b.name.clone(),
                    path: a.skills_dir.clone(),
                    reason: "both targets write to the same skills directory".into(),
                });
            }
        }

        // Cross-target scan overlap: does `a` scan `b.skills_dir`?
        let dedupes = harnesses::find(&a.agent).is_some_and(|spec| spec.one_skill_per_name);
        if dedupes {
            // `one_skill_per_name` runtimes deduplicate identical skills cleanly.
            continue;
        }
        for b in &enabled {
            if a.name == b.name || same_path(&a.skills_dir, &b.skills_dir) {
                continue;
            }
            if a.scan_paths
                .iter()
                .any(|scan| same_path(scan, &b.skills_dir))
            {
                warnings.push(OverlapWarning {
                    target: a.name.clone(),
                    other_target: b.name.clone(),
                    path: b.skills_dir.clone(),
                    reason: format!(
                        "{} also scans {} (written by {}), so skills may appear twice",
                        a.name,
                        b.skills_dir.display(),
                        b.name
                    ),
                });
            }
        }
    }

    warnings
}

fn detect_name_collisions(skills: &[DiscoveredSkill]) -> Vec<NameCollisionWarning> {
    let mut by_name: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for skill in skills {
        if let Some(fm_name) = skill.frontmatter_name.as_deref() {
            by_name.entry(fm_name).or_default().push(skill.name.clone());
        }
    }
    by_name
        .into_iter()
        .filter(|(_, list)| list.len() > 1)
        .map(|(frontmatter_name, skills)| NameCollisionWarning {
            frontmatter_name: frontmatter_name.to_string(),
            skills,
        })
        .collect()
}

fn entry_name(action: &SkillEntryAction) -> &str {
    match action {
        SkillEntryAction::Link { name, .. }
        | SkillEntryAction::Relink { name, .. }
        | SkillEntryAction::Unchanged { name, .. }
        | SkillEntryAction::Prune { name, .. }
        | SkillEntryAction::ConflictLocal { name, .. }
        | SkillEntryAction::KeepLocal { name }
        | SkillEntryAction::KeepForeignBroken { name } => name,
    }
}

fn is_regular_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn parse_frontmatter_name(skill_md: &Path) -> Option<String> {
    let content = fs::read_to_string(skill_md).ok()?;
    let mut lines = content.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("name:") {
            let value = rest.trim().trim_matches('"').trim_matches('\'');
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn resolve_symlink_destination(link_path: &Path) -> Option<PathBuf> {
    let raw = fs::read_link(link_path).ok()?;
    let resolved = if raw.is_absolute() {
        raw
    } else {
        link_path.parent()?.join(raw)
    };
    Some(lexical_clean(&resolved))
}

fn links_into_source(link_path: &Path, source_dir: &Path) -> bool {
    let Some(dest) = resolve_symlink_destination(link_path) else {
        return false;
    };
    let clean_source = lexical_clean(source_dir);
    if is_within(&dest, &clean_source) {
        return true;
    }
    let canon_dest = canonical_or_clean(&dest);
    let canon_source = canonical_or_clean(source_dir);
    is_within(&canon_dest, &canon_source)
}

fn is_within(child: &Path, parent: &Path) -> bool {
    let c = lexical_clean(child);
    let p = lexical_clean(parent);
    c == p || c.starts_with(&p)
}

fn create_dir_symlink(source: &Path, link: &Path) -> anyhow::Result<()> {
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
        std::os::windows::fs::symlink_dir(source, link).with_context(|| {
            format!(
                "creating directory symlink {} -> {}",
                link.display(),
                source.display()
            )
        })
    }
}

fn remove_symlink(link: &Path) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        if fs::remove_dir(link).is_ok() {
            return Ok(());
        }
    }
    fs::remove_file(link).with_context(|| format!("removing symlink {}", link.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::resolve_targets;

    fn write_skill(root: &Path, rel: &str, name: &str) {
        let dir = root.join(rel);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\n---\n# {name}\n"),
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn merge_links_adopt_and_prune_follow_orphan_truth_table() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let src = home.join(".agents").join("skills");
        write_skill(&src, "alpha", "alpha");
        write_skill(&src, "beta", "beta");

        let cfg = Config::parse(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses.claude]
"#,
        )
        .unwrap();
        let env = Env::isolated(home);
        let res = resolve_targets(&cfg, &env).unwrap();
        let mut state = State::default();

        // First sync links alpha and beta.
        let plan = plan_skills(&cfg, &res, &state, &env).unwrap().unwrap();
        let report = apply_skills(&plan, &mut state, false).unwrap();
        assert_eq!(report.linked, 2);

        let claude_dir = home.join(".claude").join("skills");
        assert!(claude_dir.join("alpha").is_symlink());
        assert!(claude_dir.join("beta").is_symlink());
        assert!(state.skills["claude"].contains_key("alpha"));

        // Add harness-owned local dir, live external link, unowned broken external link,
        // and unowned live link to source.
        fs::create_dir_all(claude_dir.join("local-only")).unwrap();
        let external = home.join("external-skill");
        fs::create_dir_all(&external).unwrap();
        std::os::unix::fs::symlink(&external, claude_dir.join("ext-live")).unwrap();
        std::os::unix::fs::symlink(home.join("missing-ext"), claude_dir.join("ext-broken"))
            .unwrap();
        write_skill(&src, "extra-unowned", "extra-unowned");
        let manual = src.join("manual-dir");
        fs::create_dir_all(&manual).unwrap();
        std::os::unix::fs::symlink(&manual, claude_dir.join("manual-link")).unwrap();

        // Remove beta from source -> owned orphan symlink must be pruned.
        fs::remove_dir_all(src.join("beta")).unwrap();

        let plan2 = plan_skills(&cfg, &res, &state, &env).unwrap().unwrap();
        let report2 = apply_skills(&plan2, &mut state, false).unwrap();
        assert_eq!(report2.pruned, 1);
        assert!(!claude_dir.join("beta").exists());
        assert!(claude_dir.join("local-only").is_dir());
        assert!(claude_dir.join("ext-live").is_symlink());
        assert!(claude_dir.join("ext-broken").is_symlink());
        assert!(claude_dir.join("manual-link").is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn follow_source_links_preserves_logical_identity_and_suppresses_prune_when_broken() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let src = home.join(".agents").join("skills");
        fs::create_dir_all(&src).unwrap();

        let external_repo = home.join("external-repo");
        write_skill(&external_repo, "my-diagrams", "my-diagrams");
        std::os::unix::fs::symlink(external_repo.join("my-diagrams"), src.join("my-diagrams"))
            .unwrap();
        write_skill(&src, "local-skill", "local-skill");

        let cfg = Config::parse(
            r#"
[skills]
source = "~/.agents/skills"
follow_source_links = true

[harnesses.claude]
"#,
        )
        .unwrap();
        let env = Env::isolated(home);
        let res = resolve_targets(&cfg, &env).unwrap();
        let mut state = State::default();

        let plan = plan_skills(&cfg, &res, &state, &env).unwrap().unwrap();
        assert!(!plan.discovery.source_incomplete);
        assert_eq!(plan.discovery.skills.len(), 2);
        let diag = plan
            .discovery
            .skills
            .iter()
            .find(|s| s.name == "my-diagrams")
            .unwrap();
        // Logical identity inside skills.source is preserved.
        assert_eq!(diag.source_path, src.join("my-diagrams"));
        apply_skills(&plan, &mut state, false).unwrap();

        // Break the linked external repo -> discovery is incomplete and pruning is suppressed!
        fs::remove_dir_all(&external_repo).unwrap();
        let plan2 = plan_skills(&cfg, &res, &state, &env).unwrap().unwrap();
        assert!(plan2.discovery.source_incomplete);
        assert!(plan2.targets[0].prune_suppressed);
        let report2 = apply_skills(&plan2, &mut state, false).unwrap();
        assert_eq!(report2.pruned, 0);
        // Existing link in ~/.claude/skills/my-diagrams was NOT pruned.
        assert!(fs::symlink_metadata(home.join(".claude/skills/my-diagrams")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn follow_source_links_guards_reject_ancestor_and_target_overlap() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let src = home.join(".agents").join("skills");
        fs::create_dir_all(&src).unwrap();

        // Link pointing to ancestor (~/.agents) and link pointing to active target (~/.claude/skills).
        std::os::unix::fs::symlink(home.join(".agents"), src.join("loop-up")).unwrap();
        std::os::unix::fs::symlink(home.join(".claude/skills"), src.join("to-target")).unwrap();

        let disc = discover_skills(&src, true, &[home.join(".claude/skills")]).unwrap();
        assert!(!disc.source_incomplete);
        assert_eq!(disc.warnings.len(), 2);
        assert!(
            disc.warnings
                .iter()
                .all(|w| matches!(w, SourceWarning::RefusedSourceLink { .. }))
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_conflict_is_protected_until_force_and_detach_respects_shared_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let src = home.join(".agents").join("skills");
        write_skill(&src, "alpha", "alpha");

        let claude_dir = home.join(".claude").join("skills");
        fs::create_dir_all(claude_dir.join("alpha")).unwrap();
        fs::write(claude_dir.join("alpha/notes.txt"), "keep me").unwrap();

        let cfg = Config::parse(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses.claude]
"#,
        )
        .unwrap();
        let env = Env::isolated(home);
        let res = resolve_targets(&cfg, &env).unwrap();
        let mut state = State::default();

        // Without --force: local dir is kept untouched.
        let plan = plan_skills(&cfg, &res, &state, &env).unwrap().unwrap();
        let rep = apply_skills(&plan, &mut state, false).unwrap();
        assert_eq!(rep.skipped_conflicts, 1);
        assert!(claude_dir.join("alpha/notes.txt").is_file());

        // With --force: safely replaced with symlink.
        let rep_force = apply_skills(&plan, &mut state, true).unwrap();
        assert_eq!(rep_force.relinked, 1);
        assert!(claude_dir.join("alpha").is_symlink());

        // Detaching claude removes only our link, leaving local files intact.
        fs::create_dir_all(claude_dir.join("my-local")).unwrap();
        let detached = detach_skills_target("claude", &cfg, &res, &mut state, &env).unwrap();
        assert!(!detached.shared_noop);
        assert_eq!(detached.removed, vec!["alpha"]);
        assert_eq!(detached.kept, vec!["my-local"]);
    }

    #[test]
    fn one_skill_per_name_suppresses_false_overlap_warnings_and_detects_name_collisions() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let src = home.join(".agents").join("skills");
        write_skill(&src, "group-a/dup", "shared-name");
        write_skill(&src, "group-b/dup", "shared-name");

        let cfg = Config::parse(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses.claude]
[harnesses.opencode]
skills = true
[harnesses.antigravity]
skills = true
"#,
        )
        .unwrap();
        let env = Env::isolated(home);
        let res = resolve_targets(&cfg, &env).unwrap();
        let state = State::default();

        let plan = plan_skills(&cfg, &res, &state, &env).unwrap().unwrap();
        // OpenCode and Antigravity both set one_skill_per_name = true -> no false overlap warnings.
        assert!(plan.overlaps.is_empty());
        assert_eq!(plan.name_collisions.len(), 1);
        assert_eq!(plan.name_collisions[0].frontmatter_name, "shared-name");
    }

    #[test]
    fn switching_target_to_auto_scanned_or_disabled_prunes_owned_links_only() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let src = home.join(".agents").join("skills");
        write_skill(&src, "alpha", "alpha");
        let env = Env::isolated(home);
        let mut state = State::default();

        // Start with explicit skills = true on antigravity -> links into ~/.gemini/config/skills.
        let cfg_on = Config::parse(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses]
antigravity = { skills = true }
"#,
        )
        .unwrap();
        let res_on = resolve_targets(&cfg_on, &env).unwrap();
        let plan_on = plan_skills(&cfg_on, &res_on, &state, &env)
            .unwrap()
            .unwrap();
        let rep_on = apply_skills(&plan_on, &mut state, false).unwrap();
        assert_eq!(rep_on.linked, 1);

        let agy_dir = home.join(".gemini/config/skills");
        assert!(agy_dir.join("alpha").is_symlink());
        fs::create_dir_all(agy_dir.join("local-only")).unwrap();

        // Switch antigravity back to auto-scanned (`antigravity = true`).
        let cfg_auto = Config::parse(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses]
antigravity = true
"#,
        )
        .unwrap();
        let res_auto = resolve_targets(&cfg_auto, &env).unwrap();
        let plan_auto = plan_skills(&cfg_auto, &res_auto, &state, &env)
            .unwrap()
            .unwrap();
        assert!(plan_auto.targets.iter().any(|t| t.has_changes(false)));
        let rep_auto = apply_skills(&plan_auto, &mut state, false).unwrap();
        assert_eq!(rep_auto.pruned, 1);
        assert!(!agy_dir.join("alpha").exists());
        assert!(agy_dir.join("local-only").is_dir());
        assert!(!state.skills.contains_key("antigravity"));
    }
}
