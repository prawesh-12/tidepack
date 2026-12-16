//! `tidepack key show|add|list|remove`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, Read, Write};
use std::path::Path;

use anyhow::{Context as _, Result};
use secrecy::{ExposeSecret, ExposeSecretMut, SecretBox, SecretString};
use serde_json::json;
use tidepack_store::{RecoveryKey, check_user_passphrase, generate_passphrase};

use crate::cli::{KeyAddArgs, KeyCommand};
use crate::context::Context;
use crate::exit::Hinted;

pub fn run(context: &Context, command: KeyCommand) -> Result<()> {
    match command {
        KeyCommand::Show { existing_only } => show(context, existing_only),
        KeyCommand::Add(args) => add(context, args),
        KeyCommand::List => list(context),
        KeyCommand::Remove { key_id } => remove(context, &key_id),
    }
}

/// An age recipient from the command line. Secret keys are refused
/// without being echoed.
pub fn parse_recipient(text: &str) -> Result<Box<dyn age::Recipient + Send>> {
    if text
        .trim()
        .to_ascii_uppercase()
        .starts_with("AGE-SECRET-KEY")
    {
        return Err(Hinted::error(
            "that argument is a secret key, not a recipient",
            "never pass secrets as arguments; give the public key (age1…) from `tidepack key show`",
        ));
    }
    if let Ok(recipient) = text.parse::<age::pq::Recipient>() {
        return Ok(Box::new(recipient));
    }
    Err(Hinted::error(
        "that argument is not a post-quantum age recipient",
        "give a public key starting with age1pq1…, such as another machine's `tidepack key show`; \
         classic X25519 recipients aren't accepted for new keys",
    ))
}

fn show(context: &Context, existing_only: bool) -> Result<()> {
    let recipient = if existing_only {
        context.existing_identity()?.to_public().to_string()
    } else {
        context.identity()?.to_public().to_string()
    };
    context.out.line(&recipient);
    context.out.json(&json!({ "recipient": recipient }));
    Ok(())
}

fn add(context: &Context, args: KeyAddArgs) -> Result<()> {
    let opened = context.open()?;
    let identities = context.unlock_identities()?;
    let store = opened.engine.store();
    let out = &context.out;

    if let Some(text) = &args.recipient {
        let recipient = parse_recipient(text)?;
        let path = store.add_key(&identities, recipient.as_ref())?;
        let id = key_id(&path);
        out.line(format!("added key {id}"));
        out.json(&json!({ "key_id": id }));
    } else if args.recovery {
        let recovery = RecoveryKey::generate()?;
        let path = store.add_key(&identities, &recovery.recipient())?;
        let id = key_id(&path);
        out.line(format!(
            "added recovery key {id}. It is shown only now; keep it somewhere safe:"
        ));
        show_generated(context, &id, "recovery_key", recovery.phrase())?;
    } else {
        let (passphrase, generated) = if args.passphrase_stdin {
            (read_passphrase()?, false)
        } else {
            (generate_passphrase()?, true)
        };
        let recipient = age::scrypt::Recipient::new(passphrase.clone());
        let path = store.add_key(&identities, &recipient)?;
        let id = key_id(&path);
        if generated {
            out.line(format!("added passphrase key {id}. It is shown only now:"));
            show_generated(context, &id, "passphrase", passphrase.expose_secret())?;
        } else {
            out.line(format!("added passphrase key {id}"));
            out.json(&json!({ "key_id": id }));
        }
    }
    Ok(())
}

// Borrow the secret directly for the requested output format.
fn show_generated(context: &Context, id: &str, field: &str, phrase: &str) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    if context.out.json {
        serde_json::to_writer(
            &mut stdout,
            &BTreeMap::from([("key_id", id), (field, phrase)]),
        )?;
        writeln!(stdout)?;
    } else if !context.out.quiet {
        writeln!(stdout, "  {phrase}")?;
    }
    Ok(())
}

/// One line from stdin, never from argv or the environment.
fn read_passphrase() -> Result<SecretString> {
    let mut line = SecretBox::<String>::default();
    std::io::stdin()
        .lock()
        .read_line(line.expose_secret_mut())
        .context("cannot read the passphrase from stdin")?;
    let passphrase = line.expose_secret().trim_end_matches(['\n', '\r']);
    check_user_passphrase(passphrase)?;
    Ok(SecretString::from(passphrase))
}

pub(crate) fn key_id(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The recipient types in an age file's header, from its `-> ` lines.
pub(crate) fn recipient_types(path: &Path) -> Result<Vec<String>> {
    let mut header = Vec::new();
    fs::File::open(path)?
        .take(64 * 1024)
        .read_to_end(&mut header)?;
    let mut types = Vec::new();
    for line in header.split(|byte| *byte == b'\n') {
        if line.starts_with(b"---") {
            break;
        }
        if let Some(stanza) = line.strip_prefix(b"-> ") {
            let tag = stanza
                .split(|byte| *byte == b' ')
                .next()
                .unwrap_or_default();
            // age adds a random "grease" stanza to every header; it's no key.
            if tag.ends_with(b"-grease") {
                continue;
            }
            types.push(
                match tag {
                    b"X25519" => "x25519",
                    b"mlkem768x25519" => "post_quantum",
                    b"scrypt" => "passphrase",
                    _ => "plugin",
                }
                .to_owned(),
            );
        }
    }
    Ok(types)
}

pub(crate) fn key_files(dir: &Path) -> Result<Vec<(String, std::path::PathBuf)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == "age") {
            files.push((key_id(&path), path));
        }
    }
    files.sort();
    Ok(files)
}

fn list(context: &Context) -> Result<()> {
    let opened = context.open()?;
    let mut keys = Vec::new();
    for (id, path) in key_files(&opened.engine.store().dirs().keys())? {
        let types = recipient_types(&path)?;
        context.out.line(format!("{id}  {}", types.join(", ")));
        keys.push(json!({ "id": id, "types": types }));
    }
    context.out.json(&json!({ "keys": keys }));
    Ok(())
}

fn remove(context: &Context, id: &str) -> Result<()> {
    let opened = context.open()?;
    let dirs = opened.engine.store().dirs();
    let _lock =
        tidepack_store::StoreLock::acquire(&dirs.lock_file(), tidepack_store::lock::LOCK_TIMEOUT)?;
    let dir = dirs.keys();
    let files = key_files(&dir)?;
    let Some((_, path)) = files.iter().find(|(found, _)| found == id) else {
        return Err(Hinted::error(
            format!("no key {id}"),
            "list key ids with `tidepack key list`",
        ));
    };
    if files.len() == 1 {
        return Err(Hinted::error(
            "that is the only key; removing it would lock everyone out",
            "add another key first with `tidepack key add`",
        ));
    }
    fs::remove_file(path)?;
    fs::File::open(&dir)?.sync_all()?;
    context.out.warn(
        "this does not revoke access for anyone who already opened the store; use `tidepack rekey` for that",
    );
    context.out.line(format!("removed key {id}"));
    context.out.json(&json!({ "removed": id }));
    Ok(())
}
