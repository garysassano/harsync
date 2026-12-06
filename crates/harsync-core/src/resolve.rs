//! Harness, account, and environment-variable path resolution.
//!
//! Resolves concrete filesystem destinations for every built-in harness and
//! declared `[accounts.<name>]` profile while enforcing:
//! - account-shell shadowing immunity (`CLAUDE_CONFIG_DIR` matching a declared account),
//! - undeclared environment-redirect diagnostics,
//! - OpenCode `.jsonc`/`.json` consolidation rules,
//! - Pi vs. OMP `PI_CODING_AGENT_DIR` overlap protection.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::Config;
use crate::harnesses::{self, HarnessSpec, McpFormat};
use crate::paths::{Env, expand_home, fold_home, same_path};
use crate::{Code, Coded};

/// Informational or diagnostic notice emitted during target resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EnvNotice {
    /// An active shell env var matches a declared account's `config_dir`, so
    /// the plain harness keeps syncing its default home instead of colliding.
    ShadowedByAccount {
        /// Environment variable name (for example `CLAUDE_CONFIG_DIR`).
        env_var: String,
        /// Plain harness name (for example `claude`).
        agent: String,
        /// Declared account target whose `config_dir` matches the env var.
        account: String,
        /// Default path that the plain harness continues to sync.
        default_path: PathBuf,
    },
    /// An active shell env var redirects a plain harness to a directory that
    /// no `[accounts.<name>]` entry declares.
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

/// Resolved concrete destinations for a single built-in harness or account target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedTarget {
    /// Target name as configured (either a canonical harness name or an account name).
    pub name: String,
    /// Underlying canonical built-in harness name.
    pub agent: String,
    /// Whether this target comes from `[accounts.<name>]`.
    pub is_account: bool,
    /// Resolved configuration root directory, if applicable.
    pub config_dir: Option<PathBuf>,
    /// Resolved skills destination directory.
    pub skills_dir: PathBuf,
    /// Whether skills syncing is enabled on this target.
    pub skills_enabled: bool,
    /// Active directories this runtime scans for skills (primary + non-disabled `also_scans`).
    pub scan_paths: Vec<PathBuf>,
    /// Resolved global instructions destination file, if supported.
    pub instructions_file: Option<PathBuf>,
    /// Whether global instructions syncing is enabled on this target.
    pub instructions_enabled: bool,
    /// Resolved MCP configuration file path, if supported.
    pub mcp_file: Option<PathBuf>,
    /// Native MCP file format, if supported.
    pub mcp_format: Option<McpFormat>,
}

/// Complete resolved target map plus environment diagnostics for one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// Every built-in harness and declared account keyed by target name.
    pub targets: BTreeMap<String, ResolvedTarget>,
    /// Notices describing env-var shadowing or undeclared redirects.
    pub notices: Vec<EnvNotice>,
}

impl Resolution {
    /// Looks up a resolved target by exact account name or built-in harness name/alias.
    pub fn get(&self, name: &str) -> Option<&ResolvedTarget> {
        if let Some(target) = self.targets.get(name) {
            return Some(target);
        }
        let canonical = harnesses::canonical_name(name)?;
        self.targets.get(canonical)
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

/// Resolves all built-in harnesses and declared `[accounts.*]` profiles against `env`.
pub fn resolve_targets(config: &Config, env: &Env) -> anyhow::Result<Resolution> {
    // 1. Validate and resolve declared accounts first so plain harnesses can
    //    detect when a shell env var points at a declared account's config_dir.
    let mut targets = BTreeMap::new();
    let mut accounts_by_agent: BTreeMap<&'static str, Vec<(String, PathBuf)>> = BTreeMap::new();

    for (acct_name, acct) in &config.accounts {
        let spec = harnesses::find(&acct.agent).ok_or_else(|| {
            Coded::new(
                Code::HarnessNotFound,
                format!(
                    "accounts.{acct_name}.agent: unknown harness '{}'",
                    acct.agent
                ),
            )
        })?;
        let default_root = spec.config_dir.ok_or_else(|| {
            Coded::new(
                Code::ConfigInvalid,
                format!(
                    "accounts.{acct_name}.agent: '{}' does not support account targets",
                    spec.name
                ),
            )
        })?;
        let default_root_abs = expand_home(default_root, &env.home);
        let acct_dir = expand_home(&acct.config_dir, &env.home);
        if same_path(&acct_dir, &default_root_abs) {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "accounts.{acct_name}.config_dir: matches the default {} directory ({}); use the '{}' target directly",
                    spec.name,
                    fold_home(&default_root_abs, &env.home),
                    spec.name
                ),
            )));
        }

        // Check duplicate canonical config_dir across accounts.
        for existing in targets.values() {
            let existing: &ResolvedTarget = existing;
            if let Some(other_dir) = &existing.config_dir
                && same_path(other_dir, &acct_dir)
            {
                return Err(anyhow::Error::new(Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "accounts.{acct_name}.config_dir: resolves to the same directory as account '{}'",
                        existing.name
                    ),
                )));
            }
        }

        let resolved = resolve_account_target(
            acct_name,
            spec,
            &acct_dir,
            acct.skills,
            acct.instructions,
            env,
        )?;
        accounts_by_agent
            .entry(spec.name)
            .or_default()
            .push((acct_name.clone(), acct_dir));
        targets.insert(acct_name.clone(), resolved);
    }

    // 2. Resolve every built-in harness, guarding against account-shell shadowing.
    let mut notices = Vec::new();
    for spec in harnesses::built_in() {
        let (override_dir, notice) =
            resolve_plain_override(spec, accounts_by_agent.get(spec.name), env);
        if let Some(n) = notice {
            notices.push(n);
        }
        let resolved = resolve_plain_target(spec, override_dir.as_deref(), env)?;
        targets.insert(spec.name.to_string(), resolved);
    }

    // 3. Enforce Pi vs OMP overlap guard when both are active in config.
    check_pi_omp_overlap(config, &targets)?;

    Ok(Resolution { targets, notices })
}

