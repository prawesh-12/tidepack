# Tidepack

Snapshot your coding agent's workspace. Undo its edits. Carry on from another machine you control.

Tidepack snapshots your workspace files, the build folders you choose, and your Claude Code or Codex sessions. Restore a snapshot to undo what an agent did, fork the workspace so a second agent gets its own copy, or hand the whole thing off to another machine over SSH, a mounted disk, or an S3 bucket.

[Watch the demo (90 seconds)](https://www.youtube.com/watch?v=8hbaqNB7o7I)

## Install

```sh
cargo install tidepack-cli --locked
# or
brew install prawesh-12/tap/tidepack-cli
```

## Quickstart

```sh
tidepack init
tidepack snap -m "before the refactor"
# … the agent works …
tidepack restore @    # put the files back (the current state is saved first)
tidepack handoff devbox   # send it all to another machine and pick it up there
```

Status: pre-alpha. Linux (x86_64, arm64) and macOS (arm64) only.

Full documentation, installation options, and guides: [github.com/prawesh-12/tidepack](https://github.com/prawesh-12/tidepack#readme)

## License

Licensed under either of the Apache License, Version 2.0 or the MIT license, at your option.
