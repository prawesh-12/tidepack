# Locking down a storage box

A machine or account that only stores Tidepack data never needs your key. It holds encrypted packs and sealed records, and `tidepack serve` never loads a key, even if one is there. You can also make sure that an SSH key used for Tidepack can do nothing else.

## An SSH key that can only run Tidepack

On the storage machine, add the key to `~/.ssh/authorized_keys` with these options:

```text
restrict,command="tidepack serve --stdio --root /srv/tidepack" ssh-ed25519 AAAA… laptop
```

- `restrict` turns off port, agent, and X11 forwarding, and the terminal.
- `command=` runs `tidepack serve` with the store root you chose, whatever the client asked to run.

For a key that may only pull, add `--read-only`. Every write is refused:

```text
restrict,command="tidepack serve --stdio --root /srv/tidepack --read-only" ssh-ed25519 AAAA… ci-runner
```

On the client, the remote's URL is then `ssh://storage@box`. The root comes from the forced command.

A storage-only box can't be paired, because it has no key to share. Add the keys of the machines that will resume [by hand](handoff.md#before-the-first-handoff).

## What `serve` trusts

Nothing from the client, because a storage box may serve several people's keys. `serve`:

- opens files only under its store root, never through a symlink,
- checks every id and size before it uses them,
- keeps each repository in its own folder, named by the repository id.

The exact rules are in [serve](../formats/wire-protocol.md#serve).

Keep the store root private to the account that serves it (`chmod 700`). `serve` refuses a store folder that other users can write to.
