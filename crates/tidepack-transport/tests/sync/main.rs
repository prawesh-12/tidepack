#![expect(
    clippy::unwrap_used,
    reason = "test fixtures may panic when setup fails"
)]

//! Sync between stores through a remote: the remote side's own rules,
//! push and pull, and what the remote may and may not learn.

mod pull;
mod push;
mod remote_side;
mod support;