fn resolve_plain_override(
    spec: &'static HarnessSpec,
    declared_accounts: Option<&Vec<(String, PathBuf)>>,
    env: &Env,
) -> (Option<PathBuf>, Option<EnvNotice>) {
    let Some(env_var) = spec.env_var else {
        return (None, None);
    };
    let Some(override_dir) = env.absolute_dir(env_var) else {
        return (None, None);
    };
    let default_root = spec.config_dir.map(|d| expand_home(d, &env.home));

    // If the env var already equals the default root, it is not a redirect.
    if default_root
        .as_deref()
        .is_some_and(|def| same_path(&override_dir, def))
    {
        return (None, None);
    }

    // If the env var points at a declared account's config_dir, keep the plain
    // harness pinned to its default home so sync is shell-independent.
    if let Some(accounts) = declared_accounts {
        for (acct_name, acct_dir) in accounts {
            if same_path(&override_dir, acct_dir) {
                let default_path = default_mcp_or_root(spec, env);
                return (
                    None,
                    Some(EnvNotice::ShadowedByAccount {
                        env_var: env_var.to_string(),
                        agent: spec.name.to_string(),
                        account: acct_name.clone(),
                        default_path,
                    }),
                );
            }
        }
    }

    // Undeclared redirect: plain harness follows the env var, and we emit a
    // clear diagnostic naming the [accounts.<name>] declaration that settles it.
    let default_path = default_mcp_or_root(spec, env);
    let redirected_path =
        mcp_path_for_root(spec, &override_dir).unwrap_or_else(|| override_dir.clone());
    let folded_dir = fold_home(&override_dir, &env.home);
    let hint = format!(
        "declare [accounts.<name>] with agent = \"{}\" and config_dir = \"{folded_dir}\" to sync both from any shell",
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
        .map(|d| expand_home(d, &env.home))
        .unwrap_or_else(|| expand_home(spec.skills_dir, &env.home))
}

fn resolve_plain_target(
    spec: &HarnessSpec,
    override_dir: Option<&Path>,
    env: &Env,
) -> anyhow::Result<ResolvedTarget> {
    let default_root = spec.config_dir.map(|d| expand_home(d, &env.home));
    let effective_root = override_dir
        .map(Path::to_path_buf)
        .or_else(|| default_root.clone());

    let skills_dir = match (override_dir, default_root.as_deref()) {
        (Some(dir), Some(def)) => derive_skills_dir(spec, def, dir, &env.home),
        _ => expand_home(spec.skills_dir, &env.home),
    };

    let scan_paths = compute_scan_paths(
        spec,
        default_root.as_deref(),
        override_dir,
        &skills_dir,
        env,
    );

    let instructions_file = spec.instructions_file.map(|raw| {
        let default_instr = expand_home(raw, &env.home);
        match (override_dir, default_root.as_deref()) {
            (Some(dir), Some(def)) => relocate_if_inside(&default_instr, def, dir),
            _ => default_instr,
        }
    });

    let mcp_file = resolve_mcp_path(spec, override_dir, env)?;

    Ok(ResolvedTarget {
        name: spec.name.to_string(),
        agent: spec.name.to_string(),
        is_account: false,
        config_dir: effective_root,
        skills_dir,
        skills_enabled: true,
        scan_paths,
        instructions_file,
        instructions_enabled: spec.instructions_file.is_some(),
        mcp_file,
        mcp_format: spec.mcp.map(|m| m.format),
    })
}

fn resolve_account_target(
    acct_name: &str,
    spec: &HarnessSpec,
    acct_dir: &Path,
    skills_enabled: bool,
    instructions_enabled: bool,
    env: &Env,
) -> anyhow::Result<ResolvedTarget> {
    let default_root = expand_home(
        spec.config_dir.expect("account agent has config_dir"),
        &env.home,
    );
    let skills_dir = derive_skills_dir(spec, &default_root, acct_dir, &env.home);
    let scan_paths =
        compute_scan_paths(spec, Some(&default_root), Some(acct_dir), &skills_dir, env);

    let instructions_file = spec.instructions_file.map(|raw| {
        let default_instr = expand_home(raw, &env.home);
        relocate_if_inside(&default_instr, &default_root, acct_dir)
    });

    let mcp_file = resolve_mcp_path(spec, Some(acct_dir), env)?;

    Ok(ResolvedTarget {
        name: acct_name.to_string(),
        agent: spec.name.to_string(),
        is_account: true,
        config_dir: Some(acct_dir.to_path_buf()),
        skills_dir,
        skills_enabled,
        scan_paths,
        instructions_file,
        instructions_enabled: instructions_enabled && spec.instructions_file.is_some(),
        mcp_file,
        mcp_format: spec.mcp.map(|m| m.format),
    })
}

/// Derives an account or redirected harness's skills directory.
///
/// Prefers the primary `skills_dir` if it lives inside `default_root`, otherwise
/// picks the first `also_scans` entry inside `default_root` (e.g. Codex's
/// `~/.codex/skills` -> `<config_dir>/skills`), falling back to `<target_root>/skills`.
fn derive_skills_dir(
    spec: &HarnessSpec,
    default_root: &Path,
    target_root: &Path,
    home: &Path,
) -> PathBuf {
    let primary = expand_home(spec.skills_dir, home);
    if let Ok(rel) = primary.strip_prefix(default_root) {
        return target_root.join(rel);
    }
    for scan in spec.also_scans {
        let expanded = expand_home(scan.path, home);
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

    // Include default primary skills path when external (e.g. Codex account still
    // scans ~/.agents/skills outside ~/.codex).
    let default_primary = expand_home(spec.skills_dir, &env.home);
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
        let expanded = expand_home(scan.path, &env.home);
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

/// Resolves a harness's MCP config file path, applying OpenCode's `.jsonc`/`.json`
/// consolidation rule and `$XDG_CONFIG_HOME` support.
fn resolve_mcp_path(
    spec: &HarnessSpec,
    override_root: Option<&Path>,
    env: &Env,
) -> anyhow::Result<Option<PathBuf>> {
    let Some(mcp) = spec.mcp else {
        return Ok(None);
    };

    if spec.name == "opencode" {
        let dir = if let Some(root) = override_root {
            root.to_path_buf()
        } else if let Some(xdg) = env.absolute_dir("XDG_CONFIG_HOME") {
            xdg.join("opencode")
        } else {
            env.home.join(".config").join("opencode")
        };
        return Ok(Some(resolve_opencode_jsonc_path(&dir)?));
    }

    if let Some(root) = override_root
        && let Some(path) = mcp_path_for_root(spec, root)
    {
        return Ok(Some(path));
    }

    Ok(Some(expand_home(mcp.path, &env.home)))
}

fn mcp_path_for_root(spec: &HarnessSpec, root: &Path) -> Option<PathBuf> {
    match spec.name {
        "claude" => Some(root.join(".claude.json")),
        "codex" => Some(root.join("config.toml")),
        "opencode" => Some(root.join("opencode.json")),
        "pi" | "omp" => Some(root.join("mcp.json")),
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

fn check_pi_omp_overlap(
    config: &Config,
    targets: &BTreeMap<String, ResolvedTarget>,
) -> anyhow::Result<()> {
    let uses_mcp = |target_name: &str| {
        config.mcp.as_ref().is_some_and(|m| {
            m.servers.values().any(|s| {
                s.targets
                    .iter()
                    .any(|t| harnesses::canonical_name(t).unwrap_or(t) == target_name)
            })
        })
    };

    if uses_mcp("pi")
        && uses_mcp("omp")
        && let (Some(pi), Some(omp)) = (targets.get("pi"), targets.get("omp"))
        && let (Some(pi_mcp), Some(omp_mcp)) = (&pi.mcp_file, &omp.mcp_file)
        && same_path(pi_mcp, omp_mcp)
    {
        return Err(anyhow::Error::new(
            Coded::new(
                Code::EnvOverlap,
                format!(
                    "pi and omp MCP destinations overlap at {}; use separate config directories",
                    pi_mcp.display()
                ),
            )
            .with("path", pi_mcp.display().to_string()),
        ));
    }

    let uses_skills = |target_name: &str| {
        config.skills.as_ref().is_some_and(|s| {
            s.targets
                .iter()
                .any(|t| harnesses::canonical_name(t).unwrap_or(t) == target_name)
        })
    };

    if uses_skills("pi")
        && uses_skills("omp")
        && let (Some(pi), Some(omp)) = (targets.get("pi"), targets.get("omp"))
        && same_path(&pi.skills_dir, &omp.skills_dir)
    {
        return Err(anyhow::Error::new(
            Coded::new(
                Code::EnvOverlap,
                format!(
                    "pi and omp skills destinations overlap at {}; use separate config directories",
                    pi.skills_dir.display()
                ),
            )
            .with("path", pi.skills_dir.display().to_string()),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_env_shadowing_keeps_plain_claude_on_default_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let alt = home.join(".claude-alt");
        std::fs::create_dir_all(&alt).unwrap();

        let cfg = Config::parse(
            r#"
[accounts.claude-alt]
agent = "claude"
config_dir = "~/.claude-alt"
skills = false
instructions = false
"#,
        )
        .unwrap();

        let env = Env::isolated(home).with_var("CLAUDE_CONFIG_DIR", alt.to_str().unwrap());
        let res = resolve_targets(&cfg, &env).unwrap();

        assert_eq!(
            res.get("claude").unwrap().mcp_file.as_deref(),
            Some(home.join(".claude.json").as_path())
        );
        assert_eq!(
            res.get("claude-alt").unwrap().mcp_file.as_deref(),
            Some(alt.join(".claude.json").as_path())
        );
        assert!(!res.get("claude-alt").unwrap().skills_enabled);
        assert!(!res.get("claude-alt").unwrap().instructions_enabled);
        assert!(matches!(
            res.notices.as_slice(),
            [EnvNotice::ShadowedByAccount { env_var, agent, account, .. }]
                if env_var == "CLAUDE_CONFIG_DIR" && agent == "claude" && account == "claude-alt"
        ));
    }

    #[test]
    fn undeclared_agent_home_emits_redirect_diagnostic_with_hint() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let stray = home.join(".claude-work");
        std::fs::create_dir_all(&stray).unwrap();

        let cfg = Config::default();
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
    fn codex_account_derives_skills_inside_config_dir_and_keeps_agents_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cfg = Config::parse(
            r#"
[accounts.codex-work]
agent = "codex"
config_dir = "~/.codex-work"
"#,
        )
        .unwrap();

        let env = Env::isolated(home);
        let res = resolve_targets(&cfg, &env).unwrap();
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
    fn account_matching_default_config_dir_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(
            r#"
[accounts.dup]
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

        // Neither exists -> defaults to opencode.json.
        assert_eq!(
            resolve_opencode_jsonc_path(&oc_dir).unwrap(),
            oc_dir.join("opencode.json")
        );

        // Only .jsonc exists -> reuses .jsonc.
        std::fs::write(oc_dir.join("opencode.jsonc"), "{}").unwrap();
        assert_eq!(
            resolve_opencode_jsonc_path(&oc_dir).unwrap(),
            oc_dir.join("opencode.jsonc")
        );

        // Both exist -> conflict error.
        std::fs::write(oc_dir.join("opencode.json"), "{}").unwrap();
        let err = resolve_opencode_jsonc_path(&oc_dir).unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::Conflict);
    }

    #[test]
    fn opencode_off_when_env_disables_scanned_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::isolated(tmp.path()).with_var("OPENCODE_DISABLE_CLAUDE_CODE_SKILLS", "true");
        let res = resolve_targets(&Config::default(), &env).unwrap();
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
[mcp.servers.demo]
command = "demo"
targets = ["pi", "omp"]
"#,
        )
        .unwrap();
        let env =
            Env::isolated(tmp.path()).with_var("PI_CODING_AGENT_DIR", shared.to_str().unwrap());
        let err = resolve_targets(&cfg, &env).unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::EnvOverlap);
    }
}
