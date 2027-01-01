//! Minimal `std`-only platform helper binary for CADRE OS confinement.
//!
//! Intentionally depends only on the Rust standard library (plus thin OS syscall
//! crates per target platform) to keep the release binary tiny (`< 350 KB`) and
//! portable inside isolated sandboxes.

mod appcontainer;
mod cli;
mod probe;
mod protocol;
mod relay;

use std::io::{self, Write};
use std::process::ExitCode;

use crate::cli::{Command, parse_args, write_usage};

/// Crate version string reported by `--version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

fn execute(args: &[String], stdout: &mut dyn Write, stderr: &mut dyn Write) -> ExitCode {
    match parse_args(args) {
        Ok(Command::Version) => {
            let _ = writeln!(stdout, "cadre-helper {VERSION}");
            ExitCode::SUCCESS
        }
        Ok(Command::Help) => {
            write_usage(stdout, VERSION);
            ExitCode::SUCCESS
        }
        Ok(Command::Probe(action)) => probe::run(&action, stderr),
        Ok(Command::Relay(action)) => relay::run(&action, stderr),
        Ok(Command::AppContainer(ac_args)) => appcontainer::run(&ac_args, stderr),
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
    fn execute_writes_expected_version_and_rejects_bad_args() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute(&["--version".to_owned()], &mut out, &mut err);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(
            String::from_utf8_lossy(&out),
            format!("cadre-helper {VERSION}\n")
        );
        assert_eq!(err, b"");

        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        let code2 = execute(
            &["--version".to_owned(), "extra".to_owned()],
            &mut out2,
            &mut err2,
        );
        assert_eq!(code2, ExitCode::from(2));
        assert!(String::from_utf8_lossy(&err2).contains("unexpected argument"));
    }
}
