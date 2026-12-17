//! Remote URLs and how to reach each kind: `file://` runs `serve` as a
//! child process, `ssh://` runs it on the other machine through `ssh`.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::process::Command;

use crate::client::{Peer, StreamRemote};
use crate::error::{Result, SyncError};
use crate::remote::Remote;

/// A parsed remote URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteUrl {
    /// A store root on this machine.
    File { root: PathBuf },
    /// A store root on another machine; `root: None` is that machine's
    /// default. A root starting `~/` is under the remote user's home.
    Ssh {
        user: Option<String>,
        host: String,
        port: Option<u16>,
        root: Option<String>,
    },
    /// An S3 bucket and prefix.
    S3 { bucket: String, prefix: String },
}

impl RemoteUrl {
    /// Parse `file:///abs/path`, `ssh://[user@]host[:port][/abs/path |
    /// /~/path]` or `s3://bucket/prefix`. scp-style `host:path` is refused:
    /// it reads the same as a relative path with a colon in it.
    pub fn parse(text: &str) -> Result<Self> {
        let bad = |why: &str| SyncError::BadUrl(format!("{text:?} is not a remote URL: {why}"));
        if text.chars().any(char::is_control) {
            return Err(bad("it contains control characters"));
        }
        if let Some(path) = text.strip_prefix("file://") {
            if !path.starts_with('/') {
                return Err(bad(
                    "a file:// URL needs an absolute path (file:///abs/path)",
                ));
            }
            let trimmed = path.trim_end_matches('/');
            return Ok(Self::File {
                root: PathBuf::from(if trimmed.is_empty() { "/" } else { trimmed }),
            });
        }
        if let Some(rest) = text.strip_prefix("ssh://") {
            // Older clients serialized an explicit home root as "host~".
            if !rest.contains('/')
                && let Some(authority) = rest.strip_suffix('~')
            {
                return parse_ssh(&format!("{authority}/~")).map_err(|why| bad(&why));
            }
            return parse_ssh(rest).map_err(|why| bad(&why));
        }
        if let Some(rest) = text.strip_prefix("s3://") {
            let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
            let valid = (3..=63).contains(&bucket.len())
                && bucket.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".-".contains(&byte)
                });
            if !valid {
                return Err(bad("an S3 bucket name is 3 to 63 of a-z 0-9 . -"));
            }
            return Ok(Self::S3 {
                bucket: bucket.to_owned(),
                prefix: prefix.trim_end_matches('/').to_owned(),
            });
        }
        if text.contains("://") {
            return Err(bad("use file://, ssh:// or s3://"));
        }
        if let Some((host, path)) = text.split_once(':') {
            return Err(SyncError::BadUrl(format!(
                "{text:?} looks like scp syntax, which is ambiguous; write it as ssh://{host}/{}",
                path.trim_start_matches('/')
            )));
        }
        Err(bad(
            "use file:///abs/path, ssh://host[/path] or s3://bucket/prefix",
        ))
    }

    /// The host or folder, for messages.
    pub fn display_host(&self) -> String {
        match self {
            Self::File { root } => root.display().to_string(),
            Self::Ssh { host, .. } => host.clone(),
            Self::S3 { bucket, .. } => bucket.clone(),
        }
    }
}

impl fmt::Display for RemoteUrl {
    /// The normal spelling: two URLs that reach the same place print the
    /// same.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File { root } => write!(f, "file://{}", root.display()),
            Self::Ssh {
                user,
                host,
                port,
                root,
            } => {
                f.write_str("ssh://")?;
                if let Some(user) = user {
                    write!(f, "{user}@")?;
                }
                if host.contains(':') {
                    write!(f, "[{host}]")?;
                } else {
                    f.write_str(host)?;
                }
                if let Some(port) = port.filter(|port| *port != 22) {
                    write!(f, ":{port}")?;
                }
                match root.as_deref() {
                    Some("~") => f.write_str("/~"),
                    Some(root) => match root.strip_prefix("~/") {
                        Some(rest) => write!(f, "/~/{rest}"),
                        None => f.write_str(root),
                    },
                    None => Ok(()),
                }
            }
            Self::S3 { bucket, prefix } if prefix.is_empty() => write!(f, "s3://{bucket}"),
            Self::S3 { bucket, prefix } => write!(f, "s3://{bucket}/{prefix}"),
        }
    }
}

