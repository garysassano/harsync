//! Harness, profile, and environment-variable path resolution.
//!
//! Resolves concrete filesystem destinations for every declared entry in
//! `[harnesses.<name>]` while enforcing:
//! - smart skill auto-detection (skips redundant linking when the harness
//!   already scans `[skills].source` natively),
//! - profile-shell shadowing immunity (`CLAUDE_CONFIG_DIR` matching a declared profile),
//! - undeclared environment-redirect diagnostics,
//! - OpenCode `.jsonc`/`.json` consolidation rules,
//! - Protection against two targets sharing one native file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::{Config, HarnessConfig};
use crate::harnesses::{self, HarnessSpec, McpFormat};
use crate::paths::{Env, expand_home, fold_home, same_path};
use crate::{Code, Coded};

/// Informational or diagnostic notice emitted during target resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EnvNotice {
    /// An active shell env var matches a declared profile's `config_dir`, so
    /// the plain harness keeps syncing its default home instead of colliding.
    ShadowedByProfile {
        /// Environment variable name (for example `CLAUDE_CONFIG_DIR`).
        env_var: String,
        /// Plain harness name (for example `claude`).
        agent: String,
        /// Declared profile name whose `config_dir` matches the env var.
        profile: String,
        /// Default path that the plain harness continues to sync.
        default_path: PathBuf,
    },
    /// An active shell env var redirects a plain harness to a directory that
    /// no `[harnesses.<name>]` profile declares.
    UndeclaredRedirect {
        /// Environment variable name.
        env_var: String,
        /// Plain harness name.
        agent: String,
        /// Redirected path from the shell environment.
        redirected_path: PathBuf,
        /// Default home path that was left behind.
        default_path: PathBuf,
        /// Copy-pasteable configuration hint.
        hint: String,
    },
}

/// Resolved concrete destinations for one declared `[harnesses.<name>]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedTarget {
    /// Target name as declared under `[harnesses.<name>]`.
    pub name: String,
    /// Underlying canonical built-in harness name.
    pub agent: String,
    /// Whether this target is an extra profile with its own `config_dir`.
    pub is_profile: bool,
    /// Owning scope ID (`"root"` or scope file path string).
    pub scope_id: String,
    /// Resolved configuration root directory, if applicable.
    pub config_dir: Option<PathBuf>,
    /// Resolved skills destination directory.
    pub skills_dir: PathBuf,
    /// Whether skill symlink fan-out is enabled for this harness.
    pub skills_enabled: bool,
    /// True when `skills_enabled` is false automatically because this harness
    /// already scans `[skills].source` natively.
    pub skills_auto_scanned: bool,
    /// Active directories this runtime scans for skills (primary + non-disabled `also_scans`).
    pub scan_paths: Vec<PathBuf>,
    /// Resolved global instructions destination file, if supported.
    pub instructions_file: Option<PathBuf>,
    /// Whether global instructions syncing is enabled for this harness.
    pub instructions_enabled: bool,
    /// Resolved MCP configuration file path, if supported.
    pub mcp_file: Option<PathBuf>,
    /// Whether MCP syncing is enabled for this harness.
    pub mcp_enabled: bool,
    /// Native MCP file format, if supported.
    pub mcp_format: Option<McpFormat>,
}

/// Complete resolved harness map plus environment diagnostics for one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// Every declared harness/profile keyed by its `[harnesses.<name>]` key.
    pub targets: BTreeMap<String, ResolvedTarget>,
    /// Notices describing env-var shadowing or undeclared redirects.
    pub notices: Vec<EnvNotice>,
}

impl Resolution {
    /// Looks up a resolved target by declared name or built-in alias.
    pub fn get(&self, name: &str) -> Option<&ResolvedTarget> {
        if let Some(target) = self.targets.get(name) {
            return Some(target);
        }
        let canonical = harnesses::canonical_name(name)?;
        self.targets
            .values()
            .find(|t| !t.is_profile && t.agent == canonical)
    }

