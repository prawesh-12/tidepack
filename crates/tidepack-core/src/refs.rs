use thiserror::Error;

/// Longest machine part of a side ref name.
const MAX_MACHINE_PART: usize = 32;

/// A ref name: lowercase, no `..`, no empty components, at most 100
/// characters. One `@` is allowed only in a side ref,
/// `<ref>@<machine>-<n>`, which keeps a line of snapshots that would
/// otherwise have been overwritten.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RefName(String);

impl RefName {
    pub fn parse(text: &str) -> Result<Self, RefNameError> {
        match text.split_once('@') {
            None => check_base(text)?,
            Some((base, suffix)) => {
                check_base(base)?;
                check_side_suffix(suffix)?;
            }
        }
        Ok(Self(text.to_owned()))
    }

    /// The side ref `<base>@<machine>-<n>` for this ref. `machine_name`
    /// is lowercased and reduced to `[a-z0-9-]`; `n` starts at 1.
    pub fn side(&self, machine_name: &str, n: u32) -> Self {
        let mut machine = String::new();
        for c in machine_name.chars().flat_map(char::to_lowercase) {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                machine.push(c);
            } else if !machine.is_empty() && !machine.ends_with('-') {
                machine.push('-');
            }
            if machine.len() >= MAX_MACHINE_PART {
                break;
            }
        }
        let machine = machine.trim_end_matches('-');
        let machine = if machine.is_empty() {
            "machine"
        } else {
            machine
        };
        Self(format!("{}@{machine}-{}", self.base(), n.max(1)))
    }

    /// The ref a side ref belongs to (the ref itself if it is not one).
    pub fn base(&self) -> &str {
        self.0.split_once('@').map_or(&self.0, |(base, _)| base)
    }

    pub fn is_side(&self) -> bool {
        self.0.contains('@')
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn check_base(text: &str) -> Result<(), RefNameError> {
    let valid_chars = text
        .bytes()
        .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'/' | b'-'));
    let first_ok = text
        .bytes()
        .next()
        .is_some_and(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9'));
    if !(1..=100).contains(&text.len()) {
        return Err(RefNameError::Length);
    }
    if !first_ok || !valid_chars {
        return Err(RefNameError::Character);
    }
    if text.contains("..") {
        return Err(RefNameError::DotDot);
    }
    if text.contains("//") {
        return Err(RefNameError::EmptyComponent);
    }
    if text.ends_with('/') {
        return Err(RefNameError::TrailingSlash);
    }
    if text.ends_with(".lock") {
        return Err(RefNameError::LockSuffix);
    }
    Ok(())
}

/// `<machine>-<n>`: `machine` is `[a-z0-9]` words joined by single `-`,
/// at most 32 characters; `n` is a number from 1 without leading zeros.
fn check_side_suffix(suffix: &str) -> Result<(), RefNameError> {
    let (machine, number) = suffix.rsplit_once('-').ok_or(RefNameError::SideRef)?;
    let machine_ok = (1..=MAX_MACHINE_PART).contains(&machine.len())
        && machine.split('-').all(|word| {
            !word.is_empty() && word.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9'))
        });
    let number_ok = (1..=10).contains(&number.len())
        && !number.starts_with('0')
        && number.bytes().all(|b| b.is_ascii_digit());
    if machine_ok && number_ok {
        Ok(())
    } else {
        Err(RefNameError::SideRef)
    }
}

impl std::fmt::Display for RefName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RefNameError {
    #[error("ref names are 1 to 100 characters")]
    Length,
    #[error(
        "ref names use lowercase letters, digits, '.', '_', '/', '-' and start with a letter or digit"
    )]
    Character,
    #[error("ref names may not contain '..'")]
    DotDot,
    #[error("ref names may not contain an empty component")]
    EmptyComponent,
    #[error("ref names may not end in '/'")]
    TrailingSlash,
    #[error("ref names may not end in '.lock'")]
    LockSuffix,
    #[error("'@' in a ref name only marks a side ref: <ref>@<machine>-<n>, such as main@laptop-1")]
    SideRef,
}

/// A snapshot the CLI should resolve against the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotSelector {
    /// `@` or `@-N`: the current checkout's ref.
    Current { first_parents: u32 },
    /// `<ref>` or `<ref>@-N`.
    Ref { name: RefName, first_parents: u32 },
    /// A hex id prefix of at least six characters.
    IdPrefix(String),
}

impl SnapshotSelector {
    pub fn parse(text: &str) -> Result<Self, SelectorError> {
        if matches!(text, "@") {
            return Ok(Self::Current { first_parents: 0 });
        }
        if let Some(rest) = text.strip_prefix("@-") {
            return Ok(Self::Current {
                first_parents: parse_depth(rest)?,
            });
        }

        if (6..=64).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(Self::IdPrefix(text.to_ascii_lowercase()));
        }

        if let Some((name, depth)) = text.rsplit_once("@-") {
            return Ok(Self::Ref {
                name: RefName::parse(name)?,
                first_parents: parse_depth(depth)?,
            });
        }

        Ok(Self::Ref {
            name: RefName::parse(text)?,
            first_parents: 0,
        })
    }
}

fn parse_depth(text: &str) -> Result<u32, SelectorError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(SelectorError::BadDepth);
    }
    text.parse().map_err(|_| SelectorError::BadDepth)
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SelectorError {
    #[error("invalid ref name: {0}")]
    Ref(#[from] RefNameError),
    #[error("a selector needs a non-negative number after '@-'")]
    BadDepth,
}
