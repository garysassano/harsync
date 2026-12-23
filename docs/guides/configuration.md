# Configuration guide

`harsync` reads one human-owned TOML file at `~/.config/harsync/config.toml` (overridden by `--config` or `$HARSYNC_CONFIG`, or `$XDG_CONFIG_HOME/harsync/config.toml` when `$XDG_CONFIG_HOME` is absolute). `harsync` never rewrites `config.toml` during sync or bundle updates; resolved bundle state lives in a sibling `harsync.lock` file.

Start from a detected baseline for the harnesses already installed on your machine:

```sh
harsync init --write
```

## Schema validation

Add the `#:schema` directive on line 1 for editor autocompletion and `taplo check`:

```toml
#:schema https://raw.githubusercontent.com/garysassano/harsync/v0.5.0/schema/config.schema.json
```

Validate the file (together with any included layers and scopes) offline at any time with `harsync config check`.

## Harnesses and extra profiles

Every harness you want managed lives in the `[harnesses]` registry as either `name = true`, `name = false` (equivalent to absent, useful for disabling a harness in a per-machine layer), or a table (`name = { ... }` or `[harnesses.<name>]`):

```toml
[harnesses]
claude = true
codex = true
opencode = true
antigravity = { skills = true }
kiro = true
pi = true
omp = { instructions = false }
claude-work = { agent = "claude", config_dir = "~/.claude-work", skills = false, instructions = false }
```

Each harness table supports these optional fields:

- `agent` + `config_dir`: required together for an extra profile on a harness that supports it (`claude`, `codex`, `opencode`, `pi`, `omp`, `dsh`).
- `skills`: defaults to smart auto-detection (`false` when the harness natively scans `[skills].source`, `true` otherwise). Set `skills = true` or `skills = false` to override explicitly. A harness whose own skills directory is `[skills].source` never gets links, because it already reads every skill there.
- `instructions`: defaults to `true` for harnesses that support a global instruction file.
- `mcp`: defaults to `true` for harnesses that support native MCP configuration.

Declaring an extra profile makes `harsync` shell-independent: even when `mise` or `direnv` exports `CLAUDE_CONFIG_DIR=~/.claude-work`, plain `claude` continues syncing `~/.claude` while `claude-work` syncs `~/.claude-work`.

## Composable includes: layers and scopes

The root `config.toml` may declare `[include]` with two distinct mechanisms:

```toml
[include]
layers = ["local.toml"]
scopes = ["~/git-*/harsync.toml"]
```

- **`layers`** (per-machine overrides): optional files resolved relative to the root config directory (missing files are ignored). Entries replace root entries whole (`kiro = false` removes `kiro` on that machine).
- **`scopes`** (per-tree additive configs, supporting `*` path wildcards): additive only — any harness, MCP server, or bundle name collision with the root, a layer, or another scope is an error naming both files.
- **Scope isolation rule**: untargeted declarations fan out strictly within their own scope. Root `[mcp.*]`, `[skills]`, and `[instructions]` stay on root harnesses; a scope file's `[mcp.*]`, `[skills]`, and `[instructions]` stay on that scope's harnesses (so a client MCP server in `~/git-acme/harsync.toml` can never accidentally leak into personal harnesses, and vice versa). Crossing scope boundaries requires naming the target explicitly in `targets = [...]`.

Only the root config file may contain `[include]` or `[settings]`. `harsync doctor` and `harsync config check` list every loaded layer and scope.

## Global settings

```toml
[settings]
live_timeout_secs = 20
```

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

### Windows

No administrator rights or Developer Mode are needed:

- Skill links are junctions, which every account may create. A junction only reaches a folder on a local drive, so a `[skills].source` on a network share or under `\\wsl$` is an error. Symlinks that already point to the right place stay as they are.
- Global instructions are symlinks where Windows permits them. Where it does not, `harsync` writes a small pointer file that leads the harness to `[instructions].source`: an `@path` import for Claude Code, and a sentence that tells every other agent to read the file. Editing the source needs no new `harsync apply` either way.
- A pointer file that already says the right thing stays, even if symlinks become possible later. If you edit one by hand, the next `harsync apply` backs it up before replacing it, as it does with a replaced symlink.