fn parse_ssh(rest: &str) -> std::result::Result<RemoteUrl, String> {
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], Some(&rest[at..])),
        None => (rest, None),
    };
    let (user, host_port) = match authority.rsplit_once('@') {
        Some((user, host_port)) => (Some(user), host_port),
        None => (None, authority),
    };
    if let Some(user) = user {
        // A user name never starts with `-` (it would read as an option)
        // and has no shell or URL metacharacters.
        let valid = !user.is_empty()
            && !user.starts_with('-')
            && user
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
        if !valid {
            return Err("the user name may only use a-z A-Z 0-9 . _ -".to_owned());
        }
    }
    let (host, port) = if let Some(bracketed) = host_port.strip_prefix('[') {
        let (host, after) = bracketed
            .split_once(']')
            .ok_or("an IPv6 address needs its closing ]")?;
        let valid = !host.is_empty()
            && host
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b':' || byte == b'.');
        if !valid {
            return Err("that is not an IPv6 address".to_owned());
        }
        let port = match after {
            "" => None,
            port => Some(
                port.strip_prefix(':')
                    .ok_or("junk after the IPv6 address")?,
            ),
        };
        (host, port)
    } else {
        match host_port.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host_port, None),
        }
    };
    if !host_port.starts_with('[') {
        let valid = !host.is_empty()
            && !host.starts_with('-')
            && host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte));
        if !valid {
            return Err("the host may only use a-z A-Z 0-9 . - _".to_owned());
        }
    }
    let port = port
        .map(|port| {
            port.parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or("the port must be a number from 1 to 65535")
        })
        .transpose()?;
    let root = match path {
        None | Some("/") => None,
        Some(path) => {
            let root = match path.strip_prefix("/~/") {
                Some(rest) => format!("~/{rest}"),
                None if path == "/~" => "~".to_owned(),
                None => path.to_owned(),
            };
            Some(root.trim_end_matches('/').to_owned())
        }
    };
    Ok(RemoteUrl::Ssh {
        user: user.map(str::to_owned),
        host: host.to_owned(),
        port,
        root,
    })
}

/// Quote `text` for a POSIX shell: single quotes, with each `'` written
/// as `'\''`.
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The `sh` text that finds `tidepack` on a remote whose ssh `PATH` misses
/// it (ADR 0032). It holds no single quote, so it single-quotes as is.
pub const FIND_TIDEPACK: &str = concat!(
    r#"p=$(command -v tidepack) || for p in "$HOME/.cargo/bin/tidepack" "$HOME/.local/bin/tidepack" "#,
    r#"/home/linuxbrew/.linuxbrew/bin/tidepack /opt/homebrew/bin/tidepack /usr/local/bin/tidepack; "#,
    r#"do [ -x "$p" ] && break; p=; done; "#,
    r#"[ -n "$p" ] || { echo "tidepack: command not found" >&2; exit 127; }; exec "$p" "$@""#,
);

/// The start of the remote command, before its arguments: the configured
/// `remote_bin`, or the [`FIND_TIDEPACK`] lookup when none is set.
fn remote_run(remote_bin: Option<&str>) -> Result<String> {
    match remote_bin {
        Some(bin) => {
            check_remote_bin(bin)?;
            Ok(bin.to_string())
        }
        None => Ok(format!("sh -c '{FIND_TIDEPACK}' tidepack")),
    }
}

/// How to start `serve`.
#[derive(Debug, Clone, Default)]
pub struct ConnectOptions {
    /// `TIDEPACK_SSH_COMMAND`, if set: run through `sh -c '<value> "$@"'`.
    pub ssh_command: Option<String>,
    /// The tidepack binary on the remote; `None` finds it (ADR 0032).
    pub remote_bin: Option<String>,
    /// This tidepack binary, for `file://` (its `serve` runs as a child).
    pub local_bin: Option<PathBuf>,
    /// The repository keys, for `s3://`: with no server process to enforce
    /// the ref rules, the client-side remote opens sealed ref records with
    /// them. The bucket never sees them.
    pub crypto: Option<std::sync::Arc<tidepack_store::RepoCrypto>>,
}

/// The program and arguments that start `serve` for an `ssh://` URL.
pub fn ssh_argv(url: &RemoteUrl, options: &ConnectOptions) -> Result<Vec<OsString>> {
    let RemoteUrl::Ssh {
        user,
        host,
        port,
        root,
    } = url
    else {
        return Err(SyncError::BadUrl(format!("{url} is not an ssh:// URL")));
    };
    let mut remote_command = remote_run(options.remote_bin.as_deref())?;
    remote_command.push_str(" serve --stdio");
    if let Some(root) = root {
        remote_command.push_str(" --root ");
        remote_command.push_str(&shell_quote(root));
    }

    let mut ssh_args = ssh_base_args(user, host, *port, false);
    ssh_args.push("--".into());
    ssh_args.push(remote_command.into());
    Ok(wrap_ssh_command(options.ssh_command.as_deref(), ssh_args))
}

/// The program and arguments that run the fixed public-recipient lookup
/// (`<bin> key show --json`) on an `ssh://` host with no custom root.
/// This is the pairing purpose only; storage keeps using `ssh_argv`.
pub fn key_show_argv(
    url: &RemoteUrl,
    remote_bin: Option<&str>,
    ssh_command: Option<&str>,
) -> Result<Vec<OsString>> {
    key_show_argv_inner(url, remote_bin, ssh_command, false)
}

