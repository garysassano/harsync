//! Unified built-in registry of supported AI coding harnesses.
//!
//! Each [`HarnessSpec`] declares a harness's skill directory, additional scanned
//! directories, global instructions file, MCP configuration path and wire format,
//! and profile environment variable in one place so every subsystem agrees.

use serde::Serialize;

/// Native file format used by a harness's MCP configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpFormat {
    /// Standard JSON.
    Json,
    /// JSON with comments and trailing commas.
    Jsonc,
    /// TOML.
    Toml,
    /// YAML.
    Yaml,
}

/// How a harness references environment variables inside its native MCP config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EnvRefSyntax {
    /// `${VAR}` interpolation inside string values.
    DollarBrace,
    /// `{env:VAR}` interpolation inside string values (OpenCode).
    CurlyEnv,
    /// `${credential:VAR}` template interpolation (DeepSeek Harness).
    DollarCredential,
    /// Structured Codex fields (`env_vars`, `env_http_headers`, `bearer_token_env_var`).
    CodexNative,
    /// No verified environment-variable reference syntax; literals only.
    None,
}

/// Additional directory a harness scans for skills beyond its primary directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ScanPath {
    /// Directory, starting with `~/`.
    pub path: &'static str,
    /// Environment variables (most specific first) that disable scanning this path when truthy.
    pub off_when_env: &'static [&'static str],
}

/// Native MCP configuration metadata for a harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct McpSpec {
    /// Default global MCP config file path.
    pub path: &'static str,
    /// Native file format.
    pub format: McpFormat,
    /// Key path to the server map inside the native config document.
    pub key_path: &'static [&'static str],
    /// Environment variable reference syntax supported in native values.
    pub env_ref: EnvRefSyntax,
}

/// Complete built-in specification for one AI coding harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct HarnessSpec {
    /// Canonical harness name used in configuration and CLI commands.
    pub name: &'static str,
    /// Alternative names accepted as aliases.
    pub aliases: &'static [&'static str],
    /// Primary global skills directory.
    ///
    /// Like every path here it starts with `~/` or `$XDG_CONFIG_HOME/`; expand it
    /// with [`Env::native_path`](crate::paths::Env::native_path).
    pub skills_dir: &'static str,
    /// Additional directories the harness scans automatically.
    pub also_scans: &'static [ScanPath],
    /// Whether the harness deduplicates skills by name across scanned directories.
    pub one_skill_per_name: bool,
    /// Global instructions file path (e.g. `~/.claude/CLAUDE.md`), if supported.
    pub instructions_file: Option<&'static str>,
    /// Whether an `@path` line in the instructions file includes another file, wherever it is.
    pub instructions_import: bool,
    /// Default configuration root, which a profile's `config_dir` replaces.
    pub config_dir: Option<&'static str>,
    /// Environment variable that overrides the harness's configuration root.
    pub env_var: Option<&'static str>,
    /// Native MCP configuration metadata, if the harness supports MCP.
    pub mcp: Option<McpSpec>,
}

const OPENCODE_CLAUDE_DISABLE: &[&str] = &[
    "OPENCODE_DISABLE_CLAUDE_CODE_SKILLS",
    "OPENCODE_DISABLE_CLAUDE_CODE",
    "OPENCODE_DISABLE_EXTERNAL_SKILLS",
];
const OPENCODE_EXTERNAL_DISABLE: &[&str] = &["OPENCODE_DISABLE_EXTERNAL_SKILLS"];

