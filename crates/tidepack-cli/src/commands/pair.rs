//! `tidepack pair NAME --ssh HOST`: fetch the host's public recipient
//! over the SSH connection the user already trusts, confirm it, enroll
//! it as a reader, and record the binding locally. Storage is never
//! contacted; the KEY file reaches the remote on the next push.

use std::ffi::OsString;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use serde::Deserialize;
use serde_json::json;
use tidepack_store::Store;
use tidepack_transport::{RemoteUrl, key_show_argv};

use crate::cli::PairArgs;
use crate::config::{self, CONFIG_FILE};
use crate::confirm::{self, NoTerminal};
use crate::context::Context;
use crate::exit::Hinted;
use crate::state::{self, PairingFile};

use super::key::{key_files, key_id, parse_recipient};
use super::sync::check_remote_name;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);
const LOOKUP_MAX_BYTES: usize = 16 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyShowReply {
    recipient: String,
}

pub fn run(context: &Context, args: PairArgs) -> Result<()> {
    check_remote_name(&args.name)?;
    let url = parse_ssh_host(&args.ssh)?;
    let canonical_url = url.to_string();
    let workspace = config::discover(&context.start_dir()?)?;
    let workspace_name = workspace.name();

    if let Some(section) = workspace.config.remotes.get(&args.name) {
        let existing = RemoteUrl::parse(&section.url).map_err(|error| {
            Hinted::error(
                format!("remote {}: {error}", args.name),
                format!("fix its url in {CONFIG_FILE}, or remove and add it again"),
            )
        })?;
        if existing != url {
            return Err(Hinted::conflict(
                format!(
                    "'{}' already points at {existing} in this workspace",
                    args.name
                ),
                format!(
                    "remove it first with `tidepack remote remove {}`",
                    args.name
                ),
            ));
        }
    }

    let opened = context.open()?;
    let store = opened.engine.store();
    let repo_id = store.repo_id();
    let machine_id = opened.engine.machine().id.clone();
    let record = state::read_pairing(&context.paths, &repo_id, &machine_id, &args.name)?;
    if let Some(record) = &record
        && (record.name != args.name || record.url != canonical_url)
    {
        return Err(Hinted::conflict(
            format!("'{}' is already paired with {}", args.name, record.url),
            "pair under a different name, or check the binding before changing it",
        ));
    }

    eprintln!(
        "pairing '{}' with ssh {}: this runs `tidepack key show --json` there,",
        args.name, args.ssh
    );
    eprintln!(
        "which creates {}'s machine identity if it has none yet",
        args.ssh
    );
    let ssh_command = std::env::var("TIDEPACK_SSH_COMMAND")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let argv = key_show_argv(&url, args.remote_bin.as_deref(), ssh_command.as_deref())
        .map_err(|error| Hinted::error(error.to_string(), "check --ssh and --remote-bin"))?;
    let fetched = lookup_recipient(&argv, &args.ssh)?;

    if let Some(record) = &record
        && record.recipient != fetched
    {
        return Err(Hinted::conflict(
            format!(
                "'{}' is already paired with a different key ({})",
                args.name,
                short_recipient(&record.recipient)
            ),
            "the host's key changed; check the host before pairing again under a new name",
        ));
    }

    let keys_now = current_key_ids(store)?;
    let out = &context.out;

    // Already paired and everything present: verify only, no new wrap.
    if let Some(record) = &record
        && record.stage == "complete"
        && keys_now.iter().any(|id| id == &record.key_id)
        && workspace.config.remotes.contains_key(&args.name)
    {
        out.line(format!(
            "already paired '{}': key {} for {canonical_url}",
            args.name, record.key_id
        ));
        out.line(format!("next: tidepack ready {}", args.name));
        out.json(&json!({
            "schema_version": 1,
            "name": args.name,
            "url": canonical_url,
            "key_id": record.key_id,
            "state": "unchanged",
            "next_action": "ready",
        }));
        return Ok(());
    }

    // Finish-the-config repair was already consented to when the key
    // was enrolled; every other path needs consent for this recipient.
    let repairing = record.as_ref().is_some_and(|record| {
        record.stage == "key_added" && keys_now.iter().any(|id| id == &record.key_id)
    });
    if let Some(expected_text) = &args.expect_recipient {
        // Validate (and refuse secret-shaped input), then compare the
        // full strings exactly as supplied: `key show` prints the
        // canonical form, and prefixes never compare equal.
        let _expected = parse_recipient(expected_text)?;
        if expected_text.trim() != fetched {
            return Err(Hinted::error(
                format!(
                    "the key from {} ({}) is not the expected recipient; nothing was enrolled",
                    args.ssh,
                    short_recipient(&fetched)
                ),
                format!(
                    "get the key with `tidepack key show` on {} and pass that exact value",
                    args.ssh
                ),
            ));
        }
    } else if !repairing {
        let shown = if args.show_full_recipient {
            fetched.clone()
        } else {
            short_recipient(&fetched)
        };
        let prompt = format!(
            "{name} (ssh {ssh}) offers this public key:\n    {shown} ({count} characters; for recognition only, not a security check)\n\
             Adding it lets {name} decrypt every snapshot of '{workspace}' already sent or sent later,\n\
             including past session transcripts. Removing it later does not take that access back.\n\
             Add {name} as a reader of '{workspace}'? [y/N] ",
            name = args.name,
            ssh = args.ssh,
            count = comma_count(fetched.chars().count()),
            workspace = workspace_name,
        );
        match confirm::confirm(&prompt) {
            Ok(true) => {}
            Ok(false) => {
                return Err(Hinted::error(
                    "pairing declined; no key was added and no remote was configured",
                    format!("run `tidepack pair {}` again when ready", args.name),
                ));
            }
            Err(error) if error.downcast_ref::<NoTerminal>().is_some() => {
                return Err(Hinted::usage(
                    "no terminal available to confirm pairing",
                    format!(
                        "rerun in a terminal, or pass --expect-recipient with the key from `tidepack key show` on {}",
                        args.ssh
                    ),
                ));
            }
            Err(error) => return Err(error),
        }
    }

    // Enrollment, in resumable stages recorded before each part that
    // cannot be undone by retrying.
    let identities = context.unlock_identities()?;
    let record_path = state::pairing_path(context.paths.state_dir(), &repo_id, &args.name);
    let mut file = PairingFile::new(
        &repo_id,
        &machine_id,
        &args.name,
        &canonical_url,
        &fetched,
        "intent",
        "",
        0,
        keys_now.clone(),
    );
    let mut enrolled_now = false;
    let key_id = match &record {
        Some(record)
            if record.stage == "key_added" && keys_now.iter().any(|id| id == &record.key_id) =>
        {
            file.keys_before = record.keys_before.clone();
            record.key_id.clone()
        }
        Some(record) if record.stage == "intent" => {
            file.keys_before = record.keys_before.clone();
            let fresh: Vec<String> = keys_now
                .iter()
                .filter(|id| !record.keys_before.contains(*id))
                .cloned()
                .collect();
            match fresh.as_slice() {
                [] => {
                    let id = enroll_key(store, &identities, &fetched)?;
                    enrolled_now = true;
                    id
                }
                [adopted] => adopted.clone(),
                _ => {
                    return Err(Hinted::error(
                        "pairing was interrupted and several keys appeared since; nothing more was enrolled",
                        "review `tidepack key list`, remove any key you do not recognise, then pair again",
                    ));
                }
            }
        }
        _ => {
            save_stage(&mut file, &record_path, "intent", "")?;
            let id = enroll_key(store, &identities, &fetched)?;
            enrolled_now = true;
            id
        }
    };
    save_stage(&mut file, &record_path, "key_added", &key_id)?;

    // Re-read the config before replacing anything in it.
    let fresh = config::discover(&context.start_dir()?)?;
    match fresh.config.remotes.get(&args.name) {
        Some(section) => {
            let existing = RemoteUrl::parse(&section.url).map_err(|error| {
                Hinted::error(
                    format!("remote {}: {error}", args.name),
                    format!("fix its url in {CONFIG_FILE}, or remove and add it again"),
                )
            })?;
            if existing != url {
                return Err(Hinted::conflict(
                    format!(
                        "'{}' already points at {existing} in this workspace",
                        args.name
                    ),
                    "the key is enrolled; remove the conflicting remote, then pair again to finish",
                ));
            }
        }
        None => {
            config::add_remote(
                &fresh.root.join(CONFIG_FILE),
                &args.name,
                &canonical_url,
                None,
            )?;
        }
    }
    save_stage(&mut file, &record_path, "complete", &key_id)?;

    if enrolled_now {
        out.line(format!(
            "paired '{}': added key {key_id} and remote {canonical_url}",
            args.name
        ));
    } else {
        out.line(format!(
            "paired '{}': finished setup with key {key_id} and remote {canonical_url}",
            args.name
        ));
    }
    out.line(format!("next: tidepack ready {}", args.name));
    out.json(&json!({
        "schema_version": 1,
        "name": args.name,
        "url": canonical_url,
        "key_id": key_id,
        "state": "paired",
        "next_action": "ready",
    }));
    Ok(())
}

