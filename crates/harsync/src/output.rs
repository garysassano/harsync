//! Writing results to standard output and remarks to standard error.

use std::fmt::Arguments;
use std::io::{self, Write};

use harsync_core::EnvNotice;
use harsync_core::mcp::plan::ParkedNotice;
use serde::Serialize;

/// `print!` that does not panic when the reader is gone, as in `harsync status | head -1`.
macro_rules! out {
    ($($arg:tt)*) => { $crate::output::write(format_args!($($arg)*)) };
}
/// `println!` that does not panic when the reader is gone.
macro_rules! outln {
    () => { $crate::output::write(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::output::write(format_args!("{}\n", format_args!($($arg)*))) };
}
pub(crate) use {out, outln};

/// Writes to standard output. A closed pipe is not an error: the command still
/// finishes its work and reports its own exit status.
pub fn write(text: Arguments<'_>) {
    let mut stdout = io::stdout().lock();
    if let Err(err) = stdout.write_fmt(text).and_then(|()| stdout.flush())
        && err.kind() != io::ErrorKind::BrokenPipe
    {
        eprintln!("error: writing to standard output: {err}");
        std::process::exit(1);
    }
}

pub fn print_json<T: Serialize + ?Sized>(value: &T) -> anyhow::Result<()> {
    outln!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

pub fn print_notices(notices: &[EnvNotice]) {
    for notice in notices {
        match notice {
            EnvNotice::ShadowedByProfile {
                env_var,
                agent,
                profile,
                default_path,
            } => {
                eprintln!(
                    "note: {env_var} points at profile '{profile}'; '{agent}' continues syncing {}",
                    default_path.display()
                );
            }
            EnvNotice::UndeclaredRedirect {
                env_var,
                agent,
                redirected_path,
                default_path,
                hint,
            } => {
                eprintln!(
                    "warning: {env_var} redirects '{agent}' to {} instead of {}; {hint}",
                    redirected_path.display(),
                    default_path.display()
                );
            }
        }
    }
}

pub fn print_parked(parked: &[ParkedNotice]) {
    for p in parked {
        eprintln!(
            "warning: parked MCP entry '{}:{}' untouched at {} ({})",
            p.target,
            p.name,
            p.path.display(),
            p.reason
        );
    }
}
