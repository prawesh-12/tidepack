//! The remote-facing tests, in process, through `LocalRemote`.

use crate::support::{Transport, World};

fn world() -> World {
    World::over(Transport::InProcess)
}

#[path = "ownership.rs"]
mod ownership;
#[path = "pull.rs"]
mod pull;
#[path = "push.rs"]
mod push;
#[path = "remote_side.rs"]
mod remote_side;
