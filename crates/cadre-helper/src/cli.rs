//! Strict, zero-dependency CLI parser for `cadre-helper`.

use std::error::Error;
use std::fmt;

use crate::probe::{DEFAULT_PROBE_TIMEOUT_MS, ProbeAction};

/// Parsed CLI command for `cadre-helper`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Print version metadata.
    Version,
    /// Print usage text.
    Help,
    /// Execute a confinement verification probe.
    Probe(ProbeAction),
}

/// Errors returned while parsing `cadre-helper` CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// No subcommand or flag was supplied.
    MissingCommand,
    /// An unrecognized subcommand or flag was supplied.
    UnknownCommand(String),
    /// A required argument or option value was missing.
    MissingArgument(&'static str),
    /// An argument value failed validation.
    InvalidArgument { name: &'static str, value: String },
    /// Unexpected trailing positional argument(s) were supplied.
    UnexpectedArgument(String),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCommand => write!(f, "missing subcommand; run `cadre-helper --help`"),
            Self::UnknownCommand(arg) => {
                write!(f, "unknown subcommand `{arg}`; run `cadre-helper --help`")
            }
            Self::MissingArgument(name) => write!(f, "missing required argument: {name}"),
            Self::InvalidArgument { name, value } => {
                write!(f, "invalid value for {name}: `{value}`")
            }
            Self::UnexpectedArgument(arg) => write!(f, "unexpected argument `{arg}`"),
        }
    }
}

impl Error for ParseError {}

fn reject_trailing<I, S>(iter: &mut I) -> Result<(), ParseError>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    if let Some(extra) = iter.next() {
        return Err(ParseError::UnexpectedArgument(extra.as_ref().to_owned()));
    }
    Ok(())
}

fn parse_probe<I, S>(iter: &mut I) -> Result<ProbeAction, ParseError>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    let sub = iter.next().ok_or(ParseError::MissingArgument(
        "probe action (`write` or `connect`)",
    ))?;
    match sub.as_ref() {
        "write" => {
            let path = iter
                .next()
                .ok_or(ParseError::MissingArgument("<path>"))?
                .as_ref()
                .to_owned();
            if path.is_empty() {
                return Err(ParseError::InvalidArgument {
                    name: "<path>",
                    value: path,
                });
            }
            reject_trailing(iter)?;
            Ok(ProbeAction::Write { path })
        }
        "connect" => {
            let host = iter
                .next()
                .ok_or(ParseError::MissingArgument("<host>"))?
                .as_ref()
                .to_owned();
            if host.is_empty() {
                return Err(ParseError::InvalidArgument {
                    name: "<host>",
                    value: host,
                });
            }
            let port_raw = iter
                .next()
                .ok_or(ParseError::MissingArgument("<port>"))?
                .as_ref()
                .to_owned();
            let port: u16 = port_raw.parse().map_err(|_| ParseError::InvalidArgument {
                name: "<port>",
                value: port_raw.clone(),
            })?;
            if port == 0 {
                return Err(ParseError::InvalidArgument {
                    name: "<port>",
                    value: port_raw,
                });
            }
            let mut timeout_ms = DEFAULT_PROBE_TIMEOUT_MS;
            while let Some(flag) = iter.next() {
                match flag.as_ref() {
                    "--timeout-ms" => {
                        let raw = iter
                            .next()
                            .ok_or(ParseError::MissingArgument("--timeout-ms <ms>"))?
                            .as_ref()
                            .to_owned();
                        timeout_ms =
                            raw.parse::<u64>()
                                .map_err(|_| ParseError::InvalidArgument {
                                    name: "--timeout-ms",
                                    value: raw.clone(),
                                })?;
                        if timeout_ms == 0 {
                            return Err(ParseError::InvalidArgument {
                                name: "--timeout-ms",
                                value: raw,
                            });
                        }
                    }
                    other => return Err(ParseError::UnexpectedArgument(other.to_owned())),
                }
            }
            Ok(ProbeAction::Connect {
                host,
                port,
                timeout_ms,
            })
        }
        other => Err(ParseError::UnknownCommand(format!("probe {other}"))),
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
        "-V" | "--version" | "version" => {
            reject_trailing(&mut iter)?;
            Ok(Command::Version)
        }
        "-h" | "--help" | "help" => {
            reject_trailing(&mut iter)?;
            Ok(Command::Help)
        }
        "probe" => Ok(Command::Probe(parse_probe(&mut iter)?)),
        other => Err(ParseError::UnknownCommand(other.to_owned())),
    }
}

/// Render CLI usage text.
pub fn usage(version: &str) -> String {
    format!(
        "cadre-helper {version}\n\n\
         Usage:\n  \
           cadre-helper --version | --help\n  \
           cadre-helper probe write <path>\n  \
           cadre-helper probe connect <host> <port> [--timeout-ms <ms>]"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_and_help_and_rejects_trailing_args() {
        assert_eq!(parse_args(["--version"]), Ok(Command::Version));
        assert_eq!(parse_args(["-V"]), Ok(Command::Version));
        assert_eq!(parse_args(["version"]), Ok(Command::Version));
        assert_eq!(parse_args(["--help"]), Ok(Command::Help));
        assert_eq!(parse_args(["-h"]), Ok(Command::Help));
        assert_eq!(parse_args(["help"]), Ok(Command::Help));

        assert_eq!(
            parse_args(["--version", "extra"]),
            Err(ParseError::UnexpectedArgument("extra".to_owned()))
        );
        assert_eq!(
            parse_args(["--help", "extra"]),
            Err(ParseError::UnexpectedArgument("extra".to_owned()))
        );
    }

    #[test]
    fn parses_probe_write_and_connect() {
        assert_eq!(
            parse_args(["probe", "write", "/tmp/a.txt"]),
            Ok(Command::Probe(ProbeAction::Write {
                path: "/tmp/a.txt".to_owned(),
            }))
        );
        assert_eq!(
            parse_args(["probe", "connect", "127.0.0.1", "8080"]),
            Ok(Command::Probe(ProbeAction::Connect {
                host: "127.0.0.1".to_owned(),
                port: 8080,
                timeout_ms: DEFAULT_PROBE_TIMEOUT_MS,
            }))
        );
        assert_eq!(
            parse_args([
                "probe",
                "connect",
                "127.0.0.1",
                "8080",
                "--timeout-ms",
                "500"
            ]),
            Ok(Command::Probe(ProbeAction::Connect {
                host: "127.0.0.1".to_owned(),
                port: 8080,
                timeout_ms: 500,
            }))
        );
    }

    #[test]
    fn rejects_invalid_probe_args_and_implements_error() {
        assert!(matches!(
            parse_args(["probe", "write", "/tmp/a", "stray"]),
            Err(ParseError::UnexpectedArgument(_))
        ));
        assert!(matches!(
            parse_args(["probe", "connect", "127.0.0.1", "0"]),
            Err(ParseError::InvalidArgument { name: "<port>", .. })
        ));
        assert!(matches!(
            parse_args(["probe", "connect", "127.0.0.1", "99999"]),
            Err(ParseError::InvalidArgument { name: "<port>", .. })
        ));
        assert!(matches!(
            parse_args(["probe", "connect", "127.0.0.1", "8080", "--timeout-ms", "0"]),
            Err(ParseError::InvalidArgument {
                name: "--timeout-ms",
                ..
            })
        ));
        let err: Box<dyn Error> = Box::new(ParseError::MissingCommand);
        assert!(err.to_string().contains("missing subcommand"));
    }
}
