# Tidepack

**Take your agent with you.**

Snapshot a coding agent's files and its conversation. Undo a bad turn, fork the work for a second agent, or hand it to another machine and continue there. Tidepack works with Claude Code and Codex. It moves work over SSH, an S3 bucket, or a mounted disk, and it encrypts everything it stores.

[Watch demo](https://youtu.be/nob1F88N6DY)

## Install

```sh
cargo install tidepack-cli --locked
# or
brew install prawesh-12/tap/tidepack-cli
```

## Quickstart

```sh
tidepack init
tidepack pair devbox --ssh devbox   # do this once, so the devbox can open the workspace
tidepack handoff devbox             # sends the work, and prints the command to run there
```

To undo what an agent did:

```sh
tidepack hooks install claude       # takes a snapshot after every turn (or use codex)
tidepack restore @-1                # saves the current folder, then goes back
```

Agents can use it too. Every command accepts `--json`. `tidepack ready --json` reports what is saved and what to do next.

Status: pre-alpha. Tidepack runs on Linux (x86_64 and arm64) and macOS (arm64).

The [full documentation](https://github.com/prawesh-12/tidepack#readme) has more install options and guides.

## License

Licensed under either of the Apache License, Version 2.0 or the MIT license, at your option.
