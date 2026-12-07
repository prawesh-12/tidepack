#![expect(
    clippy::unwrap_used,
    reason = "test fixtures may panic when setup fails"
)]
#![expect(
    clippy::duplicate_mod,
    reason = "the remote-facing tests are compiled once per transport on purpose"
)]

//! Sync between stores through a remote: the remote side's own rules,
//! push and pull, and what the remote may and may not learn. Every test
//! that talks to a remote runs twice: in process, and over the wire to
//! `serve`, so the wire path is held to the same contract.

mod gc;
mod in_process;
mod messages;
mod over_s3;
mod over_wire;
mod planning;
mod s3;
mod support;
mod wire;