    /// Returns an undeclared redirect notice for `agent`, if one was detected.
    pub fn undeclared_redirect(&self, agent: &str) -> Option<&EnvNotice> {
        let canonical = harnesses::canonical_name(agent).unwrap_or(agent);
        self.notices.iter().find(|n| {
            matches!(
                n,
                EnvNotice::UndeclaredRedirect { agent: a, .. } if a == canonical
            )
        })
    }
}

/// Resolves all declared `[harnesses]` entries against `env`.
pub fn resolve_targets(config: &Config, env: &Env) -> anyhow::Result<Resolution> {
    // 1. Resolve extra profiles first so plain harnesses detect shell env-var shadowing.
    let mut targets = BTreeMap::new();
    let mut profiles_by_agent: BTreeMap<&'static str, Vec<(String, PathBuf)>> = BTreeMap::new();

    for (name, hcfg) in config.enabled_harnesses() {
        if !hcfg.is_profile() {
            continue;
        }
        let scope_id = config.harness_scope(name);
        let skills_source = config
            .skills_for_scope(scope_id)
            .map(|s| expand_home(&s.source, &env.home));
        let agent_raw = hcfg.agent.as_deref().unwrap_or("");
        let spec = harnesses::find(agent_raw).ok_or_else(|| {
            Coded::new(
                Code::HarnessNotFound,
                format!("harnesses.{name}.agent: unknown harness '{agent_raw}'"),
            )
        })?;
        let default_root = spec.config_dir.ok_or_else(|| {
            Coded::new(
                Code::ConfigInvalid,
                format!(
                    "harnesses.{name}.agent: '{}' does not support isolated config_dir profiles",
                    spec.name
                ),
            )
        })?;
        let default_root_abs = env.native_path(default_root);
        let profile_dir = expand_home(hcfg.config_dir.as_deref().unwrap_or(""), &env.home);
        if same_path(&profile_dir, &default_root_abs) {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "harnesses.{name}.config_dir: matches the default {} directory ({}); declare [harnesses] {} = true directly",
                    spec.name,
                    fold_home(&default_root_abs, &env.home),
                    spec.name
                ),
            )));
        }

        for existing in targets.values() {
            let existing: &ResolvedTarget = existing;
            if let Some(other_dir) = &existing.config_dir
                && same_path(other_dir, &profile_dir)
            {
                return Err(anyhow::Error::new(Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "harnesses.{name}.config_dir: resolves to the same directory as profile '{}'",
                        existing.name
                    ),
                )));
            }
        }

        let resolved = resolve_profile_target(
            name,
            scope_id,
            spec,
            &profile_dir,
            &hcfg,
            skills_source.as_deref(),
            env,
        )?;
        profiles_by_agent
            .entry(spec.name)
            .or_default()
            .push((name.to_string(), profile_dir));
        targets.insert(name.to_string(), resolved);
    }

    // 2. Resolve declared plain built-in harnesses, guarding against profile-shell shadowing.
    let mut notices = Vec::new();
    for (name, hcfg) in config.enabled_harnesses() {
        if hcfg.is_profile() {
            continue;
        }
        let scope_id = config.harness_scope(name);
        let skills_source = config
            .skills_for_scope(scope_id)
            .map(|s| expand_home(&s.source, &env.home));
        let spec = harnesses::find(name).ok_or_else(|| {
            Coded::new(
                Code::HarnessNotFound,
                format!("harnesses.{name}: unknown built-in harness"),
            )
        })?;
        let (override_dir, notice) =
            resolve_plain_override(spec, profiles_by_agent.get(spec.name), env);
        if let Some(n) = notice {
            notices.push(n);
        }
        let resolved = resolve_plain_target(
            name,
            scope_id,
            spec,
            override_dir.as_deref(),
            &hcfg,
            skills_source.as_deref(),
            env,
        )?;
        targets.insert(name.to_string(), resolved);
    }

    // 3. No two targets may fight over one file.
    check_shared_destinations(&targets)?;

    Ok(Resolution { targets, notices })
}

