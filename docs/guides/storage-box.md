# Locking down a storage box

A machine or account that only stores Tidepack data never needs your key: it holds encrypted packs and sealed records, and `tidepack serve` never loads a key even if one is there. You can also make sure an SSH key used for Tidepack can do nothing else.

## An SSH key that can only run Tidepack

On the storage machine, in `~/.ssh/authorized_keys`:

```text
restrict,command="tidepack serve --stdio --root /srv/tidepack" ssh-ed25519 AAAA… laptop
```

- `restrict` turns off port, agent and X11 forwarding and the terminal.
- `command=` runs `tidepack serve` whatever the client asked to run, with the store root you chose.
- Add `--read-only` for a key that may only pull: every write is refused.

```text
restrict,command="tidepack serve --stdio --root /srv/tidepack --read-only" ssh-ed25519 AAAA… ci-runner
```

On the client, the remote's URL is then simply `ssh://storage@box` (the root comes from the forced command).

## What `serve` trusts

Nothing from the client: a storage box may serve several people's keys. `serve` only opens files under its store root, never through a symlink, checks every id and size before using it, and keeps each repository in its own folder named by the repository id. See [serve](../formats/wire-protocol.md#serve) for the exact rules.

Keep the store root private to the account that serves it (`chmod 700`); `serve` refuses a store folder that other users can write to.