fn parse_ssh_host(text: &str) -> Result<RemoteUrl> {
    let url = RemoteUrl::parse(&format!("ssh://{text}")).map_err(|error| {
        Hinted::error(
            format!("'{text}' is not a valid ssh host: {error}"),
            "give [user@]host[:port]",
        )
    })?;
    match url {
        RemoteUrl::Ssh { root: None, .. } => Ok(url),
        RemoteUrl::Ssh { .. } => Err(Hinted::error(
            "custom ssh store roots are not supported for pairing",
            "use `tidepack remote add` with the full URL and `tidepack key add` for custom roots",
        )),
        _ => Err(Hinted::error(
            format!("'{text}' is not a valid ssh host"),
            "give [user@]host[:port]",
        )),
    }
}

fn current_key_ids(store: &Store) -> Result<Vec<String>> {
    Ok(key_files(&store.dirs().keys())?
        .into_iter()
        .map(|(id, _)| id)
        .collect())
}

fn enroll_key(
    store: &Store,
    identities: &[Box<dyn age::Identity>],
    fetched: &str,
) -> Result<String> {
    let recipient = parse_recipient(fetched)?;
    let path = store.add_key(identities, recipient.as_ref())?;
    Ok(key_id(&path))
}

fn save_stage(
    file: &mut PairingFile,
    path: &std::path::Path,
    stage: &str,
    key_id: &str,
) -> Result<()> {
    file.stage = stage.to_string();
    file.key_id = key_id.to_string();
    file.verified_at_ms = tidepack_store::store::now_ms();
    state::write_pairing_durable(path, file)
}

