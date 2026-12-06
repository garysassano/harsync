# harsync

One desired state for every AI coding harness: keep skills, global instructions, MCP servers, extra profiles and plugin bundles in sync across Claude Code, Codex, OpenCode, Antigravity CLI, Kiro CLI, Pi and OMP from a single TOML file.

`harsync` is the third piece of a small Rust CLI trifecta:

- **mise** manages tools, runtimes, environment variables and tasks.
- **omnifob** manages cloud credentials across CLIs with agent-first safety guardrails.
- **harsync** manages coding harnesses as desired state, smoothing out differences in config formats, paths, scanned directories and plugin layouts across vendors.

## Quick start

Write `~/.config/harsync/config.toml` (or pass `--config` / `$HARSYNC_CONFIG`). Declare each harness you use once under `[harnesses.<name>]` — built-in harnesses and extra profiles use the same table, and MCP servers default to every declared harness with MCP enabled:

```toml
#:schema https://raw.githubusercontent.com/garysassano/harsync/v0.1.0/schema/config.schema.json

[skills]
source = "~/.agents/skills"
follow_source_links = true

[instructions]
source = "~/.agents/AGENTS.md"

# Declare the harnesses on this machine once.
# Harnesses that already scan ~/.agents/skills natively (codex, opencode, pi, omp)
# skip redundant skill links automatically unless overridden with `skills = true`.
[harnesses.claude]
[harnesses.codex]
[harnesses.opencode]
[harnesses.antigravity]
[harnesses.kiro]
[harnesses.pi]

# A second profile is just another harness entry with `agent` and `config_dir`.
[harnesses.claude-work]
agent = "claude"
config_dir = "~/.claude-work"
skills = false
instructions = false

# MCP servers sync to all declared harnesses with MCP enabled by default.
# Narrow with `targets = [...]` or `exclude_targets = [...]` when needed.
[mcp.servers.docs]
transport = "stdio"
command = "npx"
args = ["-y", "@example/docs-mcp@1.0.0"]
```

Validate the config offline:

```sh
harsync config check
```

## Installation

Prebuilt binaries are published on GitHub Releases with build provenance (check a download with `gh attestation verify <file> --repo garysassano/harsync`):

```sh
mise use -g github:garysassano/harsync
# or
cargo binstall harsync
```

## Documentation

- [Vision](docs/vision.md): why harsync exists and how it fits beside mise and omnifob.
- [Harnesses](docs/harnesses/README.md): supported harnesses, native paths, scanned directories and MCP formats.
- [Decisions](docs/decisions.md): architectural choices and their reasons.
- [Config schema](schema/config.schema.json): JSON Schema for editor completion and `taplo check`.

Licensed under the [MIT license](LICENSE).
