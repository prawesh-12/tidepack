#![forbid(unsafe_code)]

//! Shared types for Tidepack: object ids and encodings (later layers) and the
//! filesystem locations every command resolves through [`Paths`].

pub mod paths;

pub use paths::Paths;
