# Tidepack

Snapshot your coding agent's workspace. Undo any turn. Move the work to any machine.

Tidepack snapshots your workspace files, the build folders you choose, and your Claude Code or Codex sessions. Restore a snapshot to undo an agent's turn, fork the workspace so a second agent gets its own copy, or hand the whole thing off to another machine over SSH, a mounted disk, or an S3 bucket.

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
tidepack restore @    # put everything back (the current state is saved first)
tidepack push devbox  # send the snapshots to another machine
```

Status: pre-alpha. Linux (x86_64, arm64) and macOS (arm64) only.

Full documentation, installation options, and guides: [github.com/prawesh-12/tidepack](https://github.com/prawesh-12/tidepack#readme)

## License

Licensed under either of the Apache License, Version 2.0 or the MIT license, at your option.
