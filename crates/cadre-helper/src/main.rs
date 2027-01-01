//! Minimal `std`-only platform helper binary for CADRE OS confinement.
//!
//! Intentionally depends only on the Rust standard library (plus thin OS syscall
//! crates added per target platform in Phase 1) to keep the release binary tiny
//! and portable inside isolated sandboxes.

use std::io::{self, Write};
use std::process::ExitCode;

/// Crate version string reported by `--version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Parsed CLI command for `cadre-helper`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Print version metadata.
    Version,
    /// Print usage text.
    Help,
}

/// Errors returned while parsing `cadre-helper` CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// No subcommand or flag was supplied.
    MissingCommand,
    /// An unrecognized subcommand or flag was supplied.
    UnknownCommand(String),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingCommand => write!(f, "missing subcommand; run `cadre-helper --help`"),
            Self::UnknownCommand(arg) => {
                write!(f, "unknown subcommand `{arg}`; run `cadre-helper --help`")
            }
        }
    }
}

/// Parse CLI arguments (excluding `argv[0]`).
pub fn parse_args<I, S>(args: I) -> Result<Command, ParseError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Err(ParseError::MissingCommand);
    };

    match first.as_ref() {
        "-V" | "--version" | "version" => Ok(Command::Version),
        "-h" | "--help" | "help" => Ok(Command::Help),
        other => Err(ParseError::UnknownCommand(other.to_owned())),
    }
}

fn execute<W, E>(args: &[String], stdout: &mut W, stderr: &mut E) -> ExitCode
where
    W: Write,
    E: Write,
{
    match parse_args(args) {
        Ok(Command::Version) => {
            let _ = writeln!(stdout, "cadre-helper {VERSION}");
            ExitCode::SUCCESS
        }
        Ok(Command::Help) => {
            let _ = writeln!(
                stdout,
                "cadre-helper {VERSION}\n\nUsage:\n  cadre-helper [--version | --help]"
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            let _ = writeln!(stderr, "error: {err}");
            ExitCode::from(2)
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    execute(&args, &mut stdout, &mut stderr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_and_help_flags() {
        assert_eq!(parse_args(["--version"]), Ok(Command::Version));
        assert_eq!(parse_args(["-V"]), Ok(Command::Version));
        assert_eq!(parse_args(["version"]), Ok(Command::Version));
        assert_eq!(parse_args(["--help"]), Ok(Command::Help));
        assert_eq!(parse_args(["-h"]), Ok(Command::Help));
        assert_eq!(parse_args(["help"]), Ok(Command::Help));
    }

    #[test]
    fn rejects_missing_and_unknown_commands() {
        assert_eq!(
            parse_args(Vec::<String>::new()),
            Err(ParseError::MissingCommand)
        );
        assert_eq!(
            parse_args(["bogus"]),
            Err(ParseError::UnknownCommand("bogus".to_owned()))
        );
    }

    #[test]
    fn execute_writes_expected_output() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute(&["--version".to_owned()], &mut out, &mut err);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(
            String::from_utf8_lossy(&out),
            format!("cadre-helper {VERSION}\n")
        );
        assert_eq!(err, b"");
    }
}
