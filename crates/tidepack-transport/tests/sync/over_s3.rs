//! The remote-facing tests over S3: `S3Remote` over an in-memory object
//! store with conditional writes. The folder-tampering tests in `push`
//! and `pull` stay with the folder transports; what runs here is
//! ownership and the remote's own rules, which a bucket remote must meet
//! without a server.

use crate::support::{Transport, World};

fn world() -> World {
    World::over(Transport::S3)
}

#[path = "ownership.rs"]
mod ownership;
#[path = "remote_side.rs"]
mod remote_side;
