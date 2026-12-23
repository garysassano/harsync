# Architecture decisions

## 1. Standalone Rust workspace (`harsync-core` + `harsync`)

All planning, validation, rendering, format-preserving editing, lockfile resolution and state management live in `harsync-core`, which denies `clippy::print_stdout` and `clippy::print_stderr`. The `harsync` binary crate handles CLI parsing, exit codes and formatting. This matches `omnifob` and keeps the core testable and embeddable without leaking output or secrets.

## 2. Single binary name (`harsync`)

Unlike `omnifob` (`fob`), which is typed on every cloud command, harness syncing runs occasionally (`harsync apply`, `harsync diff`, `harsync doctor`). A single 7-letter name avoids `PATH` collisions and keeps release archives simple.

## 3. Human-owned TOML schema with one union (`[harnesses]`)

`~/.config/harsync/config.toml` matches `mise` and `omnifob`, with `schema/config.schema.json` generated via `schemars` (Draft 07) and parity-tested in CI.

- **Single union budget (`harnesses`)**: `[harnesses]` accepts `name = true`, `name = false` (equivalent to absent, needed for per-machine layer overrides), or a configuration table (`name = { ... }` / `[harnesses.<name>]`). Deserialization uses a custom Serde visitor rather than `#[serde(untagged)]` so `deny_unknown_fields` preserves exact typo diagnostics. Every other field (`[skills]`, `[instructions]`, `command` + `args`, `pass_env`, and bundle selection arrays) stays monomorphic.
- **Flat `[mcp.<name>]` + `[settings]`**: removing the intermediate `servers` table keeps MCP declarations flat while `[settings]` holds global defaults cleanly without reserving server names.
- **Uniform routing vocabulary**: `targets` and `exclude_targets` always name harnesses; bundle item selection uses `skills`, `exclude_skills`, `mcp` and `exclude_mcp` with `["*"]` selecting all current and future upstream items.
- **Smart skill auto-detection**: omitting `skills` on a harness skips redundant symlinks when that harness already scans `[skills].source` natively (for example Codex, OpenCode, Pi and OMP reading `~/.agents/skills`), while still allowing explicit `skills = true` or `skills = false`.

## 4. Composable includes: `layers` vs. `scopes`

`harsync` is intentionally working-directory-independent (unlike `mise`, which layers by `cwd`), so multi-machine and per-client customization uses fixed-path includes in the root config:

- **`[include].layers`** (`local.toml`): per-machine optional override files that replace root entries whole at entry level (including disabling a harness with `= false`).
- **`[include].scopes`** (`~/git-*/harsync.toml`): additive-only per-tree files (collisions fail closed naming both files, making merge order-independent).
- **Scope isolation rule**: untargeted declarations (`[mcp.*]`, `[skills]`, `[instructions]`, `[bundles.*]`) fan out strictly within their declaring scope so client-credential MCP servers in a client tree can never accidentally leak into personal harnesses, and personal servers do not auto-attach to client profiles. Crossing scope boundaries requires explicit `targets = [...]`.

## 5. Pure human-owned `config.toml` + tracked `harsync.lock`

`harsync` never rewrites `config.toml` during sync or bundle updates. Each config file that declares bundles owns a sibling `harsync.lock` (`~/.config/harsync/harsync.lock` or `~/git-<client>/harsync.lock`) recording resolved Git commits, skill file digests, and full resolved bundle MCP definitions. This keeps dotfile diffs 100% human-authored while making upstream MCP command/arg changes reviewable in version control, and lets `layers` and `scopes` compose without config write-back ambiguity. User routing or secret tweaks for a bundled server live under `[bundles.<name>.overrides.<server>]`; user `[mcp.<name>]` collisions fail closed.

## 6. Unified built-in harness registry

Every supported harness is declared in one typed registry entry covering skills directory, scanned directories (`also_scans` + `off_when_env`), `one_skill_per_name` deduplication, global instruction path, MCP config path/format/key-path/field-mapping, default `config_dir` and environment variable override. Keeping all of these together eliminates drift between subsystems.

## 7. One unified state store per scope

