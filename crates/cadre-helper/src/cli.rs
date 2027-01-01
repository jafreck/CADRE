//! Strict, zero-dependency CLI parser for `cadre-helper`.

use std::error::Error;
use std::fmt;

use crate::appcontainer::AppContainerArgs;
use crate::probe::{DEFAULT_PROBE_TIMEOUT_MS, ProbeAction};
use crate::relay::{RelayAction, is_valid_listener_name};

/// Parsed CLI command for `cadre-helper`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Print version metadata.
    Version,
    /// Print usage text.
    Help,
    /// Execute a confinement verification probe.
    Probe(ProbeAction),
    /// Execute a Unix loopback relay / listener handoff.
    Relay(RelayAction),
    /// Execute a Windows `AppContainer` confined process from pipe-framed config.
    AppContainer(AppContainerArgs),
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

fn parse_ports_csv(raw: &str) -> Result<Vec<u16>, ParseError> {
    if raw.is_empty() {
        return Err(ParseError::InvalidArgument {
            name: "--ports",
            value: raw.to_owned(),
        });
    }
    let mut ports = Vec::new();
    for item in raw.split(',') {
        let port: u16 = item.parse().map_err(|_| ParseError::InvalidArgument {
            name: "--ports",
            value: raw.to_owned(),
        })?;
        if port == 0 {
            return Err(ParseError::InvalidArgument {
                name: "--ports",
                value: raw.to_owned(),
            });
        }
        if !ports.contains(&port) {
            ports.push(port);
        }
    }
    Ok(ports)
}

fn parse_names_csv(raw: &str) -> Result<Vec<String>, ParseError> {
    if raw.is_empty() {
        return Err(ParseError::InvalidArgument {
            name: "--names",
            value: raw.to_owned(),
        });
    }
    let mut names = Vec::new();
    for item in raw.split(',') {
        if !is_valid_listener_name(item) || names.iter().any(|existing| existing == item) {
            return Err(ParseError::InvalidArgument {
                name: "--names",
                value: raw.to_owned(),
            });
        }
        names.push(item.to_owned());
    }
    Ok(names)
}

fn parse_relay<I, S>(iter: &mut I) -> Result<RelayAction, ParseError>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    let sub = iter.next().ok_or(ParseError::MissingArgument(
        "relay mode (`forward` or `listen`)",
    ))?;
    match sub.as_ref() {
        "forward" => {
            let mut socket_dir: Option<String> = None;
            let mut ports: Option<Vec<u16>> = None;
            let mut saw_sep = false;
            while let Some(arg) = iter.next() {
                match arg.as_ref() {
                    "--" => {
                        saw_sep = true;
                        break;
                    }
                    "--socket-dir" => {
                        let val = iter
                            .next()
                            .ok_or(ParseError::MissingArgument("--socket-dir <dir>"))?
                            .as_ref()
                            .to_owned();
                        if val.is_empty() {
                            return Err(ParseError::InvalidArgument {
                                name: "--socket-dir",
                                value: val,
                            });
                        }
                        socket_dir = Some(val);
                    }
                    "--ports" => {
                        let val = iter
                            .next()
                            .ok_or(ParseError::MissingArgument("--ports <p1,p2>"))?;
                        ports = Some(parse_ports_csv(val.as_ref())?);
                    }
                    other => return Err(ParseError::UnexpectedArgument(other.to_owned())),
                }
            }
            if !saw_sep {
                return Err(ParseError::MissingArgument("`-- <cmd> [args...]`"));
            }
            let command = iter
                .next()
                .ok_or(ParseError::MissingArgument("<cmd>"))?
                .as_ref()
                .to_owned();
            if command.is_empty() {
                return Err(ParseError::InvalidArgument {
                    name: "<cmd>",
                    value: command,
                });
            }
            let args: Vec<String> = iter.map(|s| s.as_ref().to_owned()).collect();
            Ok(RelayAction::Forward {
                socket_dir: socket_dir.ok_or(ParseError::MissingArgument("--socket-dir"))?,
                ports: ports.ok_or(ParseError::MissingArgument("--ports"))?,
                command,
                args,
            })
        }
        "listen" => {
            let mut names: Option<Vec<String>> = None;
            let mut saw_sep = false;
            while let Some(arg) = iter.next() {
                match arg.as_ref() {
                    "--" => {
                        saw_sep = true;
                        break;
                    }
                    "--names" => {
                        let val = iter
                            .next()
                            .ok_or(ParseError::MissingArgument("--names <n1,n2>"))?;
                        names = Some(parse_names_csv(val.as_ref())?);
                    }
                    other => return Err(ParseError::UnexpectedArgument(other.to_owned())),
                }
            }
            if !saw_sep {
                return Err(ParseError::MissingArgument("`-- <cmd> [args...]`"));
            }
            let command = iter
                .next()
                .ok_or(ParseError::MissingArgument("<cmd>"))?
                .as_ref()
                .to_owned();
            if command.is_empty() {
                return Err(ParseError::InvalidArgument {
                    name: "<cmd>",
                    value: command,
                });
            }
            let args: Vec<String> = iter.map(|s| s.as_ref().to_owned()).collect();
            Ok(RelayAction::Listen {
                names: names.ok_or(ParseError::MissingArgument("--names"))?,
                command,
                args,
            })
        }
        other => Err(ParseError::UnknownCommand(format!("relay {other}"))),
    }
}

