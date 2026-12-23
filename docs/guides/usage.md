# Usage guide

Every command supports `--json` for machine-readable output and `--config <PATH>` to override the config location. On failure, stderr ends with a single `harsync-error: {...}` JSON line carrying a stable `code`, `message`, and structured details.

## Daily workflow

Preview drift safely without writing any files:

```sh
harsync status
harsync diff
harsync apply --dry-run
```

Apply desired state across all configured harnesses:

```sh
harsync apply
```

Limit `diff` or `apply` to one resource kind when needed:

```sh
harsync apply --only mcp
harsync diff --only skills
```

On Windows, `harsync apply`, `status` and `doctor` say which harnesses have a pointer file instead of a symlink for their instructions (`pointer_files` and `pointer_file` with `--json`). `harsync diff` cannot tell in advance, because only trying shows whether Windows permits a symlink. See [Windows](configuration.md#windows).

## Resolving conflicts safely

`harsync` never silently overwrites unmanaged or hand-edited native entries:

- If a native MCP entry conflicts with desired state, `harsync apply` stops before writing and prints the conflicting `<target>:<name>` pair. Inspect `harsync diff`, then resolve explicitly with `--resolve <target>:<name>=replace` (or `adopt` when the entry matches desired state).
- If a real directory or foreign symlink collides with a skill name, pass `--force` only after confirming it is safe to replace.
- Every native MCP file write records a bounded, entry-level backup before mutating disk:

```sh
harsync mcp backups list
harsync mcp backups restore <ID>
```

## Health checks and live MCP verification

Run strictly read-only diagnostics across config, loaded layers and scopes, environment redirects, skills, instructions, MCP servers, and bundles:

```sh
harsync doctor
```

Run static MCP checks offline or probe live servers over MCP `2026-07-28` (`server/discover` with full `io.modelcontextprotocol/*` `_meta` envelope) with automatic `2025-11-25` (`initialize`) fallback:

```sh
harsync mcp check
harsync mcp check --live
harsync mcp check --live --accept-tools docs
```

Live checks pin canonical SHA-256 hashes of every tool definition in `~/.local/state/harsync/state.json` to flag unexpected tool description or schema changes (resetting pins automatically if a server's provenance changes between user and bundle), and cache approximate definition token costs in `~/.local/state/harsync/cache.json` so `harsync status` can display each server's context budget.

A live check runs a stdio server in its own process group and stops the whole group afterwards. Over HTTP it follows redirects only within the same origin, because the configured headers may carry credentials; a redirect elsewhere is reported with its target so you can put that URL in the config. `--timeout` covers the whole conversation with one server.

`harsync mcp check` also warns when a launcher runs whatever version is current: `npx`, `npm exec`, `bunx`, `pnpm dlx`, `yarn dlx`, `uvx`, `uv tool run` and `pipx run` need an exact version, `docker run` and `podman run` an image digest.

## Exporting and importing portable `mcp.json`

Export your effective MCP servers (both user-declared and locked bundle servers) as standard `mcp.json` (`{"mcpServers": {...}}`) with `${VAR}` references for tools such as `openai/mcpfs` or external runners:

```sh
harsync mcp export
harsync mcp export docs > mcp.json
```

Convert an existing `mcp.json` file or OpenCode config (or stdin via `-`) into copy-pasteable `[mcp.<name>]` TOML with `pass_env` and `bearer_token_env`. Warnings on stderr name servers and fields that could not be carried over. Credentials in plain text are never copied; the output refers to an environment variable for you to set instead:

```sh
harsync mcp import mcp.json
```

## Working with Agent Plugins bundles

Inspect a repository or local directory before declaring it in `config.toml`:

```sh
harsync bundle discover owner/repo
harsync bundle check
harsync bundle update
harsync bundle remove team-pack
harsync bundle prune --dry-run
```

`harsync bundle update` unpacks selected skills and writes resolved bundle metadata and MCP definitions to the sibling `harsync.lock` without rewriting `config.toml`. Every bundle is planned before anything is written, so a conflict in one leaves all of them as they were. Run `harsync apply` afterwards to fan changes out to your harnesses.

`harsync bundle prune` cleans up after bundles you deleted from `config.toml`: it removes their unpacked skills, `harsync.lock` entries and state records, and leaves locally modified skills alone unless you pass `--force`. `harsync doctor` warns when such leftovers exist; `harsync bundle update` never deletes them.

## Disabling or removing a harness

Setting a harness to `false` or deleting its `[harnesses]` entry makes the next `harsync apply` remove what harsync put there: its skill links, its instruction link or pointer file (restoring the file that was there before) and its unmodified MCP entries. A hand-edited MCP entry is reported as a conflict instead. Entries stay parked, untouched, while an environment variable such as `CLAUDE_CONFIG_DIR` redirects that harness to a directory no profile declares.
