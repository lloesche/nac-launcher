//! Command-line argument parsing for `nac-launcher-install`.

use std::path::PathBuf;

use nac_ssh::{Address, DEFAULT_PORT, HOTSPOT};

/// Usage text printed for `--help`.
pub const USAGE: &str = "\
Installs, updates, checks, or removes the launcher on a NAC head unit over SSH.

Usage: nac-launcher-install [options] <command>

Commands:
  install <binary>   install or update the launcher on the unit
  uninstall          remove the launcher and restore the original browser
  status             show what is installed and whether it runs

Options:
  --host <address>   the unit: 172.31.254.1 on its own hotspot (default), 192.168.4.2
                     on an open-my-nac board's network
  --port <number>    its SSH port (default 22)
  --help, --version";

/// Parsed command-line action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Install(PathBuf),
    Uninstall,
    Status,
    Help,
    Version,
}

/// Parsed command-line options and action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Args {
    pub address: Address,
    pub action: Action,
}

/// Parses command-line arguments (excluding argv[0]).
pub fn parse<I, S>(args: I) -> Result<Args, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut host = HOTSPOT.to_owned();
    let mut port = DEFAULT_PORT;
    let mut positional: Vec<String> = Vec::new();
    let mut iter = args.into_iter().map(Into::into);

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                let address = Address::new(host, port)?;
                return Ok(Args { address, action: Action::Help });
            }
            "--version" | "-V" => {
                let address = Address::new(host, port)?;
                return Ok(Args { address, action: Action::Version });
            }
            "--host" => {
                let value = iter.next().ok_or_else(|| "--host requires an address".to_owned())?;
                nac_ssh::check_host(&value)?;
                host = value;
            }
            "--port" => {
                let value =
                    iter.next().ok_or_else(|| "--port requires a port number".to_owned())?;
                let parsed: u16 =
                    value.parse().map_err(|_| format!("invalid --port value: {value}"))?;
                if parsed == 0 {
                    return Err("port must be between 1 and 65535".to_owned());
                }
                port = parsed;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option: {other}\n\n{USAGE}"));
            }
            _ => positional.push(arg),
        }
    }

    let action = match positional.as_slice() {
        [cmd, path] if cmd == "install" => Action::Install(PathBuf::from(path)),
        [cmd] if cmd == "install" => {
            return Err(format!("install requires a path to the launcher binary\n\n{USAGE}"));
        }
        [cmd] if cmd == "uninstall" => Action::Uninstall,
        [cmd] if cmd == "status" => Action::Status,
        [] => return Err(format!("missing command\n\n{USAGE}")),
        _ => return Err(format!("unexpected arguments: {}\n\n{USAGE}", positional.join(" "))),
    };

    Ok(Args { address: Address::new(host, port)?, action })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_hotspot_and_port_22() {
        let parsed = parse(["status"]).unwrap();
        assert_eq!(parsed.address, Address { host: HOTSPOT.to_owned(), port: 22 });
        assert_eq!(parsed.action, Action::Status);
    }

    #[test]
    fn parses_host_port_and_install_binary() {
        let parsed =
            parse(["--host", "127.0.0.1", "--port", "2222", "install", "wb_stub"]).unwrap();
        assert_eq!(parsed.address, Address { host: "127.0.0.1".to_owned(), port: 2222 });
        assert_eq!(parsed.action, Action::Install(PathBuf::from("wb_stub")));
    }

    #[test]
    fn accepts_options_after_command() {
        let parsed = parse(["uninstall", "--host", "192.168.4.2", "--port", "2200"]).unwrap();
        assert_eq!(parsed.address, Address { host: "192.168.4.2".to_owned(), port: 2200 });
        assert_eq!(parsed.action, Action::Uninstall);
    }

    #[test]
    fn rejects_invalid_port_and_missing_binary() {
        assert!(parse(["--port", "0", "status"]).is_err());
        assert!(parse(["--port", "abc", "status"]).is_err());
        assert!(parse(["install"]).is_err());
        assert!(parse(["unknown"]).is_err());
    }
}