fn resolve_plain_override(
    spec: &'static HarnessSpec,
    declared_profiles: Option<&Vec<(String, PathBuf)>>,
    env: &Env,
) -> (Option<PathBuf>, Option<EnvNotice>) {
    let Some(env_var) = spec.env_var else {
        return (None, None);
    };
    let Some(override_dir) = env.absolute_dir(env_var) else {
        return (None, None);
    };
    let default_root = spec.config_dir.map(|d| env.native_path(d));

    if default_root
        .as_deref()
        .is_some_and(|def| same_path(&override_dir, def))
    {
        return (None, None);
    }

    if let Some(profiles) = declared_profiles {
        for (profile_name, profile_dir) in profiles {
            if same_path(&override_dir, profile_dir) {
                let default_path = default_mcp_or_root(spec, env);
                return (
                    None,
                    Some(EnvNotice::ShadowedByProfile {
                        env_var: env_var.to_string(),
                        agent: spec.name.to_string(),
                        profile: profile_name.clone(),
                        default_path,
                    }),
                );
            }
        }
    }

    let default_path = default_mcp_or_root(spec, env);
    let redirected_path =
        mcp_path_for_root(spec, &override_dir).unwrap_or_else(|| override_dir.clone());
    let folded_dir = fold_home(&override_dir, &env.home);
    let hint = format!(
        "declare [harnesses.<name>] with agent = \"{}\" and config_dir = \"{folded_dir}\" to sync both from any shell",
        spec.name
    );

    (
        Some(override_dir),
        Some(EnvNotice::UndeclaredRedirect {
            env_var: env_var.to_string(),
            agent: spec.name.to_string(),
            redirected_path,
            default_path,
            hint,
        }),
    )
}

fn default_mcp_or_root(spec: &HarnessSpec, env: &Env) -> PathBuf {
    if let Ok(Some(mcp)) = resolve_mcp_path(spec, None, env) {
        return mcp;
    }
    spec.config_dir
        .map(|d| env.native_path(d))
        .unwrap_or_else(|| env.native_path(spec.skills_dir))
}

fn resolve_plain_target(
    declared_name: &str,
    scope_id: &str,
    spec: &HarnessSpec,
    override_dir: Option<&Path>,
    hcfg: &HarnessConfig,
    skills_source: Option<&Path>,
    env: &Env,
) -> anyhow::Result<ResolvedTarget> {
    let default_root = spec.config_dir.map(|d| env.native_path(d));
    let effective_root = override_dir
        .map(Path::to_path_buf)
        .or_else(|| default_root.clone());

    let skills_dir = match (override_dir, default_root.as_deref()) {
        (Some(dir), Some(def)) => derive_skills_dir(spec, def, dir, env),
        _ => env.native_path(spec.skills_dir),
    };

    let scan_paths = compute_scan_paths(
        spec,
        default_root.as_deref(),
        override_dir,
        &skills_dir,
        env,
    );

    let (skills_enabled, skills_auto_scanned) =
        compute_skills_enabled(hcfg.skills, skills_source, &skills_dir, &scan_paths);

    let instructions_file = spec.instructions_file.map(|raw| {
        let default_instr = env.native_path(raw);
        match (override_dir, default_root.as_deref()) {
            (Some(dir), Some(def)) => relocate_if_inside(&default_instr, def, dir),
            _ => default_instr,
        }
    });

    let mcp_file = resolve_mcp_path(spec, override_dir, env)?;

    Ok(ResolvedTarget {
        name: declared_name.to_string(),
        agent: spec.name.to_string(),
        is_profile: false,
        scope_id: scope_id.to_string(),
        config_dir: effective_root,
        skills_dir,
        skills_enabled,
        skills_auto_scanned,
        scan_paths,
        instructions_file,
        instructions_enabled: hcfg.instructions && spec.instructions_file.is_some(),
        mcp_file,
        mcp_enabled: hcfg.mcp && spec.mcp.is_some(),
        mcp_format: spec.mcp.map(|m| m.format),
    })
}

