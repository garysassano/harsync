# Architecture decisions

## 1. Standalone Rust workspace (`harsync-core` + `harsync`)

All planning, validation, rendering, format-preserving editing and state management live in `harsync-core`, which denies `clippy::print_stdout` and `clippy::print_stderr`. The `harsync` binary crate handles CLI parsing, exit codes and formatting. This matches `omnifob` and keeps the core testable and embeddable without leaking output or secrets.

## 2. Single binary name (`harsync`)

Unlike `omnifob` (`fob`), which is typed on every cloud command, harness syncing runs occasionally (`harsync sync`, `harsync diff`, `harsync doctor`). A single 7-letter name avoids `PATH` collisions and keeps release archives simple.

## 3. Unified harness-first TOML schema (`[harnesses.<name>]`)

`~/.config/harsync/config.toml` matches `mise` and `omnifob`, with `schema/config.schema.json` generated via `schemars` (Draft 07) and parity-tested in CI.

Rather than repeating target lists across `[skills]`, `[instructions]`, every MCP server and every bundle — and treating extra profiles as a separate `[accounts.*]` concept — every harness in use is declared once under `[harnesses.<name>]`:

- Built-in harnesses (`[harnesses.claude]`, `[harnesses.codex]`, ...) and extra profiles (`[harnesses.claude-work]` with `agent = "claude"` and `config_dir = "~/.claude-work"`) share one uniform schema and toggle set (`skills`, `instructions`, `mcp`).
- `skills` defaults to automatic detection: `harsync` skips creating redundant symlinks when the harness already scans `[skills].source` natively (for example Codex, OpenCode, Pi and OMP reading `~/.agents/skills`), while still allowing explicit `skills = true` or `skills = false`.
- MCP servers and bundles default to every declared harness with `mcp = true`, with optional `targets` or `exclude_targets` overrides.

Programmatic config edits use `toml_edit` and fold `$HOME` back to `~/` by default so dotfile diffs stay clean.

## 4. Unified built-in harness registry

Every supported harness is declared in one typed registry entry covering skills directory, scanned directories (`also_scans` + `off_when_env`), `one_skill_per_name` deduplication, global instruction path, MCP config path/format/key-path/field-mapping, default `config_dir` and environment variable override. Keeping all of these together eliminates drift between subsystems.

## 5. One unified state store per scope

All durable ownership records (skill links, instruction links, MCP entries, bundle commits/selections and MCP tool pins) live in `~/.local/state/harsync/state.json`, loaded once and saved once per run under a non-blocking `std::fs::File::try_lock()` lock with a crash-safe `pending.json` journal. No dotfiles are dropped inside harness skill directories. Disposable token-cost estimates live separately in `cache.json`, and entry-level MCP backups plus pre-attach instruction backups live under `backups/`.

## 6. Desired-state drift and Plan → Validate → Apply

Drift is always evaluated from desired state vs. live native state first; last-written hashes exist only to tell a real hand edit apart from a clean update. Every resource is planned and validated before any write occurs, and a broken declaration fails non-zero before touching disk.

## 7. OpenCode 2 native layout only

OpenCode 2 nests MCP servers under `mcp.servers.<name>` and ignores per-server fields such as `protocol` in the deprecated top-level `mcp.<name>` layout. `harsync` writes `mcp.servers.<name>` exclusively, preserves unmanaged fields, and migrates owned legacy top-level entries cleanly on sync while leaving unmanaged top-level entries alone.

## 8. Alternative MCP delivery (such as `openai/mcpfs`)

Tools such as [openai/mcpfs](https://github.com/openai/mcpfs) project MCP servers as a read-only Linux FUSE / virtio-fs filesystem (`tools/`, `resources/`, `skills/`) so agents invoke tools through standard shell commands without loading large JSON tool schemas into every turn or depending on divergent native MCP clients. `harsync` does not embed a runtime FUSE daemon, because `mcpfs` is Linux-only and orthogonal to config syncing; however, `[mcp.servers.*]` is kept portable so a future export target (generating `mcpfs` mount commands or systemd units from the same declarations) can be added cleanly without changing the core schema.