/// Run the fixed lookup command with a 30-second bound and a 16 KiB
/// stdout cap. Stderr is discarded unseen; nothing the host prints
/// beyond one JSON object is ever echoed.
fn lookup_recipient(argv: &[OsString], host: &str) -> Result<String> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().map_err(|error| {
        Hinted::error(
            format!("could not run ssh to look up {host}'s public key: {error}"),
            "check ssh is installed and the host is reachable, or enroll manually with `tidepack key add`",
        )
    })?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Hinted::error(
            format!("could not read {host}'s public key reply; nothing was enrolled"),
            "enroll manually with `tidepack key add` using `tidepack key show` on the host",
        ));
    };
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    bytes.extend_from_slice(&chunk[..count]);
                    if bytes.len() > LOOKUP_MAX_BYTES {
                        break;
                    }
                }
            }
        }
        bytes
    });
    let deadline = Instant::now() + LOOKUP_TIMEOUT;
    let status = loop {
        match child.try_wait().context("waiting for the ssh lookup")? {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err(Hinted::error(
                        format!("looking up {host}'s public key timed out; nothing was enrolled"),
                        "check the host is reachable, or enroll manually with `tidepack key add`",
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let bytes = reader.join().unwrap_or_default();
    if !status.success() {
        return Err(Hinted::error(
            format!("ssh to {host} failed before giving a public key; nothing was enrolled"),
            "check you can ssh to the host, or enroll manually with `tidepack key add`",
        ));
    }
    if bytes.len() > LOOKUP_MAX_BYTES {
        return Err(Hinted::error(
            format!("{host}'s reply is too large to be a public key; nothing was enrolled"),
            "enroll manually with `tidepack key add` using `tidepack key show` on the host",
        ));
    }
    parse_key_show_reply(&bytes, host)
}

fn parse_key_show_reply(bytes: &[u8], host: &str) -> Result<String> {
    let invalid = || {
        Hinted::error(
            format!("{host} did not answer with a valid public key; nothing was enrolled"),
            "check tidepack is installed there, or enroll manually with `tidepack key add`",
        )
    };
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let reply = serde::Deserialize::deserialize(&mut de).map_err(|_| invalid())?;
    let reply: KeyShowReply = reply;
    de.end().map_err(|_| invalid())?;
    let _recipient = parse_recipient(&reply.recipient)?;
    Ok(reply.recipient)
}

/// Recognisable short form for prompts: first and last twelve
/// characters. Display only — never a comparison.
fn short_recipient(recipient: &str) -> String {
    let chars: Vec<char> = recipient.chars().collect();
    if chars.len() <= 24 {
        return recipient.to_string();
    }
    let head: String = chars[..12].iter().collect();
    let tail: String = chars[chars.len() - 12..].iter().collect();
    format!("{head}…{tail}")
}

fn comma_count(count: usize) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_recipient_table() {
        let long = format!("age1pq1{}", "q".repeat(1959 - 7));
        let shown = short_recipient(&long);
        assert_eq!(shown.chars().count(), 25);
        assert!(shown.starts_with("age1pq1qqqqq"), "{shown}");
        assert!(shown.ends_with("qqqqqqqqqqqq"), "{shown}");
        assert_eq!(comma_count(1959), "1,959");
        assert_eq!(comma_count(42), "42");
        assert_eq!(short_recipient("age1pq1short"), "age1pq1short");
    }
}