fn resolve_profile_target(
    profile_name: &str,
    scope_id: &str,
    spec: &HarnessSpec,
    profile_dir: &Path,
    hcfg: &HarnessConfig,
    skills_source: Option<&Path>,
    env: &Env,
) -> anyhow::Result<ResolvedTarget> {
    let default_root = env.native_path(spec.config_dir.expect("profile agent has config_dir"));
    let skills_dir = derive_skills_dir(spec, &default_root, profile_dir, env);
    let scan_paths = compute_scan_paths(
        spec,
        Some(&default_root),
        Some(profile_dir),
        &skills_dir,
        env,
    );

    let (skills_enabled, skills_auto_scanned) =
        compute_skills_enabled(hcfg.skills, skills_source, &skills_dir, &scan_paths);

    let instructions_file = spec.instructions_file.map(|raw| {
        let default_instr = env.native_path(raw);
        relocate_if_inside(&default_instr, &default_root, profile_dir)
    });

    let mcp_file = resolve_mcp_path(spec, Some(profile_dir), env)?;

    Ok(ResolvedTarget {
        name: profile_name.to_string(),
        agent: spec.name.to_string(),
        is_profile: true,
        scope_id: scope_id.to_string(),
        config_dir: Some(profile_dir.to_path_buf()),
        skills_dir,
        skills_enabled,
        skills_auto_scanned,
        scan_paths,
        instructions_file,
        instructions_enabled: hcfg.instructions && spec.instructions_file.is_some(),
        mcp_file,
        mcp_enabled: hcfg.mcp && spec.mcp.is_some(),
        mcp_format: spec.mcp.map(|m| m.format),
    })
}

/// Determines whether skill linking is enabled for a harness.
///
/// - The harness's own skills directory is `skills_source` -> disabled, even when
///   set explicitly: it already sees every skill, and linking would replace the
///   skills with links to themselves.
/// - Explicit `Some(true)` -> enabled.
/// - Explicit `Some(false)` -> disabled.
/// - Automatic `None` -> disabled when the harness already scans `skills_source`
///   natively (so Codex/OpenCode/Pi/OMP/Antigravity don't get redundant links
///   into `~/.agents/skills`), enabled otherwise.
fn compute_skills_enabled(
    explicit: Option<bool>,
    skills_source: Option<&Path>,
    skills_dir: &Path,
    scan_paths: &[PathBuf],
) -> (bool, bool) {
    if explicit == Some(true) && skills_source.is_some_and(|src| same_path(src, skills_dir)) {
        return (false, true);
    }
    match explicit {
        Some(flag) => (flag, false),
        None => {
            let already_scans_source =
                skills_source.is_some_and(|src| scan_paths.iter().any(|scan| same_path(scan, src)));
            if already_scans_source {
                (false, true)
            } else {
                (true, false)
            }
        }
    }
}

fn derive_skills_dir(
    spec: &HarnessSpec,
    default_root: &Path,
    target_root: &Path,
    env: &Env,
) -> PathBuf {
    let primary = env.native_path(spec.skills_dir);
    if let Ok(rel) = primary.strip_prefix(default_root) {
        return target_root.join(rel);
    }
    for scan in spec.also_scans {
        let expanded = env.native_path(scan.path);
        if let Ok(rel) = expanded.strip_prefix(default_root) {
            return target_root.join(rel);
        }
    }
    target_root.join("skills")
}

fn relocate_if_inside(path: &Path, default_root: &Path, target_root: &Path) -> PathBuf {
    match path.strip_prefix(default_root) {
        Ok(rel) => target_root.join(rel),
        Err(_) => path.to_path_buf(),
    }
}

