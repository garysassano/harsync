# Supported harnesses

Every built-in harness lives in `crates/harsync-core/src/harnesses.rs` with verified paths, scanned directories, instruction filenames, MCP wire formats and account environment variables.

| Harness       | Aliases                  | Skills Dir                  | Also Scans                             | Deduplicates by Name | Global Instructions            | MCP File                                          | MCP Format & Key      | Account Env Var       |
| ------------- | ------------------------ | --------------------------- | -------------------------------------- | -------------------- | ------------------------------ | ------------------------------------------------- | --------------------- | --------------------- |
| `claude`      | `claude-code`            | `~/.claude/skills`          | —                                      | No                   | `~/.claude/CLAUDE.md`          | `~/.claude.json`                                  | JSON (`mcpServers`)   | `CLAUDE_CONFIG_DIR`   |
| `codex`       | —                        | `~/.agents/skills`          | `~/.codex/skills`                      | No                   | `~/.codex/AGENTS.md`           | `~/.codex/config.toml`                            | TOML (`mcp_servers`)  | `CODEX_HOME`          |
| `opencode`    | —                        | `~/.config/opencode/skills` | `~/.claude/skills`, `~/.agents/skills` | Yes                  | `~/.config/opencode/AGENTS.md` | `$XDG_CONFIG_HOME/opencode/opencode.{jsonc,json}` | JSONC (`mcp.servers`) | `OPENCODE_CONFIG_DIR` |
| `antigravity` | `agy`, `antigravity-cli` | `~/.gemini/config/skills`   | `~/.agents/skills`                     | Yes                  | `~/.gemini/config/AGENTS.md`   | `~/.gemini/config/mcp_config.json`                | JSON (`mcpServers`)   | —                     |
| `kiro`        | `kiro-cli`               | `~/.kiro/skills`            | —                                      | No                   | `~/.kiro/steering/AGENTS.md`   | `~/.kiro/settings/mcp.json`                       | JSON (`mcpServers`)   | —                     |
| `pi`          | —                        | `~/.pi/agent/skills`        | `~/.agents/skills`                     | No                   | `~/.pi/agent/AGENTS.md`        | `~/.pi/agent/mcp.json`                            | JSON (`mcpServers`)   | `PI_CODING_AGENT_DIR` |
| `omp`         | `oh-my-pi`               | `~/.omp/agent/skills`       | `~/.agents/skills`                     | Yes                  | `~/.omp/agent/AGENTS.md`       | `~/.omp/agent/mcp.json`                           | JSON (`mcpServers`)   | `PI_CODING_AGENT_DIR` |

## Notes

- **Antigravity (`agy`):** Global customizations live under `~/.gemini/config/` (`skills/`, `AGENTS.md`, `mcp_config.json`). `agy` also reads `~/.agents/skills`, with `~/.gemini/config/skills` winning on name collisions.
- **OpenCode 2:** Writes under `mcp.servers.<name>` (reusing `opencode.jsonc` or `opencode.json`; errors if both exist). Preserves unmanaged fields such as `protocol`.
- **Pi and OMP:** Both honor `PI_CODING_AGENT_DIR`; `harsync` rejects configurations where both resolve to the same destination file.
- **Multi-account profiles:** Declare `[accounts.<name>]` with `agent` and `config_dir` (and optional `skills = false` / `instructions = false`) so syncing is identical from every shell regardless of `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `OPENCODE_CONFIG_DIR` or `PI_CODING_AGENT_DIR`.
