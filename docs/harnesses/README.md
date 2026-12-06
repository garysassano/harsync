# Supported harnesses

Every built-in harness lives in `crates/harsync-core/src/harnesses.rs` with verified paths, scanned directories, instruction filenames, MCP wire formats and profile environment variables.

| Harness       | Aliases                  | Skills Dir                  | Also Scans                             | Deduplicates by Name | Global Instructions            | MCP File                                          | MCP Format & Key      | Profile Env Var       |
| ------------- | ------------------------ | --------------------------- | -------------------------------------- | -------------------- | ------------------------------ | ------------------------------------------------- | --------------------- | --------------------- |
| `claude`      | `claude-code`            | `~/.claude/skills`          | —                                      | No                   | `~/.claude/CLAUDE.md`          | `~/.claude.json`                                  | JSON (`mcpServers`)   | `CLAUDE_CONFIG_DIR`   |
| `codex`       | —                        | `~/.agents/skills`          | `~/.codex/skills`                      | No                   | `~/.codex/AGENTS.md`           | `~/.codex/config.toml`                            | TOML (`mcp_servers`)  | `CODEX_HOME`          |
| `opencode`    | —                        | `~/.config/opencode/skills` | `~/.claude/skills`, `~/.agents/skills` | Yes                  | `~/.config/opencode/AGENTS.md` | `$XDG_CONFIG_HOME/opencode/opencode.{jsonc,json}` | JSONC (`mcp.servers`) | `OPENCODE_CONFIG_DIR` |
| `antigravity` | `agy`, `antigravity-cli` | `~/.gemini/config/skills`   | `~/.agents/skills`                     | Yes                  | `~/.gemini/config/AGENTS.md`   | `~/.gemini/config/mcp_config.json`                | JSON (`mcpServers`)   | —                     |
| `kiro`        | `kiro-cli`               | `~/.kiro/skills`            | —                                      | No                   | `~/.kiro/steering/AGENTS.md`   | `~/.kiro/settings/mcp.json`                       | JSON (`mcpServers`)   | —                     |
| `pi`          | —                        | `~/.pi/agent/skills`        | `~/.agents/skills`                     | No                   | `~/.pi/agent/AGENTS.md`        | `~/.pi/agent/mcp.json`                            | JSON (`mcpServers`)   | `PI_CODING_AGENT_DIR` |
| `omp`         | `oh-my-pi`               | `~/.omp/agent/skills`       | `~/.agents/skills`                     | Yes                  | `~/.omp/agent/AGENTS.md`       | `~/.omp/agent/mcp.json`                           | JSON (`mcpServers`)   | `PI_CODING_AGENT_DIR` |

## Notes

- **Smart skill fan-out:** When `[skills].source` is `~/.agents/skills`, harnesses that already scan `~/.agents/skills` natively (`codex`, `opencode`, `pi`, `omp`) skip redundant symlinks automatically unless `skills = true` is set on that `[harnesses.<name>]` entry. Antigravity also reads `~/.agents/skills` since 1.5.16 with `~/.gemini/config/skills` taking precedence on collisions; set `skills = true` if you still want explicit links there.
- **OpenCode 2:** Writes under `mcp.servers.<name>` (reusing `opencode.jsonc` or `opencode.json`; errors if both exist). Preserves unmanaged fields such as `protocol`.
- **Pi and OMP:** Both honor `PI_CODING_AGENT_DIR`; `harsync` rejects configurations where both resolve to the same destination file. OMP also discovers user-level instructions from `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md` and `~/.config/opencode/AGENTS.md` in addition to `~/.omp/agent/AGENTS.md`, so set `instructions = false` on `omp` if any of those harnesses already link your global instructions.
- **Extra profiles:** Declare `[harnesses.<name>]` with `agent` and `config_dir` (and optional `skills = false` / `instructions = false`) so syncing is identical from every shell regardless of `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `OPENCODE_CONFIG_DIR` or `PI_CODING_AGENT_DIR`.