fn compute_scan_paths(
    spec: &HarnessSpec,
    default_root: Option<&Path>,
    target_root: Option<&Path>,
    skills_dir: &Path,
    env: &Env,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    push_unique_path(&mut out, skills_dir.to_path_buf());

    let default_primary = env.native_path(spec.skills_dir);
    if let (Some(def), Some(_)) = (default_root, target_root) {
        if default_primary.strip_prefix(def).is_err() {
            push_unique_path(&mut out, default_primary);
        }
    } else {
        push_unique_path(&mut out, default_primary);
    }

    for scan in spec.also_scans {
        if scan.off_when_env.iter().any(|var| env.is_truthy(var)) {
            continue;
        }
        let expanded = if spec.name == "dsh"
            && scan.path == "~/.agents/skills"
            && let Some(agents_home) = env.absolute_dir("DSH_AGENTS_HOME")
        {
            agents_home.join("skills")
        } else {
            env.native_path(scan.path)
        };
        let effective = match (default_root, target_root) {
            (Some(def), Some(dir)) => relocate_if_inside(&expanded, def, dir),
            _ => expanded,
        };
        push_unique_path(&mut out, effective);
    }

    out
}

fn push_unique_path(list: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !list.iter().any(|existing| same_path(existing, &candidate)) {
        list.push(candidate);
    }
}

fn resolve_mcp_path(
    spec: &HarnessSpec,
    override_root: Option<&Path>,
    env: &Env,
) -> anyhow::Result<Option<PathBuf>> {
    let Some(mcp) = spec.mcp else {
        return Ok(None);
    };

    if spec.name == "opencode" {
        let native = env.native_path(mcp.path);
        let dir = match override_root {
            Some(root) => root,
            None => native.parent().unwrap_or(&native),
        };
        return Ok(Some(resolve_opencode_jsonc_path(dir)?));
    }

    if let Some(root) = override_root
        && let Some(path) = mcp_path_for_root(spec, root)
    {
        return Ok(Some(path));
    }

    Ok(Some(env.native_path(mcp.path)))
}

fn mcp_path_for_root(spec: &HarnessSpec, root: &Path) -> Option<PathBuf> {
    match spec.name {
        "claude" => Some(root.join(".claude.json")),
        "codex" => Some(root.join("config.toml")),
        "opencode" => Some(root.join("opencode.json")),
        "pi" | "omp" => Some(root.join("mcp.json")),
        "dsh" => Some(root.join("cordis.patch.yml")),
        _ => None,
    }
}

/// Enforces OpenCode's single-file rule: reuse `.jsonc` or `.json` when only one
/// exists, error when both exist, and default to `opencode.json` when neither exists.
pub fn resolve_opencode_jsonc_path(dir: &Path) -> anyhow::Result<PathBuf> {
    let jsonc = dir.join("opencode.jsonc");
    let json = dir.join("opencode.json");
    let has_jsonc = jsonc.exists();
    let has_json = json.exists();

    match (has_jsonc, has_json) {
        (true, true) => Err(anyhow::Error::new(
            Coded::new(
                Code::Conflict,
                format!(
                    "both {} and {} exist; consolidate them into one file",
                    jsonc.display(),
                    json.display()
                ),
            )
            .with("dir", dir.display().to_string()),
        )),
        (true, false) => Ok(jsonc),
        (false, true) | (false, false) => Ok(json),
    }
}

