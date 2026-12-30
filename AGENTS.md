# Agent Instructions

## Engineering approach

- Before adding or changing a harness, inspect the harness itself (its binary, CLI and native config files) rather than trusting stale documentation. Record what was verified in `docs/harnesses/`.
- Keep sync, planning, rendering and state logic in `harsync-core` and the command line in `harsync`, so the core stays usable as a library. `harsync-core` denies `clippy::print_stdout` and `clippy::print_stderr`.
- Always strive for the cleanest architecture, code organization and strategy first. While the version is `0.x`, backward compatibility is not a default requirement for config keys, state files or commands: prefer a clean break with a concrete benefit, move callers, tests and docs together, and name the break in the release notes. Keep reference docs describing the current design only; history lives in `docs/decisions.md` and release notes.
- Decide drift from the desired state and the native file, not the last write; keep last-written records only to tell a real hand edit apart.
- Plan and validate every resource before writing anything. A broken declaration or conflict blocks writes cleanly and exits non-zero.
- Keep durable state in one store per scope, loaded once and saved once per run under a lock.
- Never print or commit secret values: tokens, bearer headers, env values, or command arguments that carry credentials. Diffs and JSON output name changed fields only or mask sensitive values.
- Clear every host harness, XDG, git and harsync home environment variable in integration tests so tests can never touch real user configs.

## Pull requests

Changes go through a pull request, squash-merged after CI passes on Linux, macOS and Windows; `main` carries one commit per PR. Independent changes are separate PRs off `main`, each merged as soon as it is green, without waiting for the others; a change that cannot build without another may be stacked on it, and in a stack the Linux, macOS and Windows jobs run only on the top PR, which is merged with the PRs below it once CI passes there. A small change (a typo, a log line) may go straight to `main`. Releases batch the merged PRs in their notes.

PR titles, and so the commits on `main`, follow [Conventional Commits](https://www.conventionalcommits.org/): `<type>(<scope>): <description>`, checked by `.github/workflows/pr-title.yml`. Types: `feat`, `fix`, `docs`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`, `style`. Scopes name the area (`config`, `harnesses`, `state`, `skills`, `instructions`, `mcp`, `bundles`, `doctor`, `cli`, `deps`, `release`). Mark a breaking change with `!` before the colon and name it in the body. Direct commits to `main` follow the same format.

Put backticks around code identifiers in PR titles, as in ``fix(harnesses): honor `XDG_CONFIG_HOME` for OpenCode``.

Before pushing, run `cargo fmt --all`, `CARGO_BUILD_WARNINGS=deny cargo clippy --all-targets`, `cargo test`, `cargo deny --locked check`, `CARGO_BUILD_WARNINGS=deny cargo doc --workspace --no-deps` and (on a clean tree) `cargo package --workspace --locked --no-verify`. Format Markdown and YAML with `biome format --write`, then run `biome check .` and `arbitre`, as CI does.

Workflows name actions by major version (`actions/checkout@v7`), and `.github/workflows/actions.lock` pins each to a commit, transitive actions included. After changing a `uses:`, run `gh actions-lock --no-narrow` and commit the lockfile; `gh actions-lock --no-narrow --relock` takes new releases. CI checks the lockfile on every pull request.

## Documentation

- `README.md` stays short: what harsync is, installation, a quick start and links to docs. Reference material goes in `docs/guides/`, harness notes in `docs/harnesses/`, and design decisions in `docs/decisions.md`.
- Whenever `Config` changes, regenerate `schema/config.schema.json` with `HARSYNC_WRITE_SCHEMA=1 cargo test -p harsync-core --lib published_schema` and commit it in the same PR.

## Releasing

Release notes live only in GitHub releases; there is no CHANGELOG.md. They are written once, in the signed tag's message, and the release workflow copies them into the release.

1. Bump `version` in the workspace `Cargo.toml`, the `harsync-core` requirement in `crates/harsync/Cargo.toml`, `metadata.harsync-version` in `skills/harsync/SKILL.md` and the `#:schema` URLs in `README.md` and `docs/guides/configuration.md` (tests check these); build so `Cargo.lock` follows. Commit as `chore(release): X.Y.Z` and push.
2. Wait for CI to pass on that commit.
3. Write the notes: first line `harsync vX.Y.Z`, a blank line, then Markdown with `### Breaking changes`, `### Added`, `### Changed`, `### Fixed`, `### Security` as needed, written for users rather than as a commit list.
4. Tag with **`--cleanup=verbatim`**, otherwise Git drops every line starting with `#` and the headings disappear:

   ```sh
   git tag -s --cleanup=verbatim -F notes.md vX.Y.Z <commit>
   git push origin vX.Y.Z
   ```

5. The release workflow builds the binaries, publishes them with build provenance (GitHub records each asset's SHA-256 digest, so there is no checksum file), uses the tag message after its first line as the release text, and then publishes `harsync-core` and `harsync` to crates.io via Trusted Publishing (`crates-io-publishing` environment).
6. Verify the published release with `gh attestation verify`, `mise use github:garysassano/harsync@X.Y.Z`, and `cargo binstall harsync --version X.Y.Z`.
