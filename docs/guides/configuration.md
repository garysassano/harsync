# Configuration guide

`harsync` reads one TOML file at `~/.config/harsync/config.toml` (overridden by `--config` or `$HARSYNC_CONFIG`, or `$XDG_CONFIG_HOME/harsync/config.toml` when `$XDG_CONFIG_HOME` is absolute).

Start from a detected baseline for the harnesses already installed on your machine:

```sh
harsync init --write
```

## Schema validation

Add the `#:schema` directive on line 1 for editor autocompletion and `taplo check`:

```toml
#:schema https://raw.githubusercontent.com/garysassano/harsync/v0.1.0/schema/config.schema.json
```

Validate the file offline at any time with `harsync config check`.

## Harnesses and extra profiles

Every harness you want managed lives under `[harnesses.<name>]`:

```toml
[harnesses.claude]
[harnesses.codex]
[harnesses.opencode]
[harnesses.antigravity]
[harnesses.kiro]
[harnesses.pi]
```

Each entry supports three optional booleans:

- `skills`: defaults to smart auto-detection (`false` when the harness natively scans `[skills].source`, `true` otherwise). Set `skills = true` or `skills = false` to override explicitly.
- `instructions`: defaults to `true` for harnesses that support a global instruction file.
- `mcp`: defaults to `true` for harnesses that support native MCP configuration.

An additional profile for an account-capable harness (`claude`, `codex`, `opencode`, `pi`, `omp`) uses the exact same table with `agent` and `config_dir`:

```toml
[harnesses.claude-work]
agent = "claude"
config_dir = "~/.claude-work"
skills = false
instructions = false
```

Declaring the profile makes `harsync` shell-independent: even when `mise` or `direnv` exports `CLAUDE_CONFIG_DIR=~/.claude-work`, plain `[harnesses.claude]` continues syncing `~/.claude` while `[harnesses.claude-work]` syncs `~/.claude-work`.

## Skills and global instructions

```toml
[skills]
source = "~/.agents/skills"
follow_source_links = true

[instructions]
source = "~/.agents/AGENTS.md"
```

When `follow_source_links = true`, symlinks inside `[skills].source` are resolved safely (rejecting ancestor loops and destination overlaps) while preserving logical link names. When a source symlink is broken, orphan pruning is suppressed on targets so valid links are never accidentally deleted.

Global instructions are symlinked to each enabled harness's native path (such as `~/.claude/CLAUDE.md` or `~/.kiro/steering/AGENTS.md`). Existing native files are backed up before linking and restored if the harness is later detached.

## MCP servers

Servers declared under `[mcp.servers.<name>]` default to all declared harnesses with `mcp = true`. Narrow targeting with `targets = [...]` or `exclude_targets = [...]`:

```toml
[mcp.servers.docs]
transport = "stdio"
command = "npx"
args = ["-y", "@example/docs-mcp@1.0.0"]
env = { LOG_LEVEL = "info", DOCS_API_KEY = { from_env = "DOCS_API_KEY" } }

[mcp.servers.remote]
transport = "streamable-http"
url = "https://mcp.example.com/v1"
bearer_token_env = "REMOTE_MCP_TOKEN"
exclude_targets = ["pi"]
```

Secrets in sensitive environment variables or headers must use `{ from_env = "VAR_NAME" }` or `bearer_token_env = "VAR_NAME"`. `harsync` renders the native env-reference syntax required by each harness (`${VAR}`, `{env:VAR}`, or `env_vars` / `bearer_token_env_var`) and preserves comments in JSONC and TOML files.

## Agent Plugins bundles

Declare bundles that conform to the [Agent Plugins](https://agent-plugins.org/) specification under `[bundles.<name>]`:

```toml
[bundles.team-tools]
source = "owner/repo"
plugin = "team-tools"

[bundles.team-tools.skills]
exclude = []

[bundles.team-tools.mcp]
include = ["docs"]
exclude_targets = ["claude-work"]
```

- Omitting `[bundles.<name>.skills]` or `[bundles.<name>.mcp]` installs nothing of that kind; set `exclude = []` to install all portable items (and pick up new upstream items on `harsync bundle update`).
- Set `include = [...]` to opt in strictly to named items; new upstream items are reported without being auto-installed.
- Locally hand-edited unpacked skills or MCP server entries are protected from overwrite or removal unless `--force` is passed.