/// Refuses two harnesses that would keep overwriting each other's files, for
/// example `pi` and `omp` when both follow `PI_CODING_AGENT_DIR`.
///
/// An MCP file always belongs to one harness. A skills directory or an
/// instructions file can be shared within a scope, where both get the same
/// content.
fn check_shared_destinations(targets: &BTreeMap<String, ResolvedTarget>) -> anyhow::Result<()> {
    let all: Vec<&ResolvedTarget> = targets.values().collect();
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            let same_source = a.scope_id == b.scope_id;
            let mcp = match (&a.mcp_file, &b.mcp_file) {
                (Some(x), Some(y)) if a.mcp_enabled && b.mcp_enabled => Some((x, y)),
                _ => None,
            };
            let instructions = match (&a.instructions_file, &b.instructions_file) {
                (Some(x), Some(y))
                    if a.instructions_enabled && b.instructions_enabled && !same_source =>
                {
                    Some((x, y))
                }
                _ => None,
            };
            let skills = (a.skills_enabled && b.skills_enabled && !same_source)
                .then_some((&a.skills_dir, &b.skills_dir));

            for (what, pair) in [
                ("MCP config", mcp),
                ("instructions", instructions),
                ("skills", skills),
            ] {
                if let Some((path, other)) = pair
                    && same_path(path, other)
                {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::EnvOverlap,
                            format!(
                                "harnesses '{}' and '{}' share the same {what} path {}; use separate config directories",
                                a.name,
                                b.name,
                                path.display()
                            ),
                        )
                        .with("path", path.display().to_string()),
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_env_shadowing_keeps_plain_claude_on_default_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let work = home.join(".claude-work");
        std::fs::create_dir_all(&work).unwrap();

        let cfg = Config::parse(
            r#"
[harnesses.claude]
[harnesses.claude-work]
agent = "claude"
config_dir = "~/.claude-work"
skills = false
instructions = false
"#,
        )
        .unwrap();

        let env = Env::isolated(home).with_var("CLAUDE_CONFIG_DIR", work.to_str().unwrap());
        let res = resolve_targets(&cfg, &env).unwrap();

        assert_eq!(
            res.get("claude").unwrap().mcp_file.as_deref(),
            Some(home.join(".claude.json").as_path())
        );
        assert_eq!(
            res.get("claude-work").unwrap().mcp_file.as_deref(),
            Some(work.join(".claude.json").as_path())
        );
        assert!(!res.get("claude-work").unwrap().skills_enabled);
        assert!(!res.get("claude-work").unwrap().instructions_enabled);
        assert!(matches!(
            res.notices.as_slice(),
            [EnvNotice::ShadowedByProfile { env_var, agent, profile, .. }]
                if env_var == "CLAUDE_CONFIG_DIR" && agent == "claude" && profile == "claude-work"
        ));
    }

    #[test]
    fn undeclared_agent_home_emits_redirect_diagnostic_with_hint() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let stray = home.join(".claude-work");
        std::fs::create_dir_all(&stray).unwrap();

        let cfg = Config::parse("[harnesses.claude]\n").unwrap();
        let env = Env::isolated(home).with_var("CLAUDE_CONFIG_DIR", stray.to_str().unwrap());
        let res = resolve_targets(&cfg, &env).unwrap();

        assert_eq!(
            res.get("claude").unwrap().mcp_file.as_deref(),
            Some(stray.join(".claude.json").as_path())
        );
        let notice = res.undeclared_redirect("claude").expect("redirect notice");
        match notice {
            EnvNotice::UndeclaredRedirect {
                env_var,
                agent,
                redirected_path,
                default_path,
                hint,
            } => {
                assert_eq!(env_var, "CLAUDE_CONFIG_DIR");
                assert_eq!(agent, "claude");
                assert_eq!(redirected_path, &stray.join(".claude.json"));
                assert_eq!(default_path, &home.join(".claude.json"));
                assert!(hint.contains("config_dir = \"~/.claude-work\""));
            }
            other => panic!("unexpected notice: {other:?}"),
        }
    }

    #[test]
    fn smart_skills_auto_skips_native_scanners_and_honors_explicit_override() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cfg = Config::parse(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses.claude]
