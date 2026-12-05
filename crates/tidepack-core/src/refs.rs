use thiserror::Error;

/// A user-chosen ref name: lowercase, no `@`, no `..`, no empty components.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RefName(String);

impl RefName {
    pub fn parse(text: &str) -> Result<Self, RefNameError> {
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
        Ok(Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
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