fn parse_appcontainer<I, S>(iter: &mut I) -> Result<AppContainerArgs, ParseError>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    let mut config_handle = None;
    while let Some(arg) = iter.next() {
        match arg.as_ref() {
            "--config-handle" => {
                if config_handle.is_some() {
                    return Err(ParseError::UnexpectedArgument("--config-handle".to_owned()));
                }
                let raw = iter
                    .next()
                    .ok_or(ParseError::MissingArgument("--config-handle <handle>"))?
                    .as_ref()
                    .to_owned();
                let parsed = raw
                    .parse::<u64>()
                    .map_err(|_| ParseError::InvalidArgument {
                        name: "--config-handle",
                        value: raw.clone(),
                    })?;
                if parsed == 0 {
                    return Err(ParseError::InvalidArgument {
                        name: "--config-handle",
                        value: raw,
                    });
                }
                config_handle = Some(parsed);
            }
            other => return Err(ParseError::UnexpectedArgument(other.to_owned())),
        }
    }
    Ok(AppContainerArgs { config_handle })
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
        "relay" => Ok(Command::Relay(parse_relay(&mut iter)?)),
        "appcontainer" => Ok(Command::AppContainer(parse_appcontainer(&mut iter)?)),
        other => Err(ParseError::UnknownCommand(other.to_owned())),
    }
}

/// Render CLI usage text.
pub fn write_usage(w: &mut dyn std::io::Write, version: &str) {
    let _ = writeln!(
        w,
        "cadre-helper {version}\n\n\
         Usage:\n  \
           cadre-helper --version | --help\n  \
           cadre-helper probe write <path>\n  \
           cadre-helper probe connect <host> <port> [--timeout-ms <ms>]\n  \
           cadre-helper relay forward --socket-dir <dir> --ports <p1,p2> -- <cmd> [args...]\n  \
           cadre-helper relay listen --names <n1,n2> -- <cmd> [args...]\n  \
           cadre-helper appcontainer [--config-handle <handle>]"
    );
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

    #[test]
    fn parses_relay_forward_and_listen() {
        assert_eq!(
            parse_args([
                "relay",
                "forward",
                "--socket-dir",
                "/tmp/cf-1",
                "--ports",
                "4000,8080,4000",
                "--",
                "/usr/bin/env",
                "arg1"
            ]),
            Ok(Command::Relay(RelayAction::Forward {
                socket_dir: "/tmp/cf-1".to_owned(),
                ports: vec![4000, 8080],
                command: "/usr/bin/env".to_owned(),
                args: vec!["arg1".to_owned()],
            }))
        );
        assert_eq!(
            parse_args([
                "relay",
                "listen",
                "--names",
                "mcp,health",
                "--",
                "/bin/sh",
                "-c",
                "echo ok"
            ]),
            Ok(Command::Relay(RelayAction::Listen {
                names: vec!["mcp".to_owned(), "health".to_owned()],
                command: "/bin/sh".to_owned(),
                args: vec!["-c".to_owned(), "echo ok".to_owned()],
            }))
        );

        assert!(matches!(
            parse_args([
                "relay",
                "forward",
                "--socket-dir",
                "/tmp/a",
                "--ports",
                "0",
                "--",
                "sh"
            ]),
            Err(ParseError::InvalidArgument {
                name: "--ports",
                ..
            })
        ));
        assert!(matches!(
            parse_args(["relay", "listen", "--names", "dup,dup", "--", "sh"]),
            Err(ParseError::InvalidArgument {
                name: "--names",
                ..
            })
        ));
        assert!(matches!(
            parse_args(["relay", "listen", "--names", "mcp"]),
            Err(ParseError::MissingArgument(_))
        ));
    }

    #[test]
    fn parses_appcontainer_flags_and_rejects_invalid_args() {
        assert_eq!(
            parse_args(["appcontainer"]),
            Ok(Command::AppContainer(AppContainerArgs {
                config_handle: None,
            }))
        );
        assert_eq!(
            parse_args(["appcontainer", "--config-handle", "1234"]),
            Ok(Command::AppContainer(AppContainerArgs {
                config_handle: Some(1234),
            }))
        );
        assert!(matches!(
            parse_args(["appcontainer", "--config-handle", "0"]),
            Err(ParseError::InvalidArgument {
                name: "--config-handle",
                ..
            })
        ));
        assert!(matches!(
            parse_args(["appcontainer", "stray"]),
            Err(ParseError::UnexpectedArgument(_))
        ));
    }
}