[harnesses.kiro]
[harnesses.codex]
[harnesses.opencode]
[harnesses.pi]
[harnesses.antigravity]
skills = true
"#,
        )
        .unwrap();

        let res = resolve_targets(&cfg, &Env::isolated(home)).unwrap();
        assert!(res.get("claude").unwrap().skills_enabled);
        assert!(res.get("kiro").unwrap().skills_enabled);
        // Native scanners skip redundant symlinks automatically.
        assert!(!res.get("codex").unwrap().skills_enabled);
        assert!(res.get("codex").unwrap().skills_auto_scanned);
        assert!(!res.get("opencode").unwrap().skills_enabled);
        assert!(!res.get("pi").unwrap().skills_enabled);
        // Explicit `skills = true` forces linking even when native scan exists.
        assert!(res.get("antigravity").unwrap().skills_enabled);
    }

    #[test]
    fn codex_profile_derives_skills_inside_config_dir_and_keeps_agents_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cfg = Config::parse(
            r#"
[harnesses.codex-work]
agent = "codex"
config_dir = "~/.codex-work"
"#,
        )
        .unwrap();

        let res = resolve_targets(&cfg, &Env::isolated(home)).unwrap();
        let work = res.get("codex-work").unwrap();
        assert_eq!(work.skills_dir, home.join(".codex-work").join("skills"));
        assert_eq!(
            work.instructions_file.as_deref(),
            Some(home.join(".codex-work").join("AGENTS.md").as_path())
        );
        assert_eq!(
            work.mcp_file.as_deref(),
            Some(home.join(".codex-work").join("config.toml").as_path())
        );
        assert!(
            work.scan_paths
                .contains(&home.join(".codex-work").join("skills"))
        );
        assert!(
            work.scan_paths
                .contains(&home.join(".agents").join("skills"))
        );
    }

    #[test]
    fn profile_matching_default_config_dir_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(
            r#"
[harnesses.dup]
agent = "claude"
config_dir = "~/.claude"
"#,
        )
        .unwrap();
        let err = resolve_targets(&cfg, &Env::isolated(tmp.path())).unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::ConfigInvalid);
    }

    #[test]
    fn opencode_reuses_jsonc_and_rejects_duplicate_json_and_jsonc() {
        let tmp = tempfile::tempdir().unwrap();
        let oc_dir = tmp.path().join(".config").join("opencode");
        std::fs::create_dir_all(&oc_dir).unwrap();

        assert_eq!(
            resolve_opencode_jsonc_path(&oc_dir).unwrap(),
            oc_dir.join("opencode.json")
        );

        std::fs::write(oc_dir.join("opencode.jsonc"), "{}").unwrap();
        assert_eq!(
            resolve_opencode_jsonc_path(&oc_dir).unwrap(),
            oc_dir.join("opencode.jsonc")
        );

        std::fs::write(oc_dir.join("opencode.json"), "{}").unwrap();
        let err = resolve_opencode_jsonc_path(&oc_dir).unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::Conflict);
    }

    #[test]
    fn opencode_off_when_env_disables_scanned_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse("[harnesses.opencode]\n").unwrap();
        let env = Env::isolated(tmp.path()).with_var("OPENCODE_DISABLE_CLAUDE_CODE_SKILLS", "true");
        let res = resolve_targets(&cfg, &env).unwrap();
        let oc = res.get("opencode").unwrap();

        assert!(
            !oc.scan_paths
                .contains(&tmp.path().join(".claude").join("skills"))
        );
        assert!(
            oc.scan_paths
                .contains(&tmp.path().join(".agents").join("skills"))
        );
    }

    #[test]
    fn pi_and_omp_overlap_under_shared_env_var_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("shared-agent");
        let cfg = Config::parse(
            r#"
[harnesses.pi]
[harnesses.omp]
"#,
        )
        .unwrap();
        let env =
            Env::isolated(tmp.path()).with_var("PI_CODING_AGENT_DIR", shared.to_str().unwrap());
        let err = resolve_targets(&cfg, &env).unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::EnvOverlap);
    }

    #[test]
    fn dsh_supports_profile_dsh_home_shadowing_and_agents_home_override() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let work = home.join(".dsh-work");
        let custom_agents = home.join("custom-agents");
        std::fs::create_dir_all(&work).unwrap();

        let cfg = Config::parse(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses.dsh]
