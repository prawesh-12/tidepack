# Tidepack

**Take your agent with you.**

Snapshot a coding agent's files and its conversation. Undo a bad turn, fork it for a second agent, or hand it to another machine and carry on there. Works with Claude Code and Codex, over SSH, an S3 bucket, or a mounted disk, and everything stored is encrypted.

[Watch the demo (69 seconds)](https://youtu.be/nob1F88N6DY)

## Install

```sh
cargo install tidepack-cli --locked
# or
brew install prawesh-12/tap/tidepack-cli
```

## Quickstart

```sh
tidepack init
tidepack pair devbox --ssh devbox   # once: lets the devbox open this workspace
tidepack handoff devbox             # sends it all, and prints the command to run there
```

It also undoes what an agent did:

```sh
tidepack hooks install claude       # a snapshot after every turn (or: codex)
tidepack restore @-1                # go back; the current folder is saved first
```

Agents can drive it too. Every command takes `--json`, and `tidepack ready --json` says what is saved and what to do next. Only a person at a terminal can approve a prepared handoff.

Status: pre-alpha. Linux (x86_64, arm64) and macOS (arm64) only.

Full documentation, installation options, and guides: [github.com/prawesh-12/tidepack](https://github.com/prawesh-12/tidepack#readme)

## License

Licensed under either of the Apache License, Version 2.0 or the MIT license, at your option.
