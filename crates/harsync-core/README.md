# harsync-core

The library behind [harsync](https://github.com/garysassano/harsync): TOML configuration and validation, the unified built-in AI coding harness registry, desired-state planning, format-preserving writers and state management.

The command-line crate only handles presentation; all domain logic lives here and denies `clippy::print_stdout` and `clippy::print_stderr` so no sensitive value can reach a terminal by accident.

The API follows `harsync`'s version and may change between `0.x` releases.

Licensed under the MIT license.