[harnesses.dsh-work]
agent = "dsh"
config_dir = "~/.dsh-work"
"#,
        )
        .unwrap();

        // Default environment: dsh auto-skips ~/.agents/skills and routes MCP to cordis.patch.yml.
        let res = resolve_targets(&cfg, &Env::isolated(home)).unwrap();
        let plain = res.get("dsh").unwrap();
        assert!(!plain.skills_enabled);
        assert!(plain.skills_auto_scanned);
        assert_eq!(
            plain.instructions_file.as_deref(),
            Some(home.join(".dsh").join("AGENTS.md").as_path())
        );
        assert_eq!(
            plain.mcp_file.as_deref(),
            Some(home.join(".dsh").join("cordis.patch.yml").as_path())
        );

        // When DSH_HOME points at declared profile and DSH_AGENTS_HOME moves elsewhere,
        // plain dsh stays on ~/.dsh and links skills because ~/.agents/skills is no longer scanned.
        let env = Env::isolated(home)
            .with_var("DSH_HOME", work.to_str().unwrap())
            .with_var("DSH_AGENTS_HOME", custom_agents.to_str().unwrap());
        let res2 = resolve_targets(&cfg, &env).unwrap();
        let plain2 = res2.get("dsh").unwrap();
        let work2 = res2.get("dsh-work").unwrap();
        assert_eq!(
            plain2.mcp_file.as_deref(),
            Some(home.join(".dsh").join("cordis.patch.yml").as_path())
        );
        assert_eq!(
            work2.mcp_file.as_deref(),
            Some(work.join("cordis.patch.yml").as_path())
        );
        assert!(plain2.skills_enabled);
        assert!(!plain2.skills_auto_scanned);
        assert!(plain2.scan_paths.contains(&custom_agents.join("skills")));
        assert!(matches!(
            res2.notices.as_slice(),
            [EnvNotice::ShadowedByProfile { env_var, agent, profile, .. }]
                if env_var == "DSH_HOME" && agent == "dsh" && profile == "dsh-work"
        ));
    }

    #[test]
    fn a_profile_cannot_take_over_another_harness_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::isolated(tmp.path());
        let resolve = |mcp: bool| {
            let cfg = Config::parse(&format!(
                "[harnesses]\nomp = true\nwork = {{ agent = \"pi\", config_dir = \"~/.omp/agent\", mcp = {mcp} }}\n"
            ))
            .unwrap();
            resolve_targets(&cfg, &env)
        };
        let err = resolve(true).unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::EnvOverlap);
        assert!(resolve(false).is_ok());
    }

    #[test]
    fn opencode_follows_xdg_config_home_for_every_file() {
        let tmp = tempfile::tempdir().unwrap();
        let xdg = tmp.path().join("xdg");
        let cfg = Config::parse("[harnesses.opencode]\n").unwrap();
        for (env, root) in [
            (
                Env::isolated(tmp.path()).with_var("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
                xdg.join("opencode"),
            ),
            (
                Env::isolated(tmp.path()),
                tmp.path().join(".config").join("opencode"),
            ),
        ] {
            let res = resolve_targets(&cfg, &env).unwrap();
            let target = res.get("opencode").unwrap();
            assert_eq!(target.config_dir, Some(root.clone()));
            assert_eq!(target.skills_dir, root.join("skills"));
            assert_eq!(target.instructions_file, Some(root.join("AGENTS.md")));
            assert_eq!(target.mcp_file, Some(root.join("opencode.json")));
        }
    }
}
