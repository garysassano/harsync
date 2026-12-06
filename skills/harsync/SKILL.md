---
name: harsync
description: Sync skills, global instructions, MCP servers, profiles and plugin bundles across AI coding harnesses with `harsync`. Use when checking harness drift, validating `~/.config/harsync/config.toml`, inspecting MCP server sync or live tool health, or updating unpacked bundles.
metadata:
  harsync-version: "0.1.0"
---

# Syncing harnesses with harsync

`harsync` keeps AI coding harnesses (Claude Code and extra profiles, Codex, OpenCode, Antigravity CLI, Kiro CLI, Pi and OMP) in sync from `~/.config/harsync/config.toml`.

## Safe checks first

Prefer read-only inspection commands before mutating native harness files:

```sh
harsync config check
harsync status
harsync diff
harsync sync --dry-run
harsync doctor
harsync mcp check --live
```

Pass `--json` for structured output. Leave `harsync`'s stderr alone: on failure the last line of stderr is `harsync-error: ` followed by JSON (`code`, `message`, and structured details).

## Guardrails

- Never print or commit secret values (API keys, tokens, headers, or credentials inside MCP configs). MCP servers reference secrets through `from_env` only.
- Never pass `--force` or `--resolve ...=replace` without first inspecting `harsync diff` and confirming with the user that overwriting a hand-edited or unmanaged native entry is intended.
- Extra harness profiles (`[harnesses.<name>]` with `agent` and `config_dir`) make `harsync` independent of the invoking shell's `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `OPENCODE_CONFIG_DIR` or `PI_CODING_AGENT_DIR`. If `harsync doctor` reports an undeclared environment redirect, declare the `[harnesses.<name>]` profile rather than unsetting the variable as a workaround.
