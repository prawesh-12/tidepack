#![forbid(unsafe_code)]

//! Sync between stores. Every remote is untrusted storage: it holds
//! encrypted packs and sealed ref records, and the client does all the
//! work that needs a key (which objects a remote has, which it lacks,
//! whether a ref it shows is genuine). See `docs/formats/wire-protocol.md`.

mod aws_setup;
pub mod client;
pub mod error;
pub mod frame;
pub mod gc;
pub mod index;
pub mod local;
pub mod owner;
pub mod plan;
pub mod proto;
pub mod pull;
pub mod push;
pub mod remote;
pub mod s3;
pub mod serve;
pub mod url;
pub mod walk;

use tidepack_core::RefName;

pub use client::{Peer, StreamRemote};
pub use error::{Result, SyncError};
pub use gc::{RemoteGcReport, delete_remote_repo, gc_remote};
pub use index::{
    RefreshReport, canonical_remote, check_remote_absent, check_remote_ref, read_remote_ref,
    refresh_index,
};
pub use local::LocalRemote;
pub use owner::{ListedRef, OwnerReport, change_owner, list_remote_refs};
pub use pull::{PullOutcome, PullReport, pull};
pub use push::{
    PushFailure, PushOptions, PushReport, RemoteExpect, check_remote_expect, push, push_classified,
};
pub use remote::{PROTOCOL, PackPage, Remote, RemoteInfo};
pub use s3::S3Remote;
pub use serve::{ServeError, ServeOptions, serve};
pub use url::{ConnectOptions, RemoteUrl, connect, key_show_argv, key_show_argv_existing};
pub use walk::is_ancestor;

/// Which ref to sync with which remote, and who is asking.
#[derive(Debug, Clone, Copy)]
pub struct SyncTarget<'a> {
    /// This machine's name for the remote (its key in `remote_refs`).
    pub remote_name: &'a str,
    pub ref_name: &'a RefName,
    /// This machine's random id.
    pub machine_id: &'a str,
    /// This machine's display name; used for side ref names.
    pub machine_name: &'a str,
}