## MCP servers

Servers live directly under `[mcp.<name>]` and default to all MCP-enabled harnesses in the same scope. Narrow targeting with `targets = [...]` or `exclude_targets = [...]`:

```toml
[mcp.docs]
command = "npx"
args = ["-y", "@example/docs-mcp@1.0.0"]
pass_env = ["DOCS_API_KEY"]
env = { LOG_LEVEL = "info" }

[mcp.remote]
url = "https://mcp.example.com/v1"
bearer_token_env = "REMOTE_MCP_TOKEN"
exclude_targets = ["pi"]
```

- `transport` is inferred from `command` (`stdio`) or `url` (`streamable-http`) when omitted.
- Use `pass_env = ["VAR"]` for same-name environment pass-through (compatible with every harness including Codex `env_vars`), or `env = { TARGET = { from_env = "SOURCE" } }` when renaming.
- `args`, `env` and `pass_env` belong to servers with a `command`, `headers` and `bearer_token_env` to servers with a `url`. Setting one on the other kind is an error.
- Secrets in sensitive environment variables or headers must use `pass_env`, `{ from_env = "VAR" }`, or `bearer_token_env = "VAR"`. A name counts as sensitive if it contains a word such as `token`, `password`, `api_key`, `private_key` or `cookie`, unless it names a file (`TOKEN_FILE`). `harsync` renders the native env-reference syntax required by each harness (`${VAR}`, `{env:VAR}`, `${credential:VAR}`, or `env_vars` / `bearer_token_env_var`) and preserves comments in JSONC, TOML and YAML files.

## Agent Plugins bundles and `harsync.lock`

Declare bundles that conform to the [Agent Plugins](https://agent-plugins.org/) specification under `[bundles.<name>]`:

```toml
[bundles.team-pack]
source = "owner/repo"
rev = "v1.4.0"
skills = ["skill-a", "skill-b"]
mcp = ["pack-srv"]

[bundles.team-pack.overrides.pack-srv]
exclude_targets = ["claude-work"]
pass_env = ["PACK_TOKEN"]
options.opencode = { protocol = "2026-07-28" }
```

- `skills` and `mcp` are monomorphic lists of item names. Omitting either selects none of that kind; `["*"]` selects all current and future upstream items, optionally paired with `exclude_skills = [...]` or `exclude_mcp = [...]`.
- For repositories that publish plain skill folders without a `plugin.json` manifest, set `path = "relative/skills/dir"` instead of `plugin` (skills-only; mutually exclusive with `plugin` and MCP options). `path` can point either to a parent folder of skill directories or directly to a single skill directory containing `SKILL.md`.
- `targets` / `exclude_targets` on `[bundles.<name>]` set default routing for all MCP servers supplied by the bundle; `[bundles.<name>.overrides.<server>]` overrides routing (`targets`, `exclude_targets`), env/headers (`pass_env`, `env`, `headers`, `bearer_token_env`), or per-harness extra native fields (`options.<harness>`) for one bundled server.
- `harsync bundle update` writes resolved commits, skill file digests, and full resolved MCP server definitions to a sibling `harsync.lock` next to the declaring config file (`~/.config/harsync/harsync.lock` or `~/git-acme/harsync.lock`) so upstream MCP changes are reviewable in version control without ever modifying `config.toml`.
- A user `[mcp.<name>]` entry colliding with a bundle MCP server fails closed with an error naming both sources. Locally modified unpacked skills are protected from overwrite or removal unless `--force` is passed. A skill directory the bundle did not install, or one that two bundles both want, is a conflict.
- `source` is `owner/repo` on GitHub, a Git URL, a GitHub `/tree/<ref>/<dir>` URL, or a directory written as `~/dir`, `/dir` or `./dir`. `into = "<dir>"` unpacks the skills into a subdirectory of `[skills].source`.
- `rev` takes a branch, a tag or a full commit SHA. With a full SHA, `harsync bundle update` needs no network once the bundle is installed.
