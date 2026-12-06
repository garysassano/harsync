# harsync

One desired state for every AI coding harness: keep skills, global instructions, MCP servers, multi-account profiles and plugin bundles in sync across Claude Code, Codex, OpenCode, Antigravity CLI, Kiro CLI, Pi and OMP from a single TOML file.

`harsync` is the third piece of a small Rust CLI trifecta:

- **mise** manages tools, runtimes, environment variables and tasks.
- **omnifob** manages cloud credentials across CLIs with agent-first safety guardrails.
- **harsync** manages coding harnesses as desired state, smoothing out differences in config formats, paths, scanned directories and plugin layouts across vendors.

## Quick start

Write `~/.config/harsync/config.toml` (or pass `--config` / `$HARSYNC_CONFIG`):

```toml
#:schema https://raw.githubusercontent.com/garysassano/harsync/v0.1.0/schema/config.schema.json

[skills]
source = "~/.agents/skills"
follow_source_links = true
targets = ["claude", "antigravity", "kiro"]

[instructions]
source = "~/.agents/AGENTS.md"
targets = ["claude", "codex", "opencode", "antigravity", "kiro", "pi"]

[accounts.claude-alt]
agent = "claude"
config_dir = "~/.claude-alt"
skills = false
instructions = false

[mcp.servers.aws-mcp]
transport = "stdio"
command = "uvx"
args = [
  "mcp-proxy-for-aws-cli==2.0.0",
  "https://aws-mcp.us-east-1.api.aws/mcp",
  "--skip-auth",
]
targets = ["claude", "claude-alt", "codex", "opencode", "antigravity", "kiro", "pi", "omp"]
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
