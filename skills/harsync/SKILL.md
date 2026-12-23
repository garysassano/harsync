---
name: harsync
description: Sync skills, global instructions, MCP servers, profiles and plugin bundles across AI coding harnesses with `harsync`. Use when checking harness drift, validating `~/.config/harsync/config.toml`, inspecting MCP server sync or live tool health, or updating unpacked bundles and `harsync.lock`.
metadata:
  harsync-version: "0.4.0"
---

# Syncing harnesses with harsync

`harsync` keeps AI coding harnesses (Claude Code and extra profiles, Codex, OpenCode, Antigravity CLI, Kiro CLI, Pi, OMP and DeepSeek Harness `dsh`) in sync from `~/.config/harsync/config.toml` (with optional `[include]` layers and per-tree scopes, plus sibling `harsync.lock` files for bundles).

## Safe checks first

Prefer read-only inspection commands before mutating native harness files:

```sh
harsync config check
harsync status
harsync diff
harsync apply --dry-run
harsync doctor
harsync mcp check --live
```

Pass `--json` for structured output. Leave `harsync`'s stderr alone: on failure the last line of stderr is `harsync-error: ` followed by JSON (`code`, `message`, and structured details).

## Guardrails

- On Windows, skill links are junctions, and an instructions file that starts with `<!-- Managed by harsync: points to ... -->` is a pointer file standing in for a symlink. Edit the file it names, never the pointer file.
- Never print or commit secret values (API keys, tokens, headers, or credentials inside MCP configs). MCP servers reference secrets through `pass_env`, `{ from_env = "VAR" }`, or `bearer_token_env` only.
- Never pass `--force` or `--resolve ...=replace` without first inspecting `harsync diff` and confirming with the user that overwriting a hand-edited or unmanaged native entry is intended.
- Extra harness profiles (`agent` + `config_dir` under `[harnesses]`) make `harsync` independent of the invoking shell's `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `OPENCODE_CONFIG_DIR`, `PI_CODING_AGENT_DIR` or `DSH_HOME`. If `harsync doctor` reports an undeclared environment redirect, declare the profile rather than unsetting the variable as a workaround.
- Scope files (`[include].scopes`) isolate untargeted declarations to their own scope; never add personal harnesses to a client scope's `targets` unless explicitly requested.
