//! The remote-facing tests, over the wire: `serve` on a pipe pair, through `StreamRemote`.

use crate::support::{Transport, World};

fn world() -> World {
    World::over(Transport::Wire)
}

#[path = "ownership.rs"]
mod ownership;
#[path = "pull.rs"]
mod pull;
#[path = "push.rs"]
mod push;
#[path = "remote_side.rs"]
mod remote_side;
