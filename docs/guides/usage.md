# Usage guide

Every command supports `--json` for machine-readable output and `--config <PATH>` to override the config location. On failure, stderr ends with a single `harsync-error: {...}` JSON line carrying a stable `code`, `message`, and structured details.

## Daily workflow

Preview drift safely without writing any files:

```sh
harsync status
harsync diff
harsync sync --dry-run
```

Apply desired state across all configured harnesses:

```sh
harsync sync
```

Limit `diff` or `sync` to one resource kind when needed:

```sh
harsync sync --only mcp
harsync diff --only skills
```

## Resolving conflicts safely

`harsync` never silently overwrites unmanaged or hand-edited native entries:

- If a native MCP entry conflicts with desired state, `harsync sync` stops before writing and prints the conflicting `<target>:<name>` pair. Inspect `harsync diff`, then resolve explicitly with `--resolve <target>:<name>=replace` (or `adopt` when the entry matches desired state).
- If a real directory or foreign symlink collides with a skill name, pass `--force` only after confirming it is safe to replace.
- Every native MCP file write records a bounded, entry-level backup before mutating disk:

```sh
harsync mcp backups list
harsync mcp backups restore <ID>
```

## Health checks and live MCP verification

Run strictly read-only diagnostics across config, environment redirects, skills, instructions, MCP servers, and bundles:

```sh
harsync doctor
```

Run static MCP checks offline or probe live servers over MCP `2026-07-28` (`server/discover`) with automatic `2025-11-25` (`initialize`) fallback:

```sh
harsync mcp check
harsync mcp check --live
harsync mcp check --live --accept-tools docs
```

Live checks pin canonical SHA-256 hashes of every tool definition in `~/.local/state/harsync/state.json` to flag unexpected tool description or schema changes, and cache approximate definition token costs in `~/.local/state/harsync/cache.json` so `harsync status` can display each server's context budget.

## Exporting portable MCP config

Export your configured MCP servers as standard `mcp.json` (`{"mcpServers": {...}}`) with `${VAR}` environment references for tools such as `openai/mcpfs` or external runners:

```sh
harsync mcp export
harsync mcp export docs > mcp.json
```

## Working with Agent Plugins bundles

Inspect a repository or local directory before declaring it in `config.toml`:

```sh
harsync bundle discover owner/repo
harsync bundle check
harsync bundle update
harsync bundle remove team-tools
```

After `harsync bundle update` unpacks new skills or updates `[mcp.servers]` in `config.toml`, run `harsync sync` to fan the changes out to your harnesses.
