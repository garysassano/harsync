# Vision

## The problem

AI coding harnesses — Claude Code, Codex, OpenCode, Antigravity CLI, Kiro CLI, Pi, OMP, DeepSeek Harness — each invent their own conventions for skills, global instruction files, MCP server configs, profile directories and plugin bundles.

- Skills live in `~/.claude/skills`, `~/.gemini/config/skills`, `~/.kiro/skills`, or are scanned automatically from `~/.agents/skills` and `~/.claude/skills` — sometimes with deduplication, sometimes not.
- Global instructions are `CLAUDE.md` in one harness, `AGENTS.md` in another, and live under `steering/` in a third.
- MCP configs span JSON (`mcpServers`), JSONC (`mcp.servers` with combined `command` arrays and `{env:VAR}`), and TOML (`[mcp_servers.<name>]` with `env_vars` and `bearer_token_env_var`).
- Running a second profile (`CLAUDE_CONFIG_DIR`) quietly breaks naive sync scripts that depend on the invoking shell.

## The idea

`harsync` gives every AI coding harness one declarative desired state (`~/.config/harsync/config.toml`) and keeps each concern cleanly separated from companion developer tools:

- **mise** owns tools, runtimes, environment variables and tasks (`mise.toml`).
- **omnifob** owns cloud credentials across CLIs (`~/.config/omnifob/config.toml`).
- **harsync** owns coding harness configuration — skills, global instructions, MCP servers, extra profiles and Agent Plugins bundles (`~/.config/harsync/config.toml`).

Keeping those boundaries sharp means `harsync` stays small and focused: `mise` can switch per-directory profile environment variables (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`), `omnifob` can wrap credentialed MCP commands (`fob exec ...`), and `harsync` reconciles every harness's native files without overlapping either tool.

Declare your skills source, global instruction file, profiles, MCP servers and Agent Plugins bundles once. `harsync` plans every change read-only (`harsync diff`), validates all declarations and ownership checks before touching disk (`harsync apply`), edits native JSONC and TOML files surgically without clobbering comments or unmanaged settings, keeps bounded backups, and checks MCP servers live without ever printing secret values.

## What it is not

- Not a harness wrapper or launcher. Each harness runs natively with its own config files.
- Not a web dashboard, plugin marketplace UI, or prompt-injection linter.
- Not a secrets store. Static secrets live in environment variables or a dedicated store; `harsync` writes env-var references (`pass_env`, `{ from_env = "VAR" }`, `bearer_token_env`) refuses plaintext credentials in `env`, `headers`, URLs and options, and warns about ones in `args`.
