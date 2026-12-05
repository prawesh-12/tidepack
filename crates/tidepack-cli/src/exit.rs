//! Exit codes and `error:` / `hint:` messages, decided in one place.

use std::fmt;

use tidepack_engine::EngineError;
use tidepack_restore::RestoreError;
use tidepack_store::{KeyError, StoreError};

pub const ERROR: u8 = 1;
pub const CONFLICT: u8 = 3;
pub const CORRUPT: u8 = 4;
pub const BUSY: u8 = 6;

/// An error the CLI raises itself, with what to do next.
#[derive(Debug)]
pub struct Hinted {
    message: String,
    hint: String,
    code: u8,
}

impl Hinted {
    pub fn error(message: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
        Self::with_code(ERROR, message, hint)
    }

    pub fn conflict(message: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
        Self::with_code(CONFLICT, message, hint)
    }

    pub fn corrupt(message: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
        Self::with_code(CORRUPT, message, hint)
    }

    fn with_code(code: u8, message: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
        anyhow::Error::new(Self {
            message: message.into(),
            hint: hint.into(),
            code,
        })
    }
}

impl fmt::Display for Hinted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Hinted {}

/// The store error inside a library error, if there is one.
fn engine_store(error: &EngineError) -> Option<&StoreError> {
    match error {
        EngineError::Store(store) => Some(store),
        _ => None,
    }
}

fn store_error<'a>(cause: &'a (dyn std::error::Error + 'static)) -> Option<&'a StoreError> {
    if let Some(error) = cause.downcast_ref::<StoreError>() {
        return Some(error);
    }
    if let Some(error) = cause.downcast_ref::<EngineError>() {
        return engine_store(error);
    }
    match cause.downcast_ref::<RestoreError>()? {
        RestoreError::Store(store) => Some(store),
        RestoreError::Engine(error) => engine_store(error),
        _ => None,
    }
}

pub fn exit_code(error: &anyhow::Error) -> u8 {
    for cause in error.chain() {
        if let Some(hinted) = cause.downcast_ref::<Hinted>() {
            return hinted.code;
        }
        match store_error(cause) {
            Some(StoreError::StoreBusy { .. }) => return BUSY,
            Some(StoreError::Corrupt { .. } | StoreError::Decode(_) | StoreError::Crypto(_)) => {
                return CORRUPT;
            }
            _ => {}
        }
    }
    ERROR
}

pub fn hint(error: &anyhow::Error) -> Option<String> {
    for cause in error.chain() {
        if let Some(hinted) = cause.downcast_ref::<Hinted>() {
            return Some(hinted.hint.clone());
        }
        if let Some(restore) = cause.downcast_ref::<RestoreError>()
            && let Some(hint) = restore.hint()
        {
            return Some(hint.to_owned());
        }
        let key = match store_error(cause) {
            Some(StoreError::StoreBusy { holder_pid }) => {
                let check =
                    holder_pid.map_or_else(String::new, |pid| format!(", or check `ps {pid}`"));
                return Some(format!(
                    "wait for it to finish{check}. The lock is released automatically when it exits."
                ));
            }
            Some(StoreError::Corrupt { .. } | StoreError::Decode(_) | StoreError::Crypto(_)) => {
                return Some(
                    "the store is damaged; run `tidepack verify` to see what, and keep a copy before repairing"
                        .to_owned(),
                );
            }
            Some(StoreError::NoStore(_)) => {
                return Some(
                    "this workspace's store isn't on this machine; pull it from a remote first"
                        .to_owned(),
                );
            }
            Some(StoreError::Key(key)) => Some(key),
            _ => cause.downcast_ref::<KeyError>(),
        };
        if let Some(KeyError::NoMatchingIdentity { .. }) = key {
            return Some(
                "this machine's key can't open the store. On a machine that can, run \
                 `tidepack key add <recipient>` with this machine's `tidepack key show`"
                    .to_owned(),
            );
        }
    }
    None
}

/// Print `error:` and `hint:` lines on stderr.
pub fn report(error: &anyhow::Error) {
    eprintln!("error: {error:#}");
    if let Some(hint) = hint(error) {
        eprintln!("hint: {hint}");
    }
}

#[cfg(test)]
mod tests {
    use tidepack_core::DecodeError;

    use super::*;

    #[test]
    fn exit_codes_table() {
        let corrupt = || StoreError::Corrupt {
            pack: None,
            id: None,
            reason: "bad bytes".to_owned(),
        };
        let rows: Vec<(&str, anyhow::Error, u8)> = vec![
            ("plain error", anyhow::anyhow!("something failed"), ERROR),
            (
                "hinted error",
                Hinted::error("no workspace", "run init"),
                ERROR,
            ),
            (
                "conflict",
                Hinted::conflict("ref moved", "try again"),
                CONFLICT,
            ),
            (
                "verify found damage",
                Hinted::corrupt("2 problems", "keep a copy"),
                CORRUPT,
            ),
            ("corrupt store", corrupt().into(), CORRUPT),
            (
                "corrupt during restore",
                RestoreError::Store(corrupt()).into(),
                CORRUPT,
            ),
            (
                "corrupt through the engine",
                RestoreError::Engine(EngineError::Store(corrupt())).into(),
                CORRUPT,
            ),
            (
                "undecodable object",
                StoreError::Decode(DecodeError::BadPerm(0o4755)).into(),
                CORRUPT,
            ),
            (
                "busy",
                StoreError::StoreBusy {
                    holder_pid: Some(41),
                }
                .into(),
                BUSY,
            ),
            (
                "busy under context",
                anyhow::Error::from(StoreError::StoreBusy { holder_pid: None })
                    .context("cannot snapshot"),
                BUSY,
            ),
            (
                "restore refused",
                RestoreError::OutOfScopeLosses {
                    paths: vec![b".env".to_vec()],
                }
                .into(),
                ERROR,
            ),
        ];
        for (name, error, code) in rows {
            assert_eq!(exit_code(&error), code, "{name}");
        }
    }
}
