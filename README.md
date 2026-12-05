# Tidepack

Tidepack snapshots a coding agent's whole workspace — files, chosen build folders and the agent's own session — restores it, forks it, and hands it off between machines over SSH or S3. It is a command-line tool written in Rust.

**Tidepack guarantees:**
1. A snapshot, once `snap` returns, survives a crash or power loss.
2. Restoring a snapshot gives back byte-identical files, modes and symlinks.
3. Every object is authenticated and checked against its id when read. Corruption or tampering is reported, never silently used.
4. A push never moves a ref someone else moved since you last read it. Nothing is overwritten silently.
5. `gc` never deletes data that a snapshot, or an in-progress push, still needs.
6. Everything Tidepack stores is encrypted with your key. Storage can't read your files, their names or your folder layout, and can't change or roll back your data without Tidepack noticing.

**Tidepack does not:**
- capture running processes, ports or databases
- merge concurrent edits
- support Windows (yet)
- stop storage from deleting your data (it notices; keep a versioned bucket or a second remote)
- understand agent session formats it hasn't seen (it copies them untouched and warns)

**Status: pre-alpha.** The workspace, tests and documentation are being built piece by piece.

## Parallel agents

`tidepack fork <name>` makes a second working copy of the workspace on its own ref, sharing disk blocks with the original where the filesystem can clone files ([guide](docs/guides/parallel-agents.md)). For heavier local branching of whole folders, [graft](https://github.com/projekt11th/graft) does more.

## Checking a store

```sh
tidepack verify                  # quick: index, refs and every tree
tidepack verify --read-data      # also re-reads and checks every byte
tidepack verify --rebuild-index  # rebuild meta.db from the packs, then check
```

`verify` exits 0 when the store is sound and 4 when anything is damaged. Packs left by an interrupted snapshot are listed but harmless. See [checking and repairing a store](docs/guides/check-and-repair.md).

Documentation lives in [`docs/`](docs/README.md): [architecture](docs/architecture.md), [security](docs/security.md), [decisions](docs/adr/README.md), [formats](docs/formats/README.md) and [guides](docs/guides/README.md).

## Licence

Licensed under either of Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)) or MIT licence ([LICENSE-MIT](LICENSE-MIT)) at your option.