const BUILT_IN_HARNESSES: &[HarnessSpec] = &[
    HarnessSpec {
        name: "claude",
        aliases: &["claude-code"],
        skills_dir: "~/.claude/skills",
        also_scans: &[],
        one_skill_per_name: false,
        instructions_file: Some("~/.claude/CLAUDE.md"),
        instructions_import: true,
        config_dir: Some("~/.claude"),
        env_var: Some("CLAUDE_CONFIG_DIR"),
        mcp: Some(McpSpec {
            path: "~/.claude.json",
            format: McpFormat::Json,
            key_path: &["mcpServers"],
            env_ref: EnvRefSyntax::DollarBrace,
        }),
    },
    HarnessSpec {
        name: "codex",
        aliases: &[],
        skills_dir: "~/.agents/skills",
        also_scans: &[ScanPath {
            path: "~/.codex/skills",
            off_when_env: &[],
        }],
        one_skill_per_name: false,
        instructions_file: Some("~/.codex/AGENTS.md"),
        instructions_import: false,
        config_dir: Some("~/.codex"),
        env_var: Some("CODEX_HOME"),
        mcp: Some(McpSpec {
            path: "~/.codex/config.toml",
            format: McpFormat::Toml,
            key_path: &["mcp_servers"],
            env_ref: EnvRefSyntax::CodexNative,
        }),
    },
    HarnessSpec {
        name: "opencode",
        aliases: &[],
        skills_dir: "$XDG_CONFIG_HOME/opencode/skills",
        also_scans: &[
            ScanPath {
                path: "~/.claude/skills",
                off_when_env: OPENCODE_CLAUDE_DISABLE,
            },
            ScanPath {
                path: "~/.agents/skills",
                off_when_env: OPENCODE_EXTERNAL_DISABLE,
            },
        ],
        one_skill_per_name: true,
        instructions_file: Some("$XDG_CONFIG_HOME/opencode/AGENTS.md"),
        instructions_import: false,
        config_dir: Some("$XDG_CONFIG_HOME/opencode"),
        env_var: Some("OPENCODE_CONFIG_DIR"),
        mcp: Some(McpSpec {
            path: "$XDG_CONFIG_HOME/opencode/opencode.json",
            format: McpFormat::Jsonc,
            key_path: &["mcp", "servers"],
            env_ref: EnvRefSyntax::CurlyEnv,
        }),
    },
    HarnessSpec {
        name: "antigravity",
        aliases: &["agy", "antigravity-cli"],
        skills_dir: "~/.gemini/config/skills",
        also_scans: &[ScanPath {
            path: "~/.agents/skills",
            off_when_env: &[],
        }],
        one_skill_per_name: true,
        instructions_file: Some("~/.gemini/config/AGENTS.md"),
        instructions_import: false,
        config_dir: None,
        env_var: None,
        mcp: Some(McpSpec {
            path: "~/.gemini/config/mcp_config.json",
            format: McpFormat::Json,
            key_path: &["mcpServers"],
            env_ref: EnvRefSyntax::None,
        }),
    },
    HarnessSpec {
        name: "kiro",
        aliases: &["kiro-cli"],
        skills_dir: "~/.kiro/skills",
        also_scans: &[],
        one_skill_per_name: false,
        instructions_file: Some("~/.kiro/steering/AGENTS.md"),
        instructions_import: false,
        config_dir: None,
        env_var: None,
        mcp: Some(McpSpec {
            path: "~/.kiro/settings/mcp.json",
            format: McpFormat::Json,
            key_path: &["mcpServers"],
            env_ref: EnvRefSyntax::DollarBrace,
        }),
    },
    HarnessSpec {
        name: "pi",
        aliases: &[],
        skills_dir: "~/.pi/agent/skills",
        also_scans: &[ScanPath {
            path: "~/.agents/skills",
            off_when_env: &[],
        }],
        one_skill_per_name: false,
        instructions_file: Some("~/.pi/agent/AGENTS.md"),
        instructions_import: false,
        config_dir: Some("~/.pi/agent"),
        env_var: Some("PI_CODING_AGENT_DIR"),
        mcp: Some(McpSpec {
            path: "~/.pi/agent/mcp.json",
            format: McpFormat::Json,
            key_path: &["mcpServers"],
            env_ref: EnvRefSyntax::DollarBrace,
        }),
    },
    HarnessSpec {
        name: "omp",
        aliases: &["oh-my-pi"],
        skills_dir: "~/.omp/agent/skills",
        also_scans: &[ScanPath {
            path: "~/.agents/skills",
            off_when_env: &[],
        }],
        one_skill_per_name: true,
        instructions_file: Some("~/.omp/agent/AGENTS.md"),
        instructions_import: false,
        config_dir: Some("~/.omp/agent"),
        env_var: Some("PI_CODING_AGENT_DIR"),
        mcp: Some(McpSpec {
            path: "~/.omp/agent/mcp.json",
            format: McpFormat::Json,
            key_path: &["mcpServers"],
            env_ref: EnvRefSyntax::DollarBrace,
        }),
    },
    HarnessSpec {
        name: "dsh",
        aliases: &["deepseek-harness"],
        skills_dir: "~/.dsh/skills",
        also_scans: &[ScanPath {
            path: "~/.agents/skills",
            off_when_env: &[],
        }],
        one_skill_per_name: true,
        instructions_file: Some("~/.dsh/AGENTS.md"),
        instructions_import: false,
        config_dir: Some("~/.dsh"),
        env_var: Some("DSH_HOME"),
        mcp: Some(McpSpec {
            path: "~/.dsh/cordis.patch.yml",
            format: McpFormat::Yaml,
            key_path: &["insert"],
            env_ref: EnvRefSyntax::DollarCredential,
        }),
    },
];

