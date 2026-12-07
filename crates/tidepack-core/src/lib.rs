#![forbid(unsafe_code)]

//! Shared types for Tidepack: object ids, the canonical byte encoding of
//! chunks, trees and snapshots, ref names, snapshot selectors, and the
//! filesystem locations every command resolves through [`Paths`].

pub mod encode;
pub mod ids;
pub mod paths;
pub mod refs;
pub mod snapshot;
pub mod tree;

pub use encode::{Decode, DecodeError, Encode, ObjectKind};
pub use ids::{IdKey, IdVersion, ObjectId, ObjectIdError};
pub use paths::Paths;
pub use refs::{RefName, RefNameError, SelectorError, SnapshotSelector};
pub use snapshot::{CaptureMethod, Snapshot};
pub use tree::{Entry, Tree, TreeBuilder};
