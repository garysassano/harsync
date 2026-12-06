# harsync

One desired state for every AI coding harness: keep skills, global instructions, MCP servers, extra profiles and plugin bundles in sync across Claude Code, Codex, OpenCode, Antigravity CLI, Kiro CLI, Pi and OMP from a single human-owned TOML file.

`harsync` is the third piece of a small Rust CLI trifecta:

- **mise** manages tools, runtimes, environment variables and tasks.
- **omnifob** manages cloud credentials across CLIs with agent-first safety guardrails.
- **harsync** manages coding harnesses as desired state, smoothing out differences in config formats, paths, scanned directories and plugin layouts across vendors.

## Quick start

Generate a starter `~/.config/harsync/config.toml` from the harnesses already installed on your machine (`harsync init --write`), or write one directly (override with `--config` / `$HARSYNC_CONFIG`). Declare harnesses once under `[harnesses]`, MCP servers under `[mcp.<name>]`, and bundles under `[bundles.<name>]`:

```toml
#:schema https://raw.githubusercontent.com/garysassano/harsync/v0.2.0/schema/config.schema.json

[include]
layers = ["local.toml"]
scopes = ["~/git-*/harsync.toml"]

[skills]
source = "~/.agents/skills"
follow_source_links = true

[instructions]
source = "~/.agents/AGENTS.md"

# Harnesses that already scan ~/.agents/skills natively (codex, opencode, pi, omp)
# skip redundant skill links automatically unless overridden with `skills = true`.
[harnesses]
claude = true
codex = true
opencode = true
antigravity = { skills = true }
kiro = true
pi = true
omp = { instructions = false }
claude-work = { agent = "claude", config_dir = "~/.claude-work", skills = false, instructions = false }

# MCP servers fan out to every MCP-enabled harness in the same scope by default.
# Narrow with `targets = [...]` or `exclude_targets = [...]` when needed.
[mcp.docs]
command = "npx"
args = ["-y", "@example/docs-mcp@1.0.0"]
pass_env = ["DOCS_API_KEY"]

[mcp.remote]
url = "https://mcp.example.com/v1"
bearer_token_env = "REMOTE_TOKEN"
exclude_targets = ["pi"]

# Agent Plugins bundles record resolved commits, skill digests and MCP definitions
# in a sibling `harsync.lock` file — `config.toml` stays 100% human-owned.
[bundles.team-pack]
source = "owner/repo"
skills = ["skill-a", "skill-b"]
mcp = ["pack-srv"]
```

Validate, preview, and apply:

```sh
harsync config check
harsync apply --dry-run
harsync apply
harsync status
harsync doctor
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
- [Configuration guide](docs/guides/configuration.md): config layout, layers, scopes, MCP env refs, bundles and `harsync.lock`.
- [Usage guide](docs/guides/usage.md): daily workflow, conflict resolution, live MCP checks, portable `mcp.json` export and import.
- [Harnesses](docs/harnesses/README.md): supported harnesses, native paths, scanned directories and MCP formats.
- [Decisions](docs/decisions.md): architectural choices and their reasons.
- [Config schema](schema/config.schema.json): JSON Schema for editor completion and `taplo check`.

Licensed under the [MIT license](LICENSE).