/// Returns all built-in harness specifications.
pub fn built_in() -> &'static [HarnessSpec] {
    BUILT_IN_HARNESSES
}

/// Looks up a built-in harness by canonical name or alias.
pub fn find(name: &str) -> Option<&'static HarnessSpec> {
    BUILT_IN_HARNESSES
        .iter()
        .find(|spec| spec.name == name || spec.aliases.contains(&name))
}

/// Resolves a harness name or alias to its canonical name.
pub fn canonical_name(name: &str) -> Option<&'static str> {
    find(name).map(|spec| spec.name)
}

/// Returns whether a built-in harness supports extra profiles.
pub fn supports_profiles(name: &str) -> bool {
    find(name).is_some_and(|spec| spec.config_dir.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn built_in_names_and_aliases_are_unique() {
        let mut seen = HashSet::new();
        for spec in built_in() {
            assert!(seen.insert(spec.name), "duplicate name: {}", spec.name);
            for alias in spec.aliases {
                assert!(seen.insert(*alias), "duplicate alias: {alias}");
            }
        }
    }

    #[test]
    fn opencode_uses_v2_nested_mcp_servers_key() {
        let opencode = find("opencode").expect("opencode exists");
        let mcp = opencode.mcp.expect("opencode has mcp");
        assert_eq!(mcp.format, McpFormat::Jsonc);
        assert_eq!(mcp.key_path, &["mcp", "servers"]);
        assert_eq!(mcp.env_ref, EnvRefSyntax::CurlyEnv);
    }

    #[test]
    fn antigravity_uses_gemini_config_root_and_aliases() {
        let agy = find("agy").expect("agy alias resolves");
        assert_eq!(agy.name, "antigravity");
        assert_eq!(canonical_name("antigravity-cli"), Some("antigravity"));
        assert_eq!(agy.skills_dir, "~/.gemini/config/skills");
        assert_eq!(agy.instructions_file, Some("~/.gemini/config/AGENTS.md"));
        assert!(agy.one_skill_per_name);
        assert_eq!(agy.also_scans.len(), 1);
        assert_eq!(agy.also_scans[0].path, "~/.agents/skills");
    }

    #[test]
    fn account_capable_harnesses_match_registry() {
        for name in ["claude", "codex", "opencode", "pi", "omp", "dsh"] {
            assert!(supports_profiles(name), "{name} should support profiles");
        }
        for name in ["antigravity", "kiro"] {
            assert!(
                !supports_profiles(name),
                "{name} should not support profiles"
            );
        }
    }

    #[test]
    fn dsh_uses_dsh_home_yaml_patch_and_credential_templates() {
        let dsh = find("deepseek-harness").expect("deepseek-harness alias resolves");
        assert_eq!(dsh.name, "dsh");
        assert_eq!(canonical_name("dsh"), Some("dsh"));
        assert_eq!(dsh.skills_dir, "~/.dsh/skills");
        assert_eq!(dsh.instructions_file, Some("~/.dsh/AGENTS.md"));
        assert_eq!(dsh.config_dir, Some("~/.dsh"));
        assert_eq!(dsh.env_var, Some("DSH_HOME"));
        assert!(dsh.one_skill_per_name);
        assert_eq!(dsh.also_scans.len(), 1);
        assert_eq!(dsh.also_scans[0].path, "~/.agents/skills");
        let mcp = dsh.mcp.expect("dsh has mcp");
        assert_eq!(mcp.path, "~/.dsh/cordis.patch.yml");
        assert_eq!(mcp.format, McpFormat::Yaml);
        assert_eq!(mcp.key_path, &["insert"]);
        assert_eq!(mcp.env_ref, EnvRefSyntax::DollarCredential);
    }
}
