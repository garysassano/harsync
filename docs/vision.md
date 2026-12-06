# Vision

## The problem

AI coding harnesses — Claude Code, Codex, OpenCode, Antigravity CLI, Kiro CLI, Pi, OMP — each invent their own conventions for skills, global instruction files, MCP server configs, multi-account directories and plugin bundles.

- Skills live in `~/.claude/skills`, `~/.gemini/config/skills`, `~/.kiro/skills`, or are scanned automatically from `~/.agents/skills` and `~/.claude/skills` — sometimes with deduplication, sometimes not.
- Global instructions are `CLAUDE.md` in one harness, `AGENTS.md` in another, and live under `steering/` in a third.
- MCP configs span JSON (`mcpServers`), JSONC (`mcp.servers` with combined `command` arrays and `{env:VAR}`), and TOML (`[mcp_servers.<name>]` with `env_vars` and `bearer_token_env_var`).
- Running a second account profile (`CLAUDE_CONFIG_DIR`) quietly breaks naive sync scripts that depend on the invoking shell.

## The idea

One desired state for every coding harness, built as the third member of a Rust CLI trifecta:

- **mise** manages tools, runtimes, environment variables and tasks (`mise.toml`).
- **omnifob** manages cloud credentials across CLIs (`~/.config/omnifob/config.toml`).
- **harsync** manages coding harnesses (`~/.config/harsync/config.toml`).

Declare your skills source, global instruction file, multi-account profiles, MCP servers and Agent Plugins bundles once. `harsync` plans every change read-only, validates all declarations and ownership checks before touching disk, edits native JSONC and TOML files surgically without clobbering comments or unmanaged settings, keeps bounded backups, and checks MCP servers live without ever printing secret values.

## What it is not

- Not a harness wrapper or launcher. Each harness runs natively with its own config files.
- Not a web dashboard, plugin marketplace UI, or prompt-injection linter.
- Not a secrets store. Static secrets live in environment variables or a dedicated store; `harsync` writes env-var references (`from_env`) and refuses plaintext credentials.
