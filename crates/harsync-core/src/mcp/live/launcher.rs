//! Detects package and container launchers that run whatever version is current.

use std::path::Path;

/// How a launcher's command line is laid out.
struct Syntax {
    /// Name used in messages.
    label: &'static str,
    /// Options that name the package to run instead of the first argument.
    package_flags: &'static [&'static str],
    /// Other options followed by a separate value.
    value_flags: &'static [&'static str],
    is_pinned: fn(&str) -> bool,
}

const NPM_VALUE_FLAGS: &[&str] = &[
    "-c",
    "--call",
    "-w",
    "--workspace",
    "--registry",
    "--cache",
    "--prefix",
    "--userconfig",
    "--loglevel",
];
const NPX: Syntax = Syntax {
    label: "npx",
    package_flags: &["-p", "--package"],
    value_flags: NPM_VALUE_FLAGS,
    is_pinned: npm_is_pinned,
};
const UV: Syntax = Syntax {
    label: "uvx",
    package_flags: &["--from"],
    value_flags: &[
        "-p",
        "--python",
        "-w",
        "--with",
        "--with-editable",
        "--with-requirements",
        "-i",
        "--index-url",
        "--extra-index-url",
        "--index",
        "--default-index",
        "-f",
        "--find-links",
        "-c",
        "--constraints",
        "-b",
        "--build-constraints",
        "--overrides",
        "-P",
        "--upgrade-package",
        "--refresh-package",
        "--reinstall-package",
        "-C",
        "--config-setting",
        "--index-strategy",
        "--keyring-provider",
        "--resolution",
        "--prerelease",
        "--exclude-newer",
        "--link-mode",
        "--python-platform",
        "--env-file",
        "--config-file",
        "--cache-dir",
        "--directory",
        "--project",
        "--color",
        "--allow-insecure-host",
    ],
    is_pinned: python_is_pinned,
};
const PIPX: Syntax = Syntax {
    label: "pipx",
    package_flags: &["--spec"],
    value_flags: &["--python", "-i", "--index-url", "--pip-args", "--with"],
    is_pinned: python_is_pinned,
};

/// Checks whether common package and container launchers (`npx`, `bunx`,
/// `pnpm dlx`, `uvx`, `pipx run`, `docker run` and similar) pin an explicit
/// version, and says what is not pinned if they do not.
pub fn check_launcher_pin(command: &str, args: &[String]) -> Option<String> {
    let base = Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(command)
        .to_ascii_lowercase();
    let base = [".exe", ".cmd", ".bat"]
        .iter()
        .find_map(|suffix| base.strip_suffix(suffix))
        .unwrap_or(&base);

    let (syntax, rest) = match base {
        "npx" => (NPX, args),
        "bunx" => (
            Syntax {
                label: "bunx",
                ..NPX
            },
            args,
        ),
        "npm" => (NPX, after_subcommand(args, &["exec", "x"])?),
        "bun" => (
            Syntax {
                label: "bunx",
                ..NPX
            },
            after_subcommand(args, &["x"])?,
        ),
        // `-c` is a switch here, not an option with a value.
        "pnpm" | "yarn" => (
            Syntax {
                label: "dlx",
                value_flags: &["--allow-build", "--registry"],
                ..NPX
            },
            after_subcommand(args, &["dlx"])?,
        ),
        "uvx" => (UV, args),
        "uv" => (
            UV,
            after_subcommand(after_subcommand(args, &["tool"])?, &["run"])?,
        ),
        "pipx" => (PIPX, after_subcommand(args, &["run"])?),
        "docker" | "podman" => {
            let rest = after_subcommand(args, &["run"]).or_else(|| {
                after_subcommand(args, &["container"])
                    .and_then(|rest| after_subcommand(rest, &["run"]))
            })?;
            let image = container_image(rest)?;
            return (!image.contains("@sha256:"))
                .then(|| format!("container image '{image}' is not pinned by @sha256 digest"));
        }
        _ => return None,
    };

    let package = packages(rest, &syntax)
        .into_iter()
        .find(|package| !(syntax.is_pinned)(package))?;
    Some(format!(
        "{} package '{package}' is not pinned to an exact version",
        syntax.label
    ))
}

/// The arguments after a subcommand, if the first argument that is not an option is one.
fn after_subcommand<'a>(args: &'a [String], names: &[&str]) -> Option<&'a [String]> {
    let at = args.iter().position(|arg| !arg.starts_with('-'))?;
    names.contains(&args[at].as_str()).then(|| &args[at + 1..])
}

/// The packages a launcher installs: those named by options, else the first argument.
fn packages<'a>(args: &'a [String], syntax: &Syntax) -> Vec<&'a str> {
    let mut named = Vec::new();
    let mut args = args.iter().map(String::as_str);
    let mut positional = None;
    while let Some(arg) = args.next() {
        if arg == "--" {
            positional = args.next();
            break;
        }
        if !arg.starts_with('-') {
            positional = Some(arg);
            break;
        }
        if syntax.package_flags.contains(&arg) {
            named.extend(args.next());
        } else if let Some((flag, value)) = arg.split_once('=')
            && syntax.package_flags.contains(&flag)
        {
            named.push(value);
        } else if syntax.value_flags.contains(&arg) {
            args.next();
        }
    }
    if named.is_empty() {
        named.extend(positional);
    }
    named
}