/// Like [`key_show_argv`], but the receiver is asked only for its
/// *existing* identity (`key show --existing-only`): revalidation
/// during prepare/apply must write nothing on the receiver, unlike
/// explicit enrollment pairing, which may initialize an identity.
pub fn key_show_argv_existing(
    url: &RemoteUrl,
    remote_bin: Option<&str>,
    ssh_command: Option<&str>,
) -> Result<Vec<OsString>> {
    key_show_argv_inner(url, remote_bin, ssh_command, true)
}

fn key_show_argv_inner(
    url: &RemoteUrl,
    remote_bin: Option<&str>,
    ssh_command: Option<&str>,
    existing_only: bool,
) -> Result<Vec<OsString>> {
    let RemoteUrl::Ssh {
        user,
        host,
        port,
        root,
    } = url
    else {
        return Err(SyncError::BadUrl(format!("{url} is not an ssh:// URL")));
    };
    if root.is_some() {
        return Err(SyncError::BadUrl(
            "recipient lookup needs the host's default store, not a custom root".to_string(),
        ));
    }
    let mut remote_command = remote_run(remote_bin)?;
    remote_command.push_str(if existing_only {
        " key show --existing-only --json"
    } else {
        " key show --json"
    });
    // Enrollment grants historical decryption access, so the lookup
    // connection must verify the host key strictly — unlike storage,
    // whose SSH configuration stays compatible with existing setups.
    let mut ssh_args = ssh_base_args(user, host, *port, true);
    ssh_args.push("--".into());
    ssh_args.push(remote_command.into());
    Ok(wrap_ssh_command(ssh_command, ssh_args))
}

/// Shared SSH options and target, before the `--` and remote command.
fn ssh_base_args(
    user: &Option<String>,
    host: &str,
    port: Option<u16>,
    strict_host_key_checking: bool,
) -> Vec<OsString> {
    let mut ssh_args: Vec<OsString> = vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ServerAliveInterval=15".into(),
    ];
    if strict_host_key_checking {
        ssh_args.push("-o".into());
        ssh_args.push("StrictHostKeyChecking=yes".into());
    }
    if let Some(port) = port {
        ssh_args.push("-p".into());
        ssh_args.push(port.to_string().into());
    }
    ssh_args.push(match user {
        Some(user) => format!("{user}@{host}").into(),
        None => host.into(),
    });
    ssh_args
}

fn wrap_ssh_command(ssh_command: Option<&str>, ssh_args: Vec<OsString>) -> Vec<OsString> {
    match ssh_command {
        Some(ssh_command) => {
            let mut argv: Vec<OsString> = vec![
                "sh".into(),
                "-c".into(),
                format!("{ssh_command} \"$@\"").into(),
                "sh".into(),
            ];
            argv.extend(ssh_args);
            argv
        }
        None => {
            let mut argv: Vec<OsString> = vec!["ssh".into()];
            argv.extend(ssh_args);
            argv
        }
    }
}

/// `remote_bin` comes from a config file and ends up in a remote shell
/// command, so it may only be a plain path: no spaces, quotes or other
/// shell syntax.
pub fn check_remote_bin(remote_bin: &str) -> Result<()> {
    let valid = !remote_bin.is_empty()
        && !remote_bin.starts_with('-')
        && remote_bin
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+~".contains(&byte));
    if valid {
        Ok(())
    } else {
        Err(SyncError::BadUrl(format!(
            "remote_bin {remote_bin:?} may only use a-z A-Z 0-9 / . _ - + ~"
        )))
    }
}

/// Connect to the remote at `url`, starting `serve` where it runs.
pub fn connect(url: &RemoteUrl, options: &ConnectOptions) -> Result<Arc<dyn Remote>> {
    match url {
        RemoteUrl::File { root } => {
            let program = options.local_bin.clone().ok_or_else(|| {
                SyncError::BadUrl("file:// needs the path of this tidepack binary".to_owned())
            })?;
            let mut command = Command::new(program);
            command.arg("serve").arg("--stdio").arg("--root").arg(root);
            Ok(Arc::new(StreamRemote::spawn(
                command,
                url.display_host(),
                Peer::Process,
            )?))
        }
        RemoteUrl::Ssh { .. } => {
            let argv = ssh_argv(url, options)?;
            let mut command = Command::new(&argv[0]);
            command.args(&argv[1..]);
            Ok(Arc::new(StreamRemote::spawn(
                command,
                url.display_host(),
                Peer::Ssh,
            )?))
        }
        RemoteUrl::S3 { .. } => Ok(Arc::new(crate::s3::S3Remote::from_url(
            url,
            options.crypto.clone(),
        )?)),
    }
}