All machine-local ownership records (skill links, instruction links, MCP entries, bundle records, MCP provenance and MCP tool pins) live in `~/.local/state/harsync/state.json`, loaded once and saved once per run under a non-blocking `std::fs::File::try_lock()` lock with a crash-safe `pending.json` journal. No dotfiles are dropped inside harness skill directories. Disposable token-cost estimates live separately in `cache.json`, and entry-level MCP backups plus pre-attach instruction backups live under `backups/`.

## 8. Desired-state drift and Plan → Validate → Apply

Drift is always evaluated from desired state vs. live native state first; last-written hashes exist only to tell a real hand edit apart from a clean update. Every resource is planned and validated before any write occurs, and a broken declaration fails non-zero before touching disk.

## 9. OpenCode 2 native layout only

OpenCode 2 nests MCP servers under `mcp.servers.<name>` and ignores per-server fields such as `protocol` in the deprecated top-level `mcp.<name>` layout. `harsync` writes `mcp.servers.<name>` exclusively, preserves unmanaged fields, and migrates owned or adopted legacy top-level entries cleanly on apply while leaving unmanaged top-level entries alone.

## 10. Alternative MCP delivery (such as `openai/mcpfs`)

Tools such as [openai/mcpfs](https://github.com/openai/mcpfs) project MCP servers as a read-only Linux FUSE / virtio-fs filesystem (`tools/`, `resources/`, `skills/`) so agents invoke tools through standard shell commands without loading large JSON tool schemas into every turn or depending on divergent native MCP clients. `harsync` does not embed a runtime FUSE daemon, because `mcpfs` is Linux-only and orthogonal to config syncing; instead `harsync mcp export` projects effective MCP declarations to standard portable `mcp.json`, and `harsync mcp import` converts any `mcp.json` into `[mcp.<name>]` TOML.

## 11. Cargo's unused-manifest lints are denied

Rust 1.100 stabilised Cargo's own lints (`[lints.cargo]`). The workspace denies `unused_dependencies`, `unused_workspace_dependencies` and `unused_workspace_package_fields`: they warn by default, and `RUSTFLAGS=-D warnings` in CI applies only to rustc, so a dead manifest entry would pass unseen. `unused_dependencies` does not check `[dev-dependencies]`; `cargo shear` covers those in an occasional manual sweep.

## 12. Declarative plain-directory bundles instead of an imperative `install` command

Standalone third-party skills published outside an Agent Plugins `plugin.json` manifest are declared under `[bundles.<name>]` with `path = "<relative-dir>"` rather than fetched via an imperative `harsync install` command. That keeps `config.toml` as the single declarative source of truth and gives plain skill directories the same `rev` pinning, `harsync.lock` `sha256:` file digests, local-edit protection, and `harsync bundle update` lifecycle as Agent Plugins bundles.

## 13. Windows without symlink rights: junctions always, pointer files only as a fallback

Windows lets an account create symlinks only with Developer Mode or as an administrator, so 0.4.0 failed there for everyone else. Asking people to turn on Developer Mode fixes one computer at a time and is often not theirs to decide.

- **Skill links are always junctions**, also where a symlink would work, so there is one behaviour to test. Every account may create them, and Windows, the harnesses and Rust's standard library read them like directory symlinks. They need a local drive, so a network source is refused while planning. The `junction` crate creates them, because the standard library's `junction_point` is unstable.
- **Instructions stay symlinks where possible.** Junctions only exist for folders, so where a file symlink fails for lack of rights (error 1314, and no other error), `harsync` writes a pointer file. Agents without an import have to follow a sentence to reach the instructions, which is weaker than a symlink, so it is not the default.
- **Not a copy of the instructions**: it would be out of date after every edit until the next `harsync apply`. **Not a hard link**: editors that save by replacing the file break it silently.
- **A pointer file is recognised by its content**, and `state.json` keeps the hash of the one written, so an outdated one is replaced silently while a hand-edited one is backed up. One that already matches is left alone even if symlinks have become possible, so that turning Developer Mode on or off does not make files change back and forth.
- **CI runs the tests as a standard user on Windows too**, because GitHub's runners are elevated and would hide code that needs a symlink.