/// The image of a `docker run` or `podman run` command line.
///
/// Most of their options take a value, so this lists the ones that do not.
fn container_image(args: &[String]) -> Option<&str> {
    const SWITCHES: &[&str] = &[
        "--detach",
        "--disable-content-trust",
        "--env-host",
        "--help",
        "--http-proxy",
        "--init",
        "--interactive",
        "--no-healthcheck",
        "--no-hostname",
        "--no-hosts",
        "--oom-kill-disable",
        "--privileged",
        "--publish-all",
        "--quiet",
        "--read-only",
        "--read-only-tmpfs",
        "--replace",
        "--rm",
        "--rmi",
        "--sig-proxy",
        "--tls-verify",
        "--tty",
        "--use-api-socket",
    ];
    const SHORT_SWITCHES: &str = "ditPq";

    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--" {
            return args.next();
        }
        let takes_next = if arg.starts_with("--") {
            !arg.contains('=') && !SWITCHES.contains(&arg)
        } else if let Some(cluster) = arg.strip_prefix('-') {
            // `-it` is two switches, `-eA=b` has its value attached, `-e` has it next.
            cluster
                .trim_start_matches(|c| SHORT_SWITCHES.contains(c))
                .chars()
                .count()
                == 1
        } else {
            return Some(arg);
        };
        if takes_next {
            args.next();
        }
    }
    None
}

fn is_local_path(spec: &str) -> bool {
    spec.starts_with(['.', '/', '~']) || spec.starts_with("file:")
}

fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn npm_is_pinned(spec: &str) -> bool {
    if is_local_path(spec) {
        return true;
    }
    if let Some((_, commit)) = spec.rsplit_once('#') {
        return is_commit(commit);
    }
    spec.rsplit_once('@').is_some_and(|(name, version)| {
        let version = version.strip_prefix('v').unwrap_or(version);
        let core = version.split(['-', '+']).next().unwrap_or_default();
        let parts: Vec<&str> = core.split('.').collect();
        !name.is_empty() && parts.len() == 3 && parts.iter().all(|part| is_number(part))
    })
}

fn python_is_pinned(spec: &str) -> bool {
    if is_local_path(spec) {
        return true;
    }
    if spec.contains("://") {
        let spec = spec.split('#').next().unwrap_or(spec);
        return match spec.strip_prefix("git+") {
            Some(git) => git.rsplit_once('@').is_some_and(|(_, rev)| is_commit(rev)),
            None => true,
        };
    }
    spec.rsplit_once("==")
        .or_else(|| spec.rsplit_once('@'))
        .is_some_and(|(_, version)| {
            let version = version.trim();
            version.starts_with(|c: char| c.is_ascii_digit())
                && !version.contains(['*', ',', '<', '>'])
        })
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(line: &str) -> Option<String> {
        let mut words = line.split_whitespace().map(str::to_string);
        let command = words.next().unwrap();
        check_launcher_pin(&command, &words.collect::<Vec<_>>())
    }

    #[test]
    fn pinned_launchers_are_accepted() {
        for line in [
            "npx -y @scope/pkg@1.2.3",
            "npx -y pkg@1.2.3-beta.1",
            "npx -p pkg@1.2.3 some-command",
            "npx --package=pkg@1.2.3 -- some-command",
            "npx ./local-server",
            "npm exec -- pkg@1.2.3",
            "bunx pkg@1.2.3",
            "pnpm --silent dlx pkg@1.2.3",
            "uvx pkg==2.0.0",
            "uvx pkg@2.0.0",
            "uvx --python 3.13 --from pkg[cli]==1.0 some-command",
            "uvx --from git+https://example.com/a/b@0123456789012345678901234567890123456789 b",
            "uv tool run pkg==2.0.0",
            "pipx run --spec pkg==1.0 some-command",
            "docker run --rm -it -e A=b --network host ghcr.io/a/b@sha256:abcd --flag",
            "docker run -ie A -eB=c ghcr.io/a/b@sha256:abcd",
            "docker container run ghcr.io/a/b@sha256:abcd",
            "docker compose up",
            "npm start",
            "my-server latest",
        ] {
            assert_eq!(check(line), None, "{line}");
        }
    }

    #[test]
    fn unpinned_launchers_name_the_package() {
        for (line, package) in [
            ("npx -y @scope/pkg@latest", "@scope/pkg@latest"),
            ("npx -y @scope/pkg", "@scope/pkg"),
            ("npx pkg@^1.2.3", "pkg@^1.2.3"),
            ("npx -p pkg some-command@1.2.3", "pkg"),
            ("npx -p a@1.2.3 -p b some-command", "b"),
            ("npx.cmd pkg", "pkg"),
            ("pnpm dlx -c pkg", "pkg"),
            ("uvx pkg", "pkg"),
            ("uvx pkg@latest", "pkg@latest"),
            ("uvx --from pkg>=1.0 some-command", "pkg>=1.0"),
            (
                "uvx --from git+https://example.com/a/b b",
                "git+https://example.com/a/b",
            ),
            ("uv tool run pkg", "pkg"),
            ("pipx run pkg", "pkg"),
            (
                "docker run -v /a:/b --name x ghcr.io/a/b:latest",
                "ghcr.io/a/b:latest",
            ),
        ] {
            let message = check(line).unwrap_or_else(|| panic!("{line} counts as pinned"));
            assert!(
                message.contains(&format!("'{package}'")),
                "{line}: {message}"
            );
        }
    }
}
