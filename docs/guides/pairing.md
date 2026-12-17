# Pairing a compute host

`pair` lets another machine open this workspace. It fetches that machine's public key over the SSH connection you already trust, so you never copy a 1,959-character key by hand.

Use `pair` when you can already `ssh` to the machine and Tidepack is installed there. For the cases below, add the key by hand with `key add`, as the [handoff guide](handoff.md#before-the-first-handoff) shows:

- a storage-only host, including an SSH key locked to `tidepack serve`
- an offline machine
- a store in a custom folder on the host

## Pair a machine

On the laptop, in the workspace:

```sh
tidepack pair devbox --ssh devbox
```

1. Tidepack tells you what it is about to do, then connects. The other machine runs `tidepack key show --json`, which creates its key if it has none yet. The reply must be one JSON object with one key, or pairing stops and adds nothing.
2. Tidepack asks you to confirm. Read the warning first: the machine you add can decrypt **every snapshot already sent and every snapshot sent later, including past conversations**.
3. After you confirm, Tidepack adds the machine's key to the store, adds a remote called `devbox` with the URL `ssh://devbox`, and records the pairing on this machine. The key reaches the remote with the next push or handoff.

Pairing again with the same host and key checks the pairing and changes nothing.

## The confirmation prompt

The prompt shows the host, the workspace, and a shortened form of the machine's public key. The short form is for recognition only. It is not a security check: the SSH host key and your login prove which machine you reached. To see the whole key, add `--show-full-recipient`.

Without a terminal, for example in a script, pass the full key that you got another way, such as from `tidepack key show` on the host:

```sh
tidepack pair devbox --ssh devbox --expect-recipient age1pq1…
```

Tidepack compares it with the key fetched over SSH. A different key is refused, and nothing is added. There is no `--yes` flag, and piped input never counts as a yes.

The pairing record format is in [local state](../formats/local-state.md#pairing-records).

## When the host or key changes

If you pair the same name with a different host or a different key, `pair` exits 3 and changes nothing. Check that the machine really changed, for example because it is new or its key was reinstalled. Then pair it under a new name. Pairing never removes or replaces a machine you added before.

## Removing a machine doesn't take back access

- `tidepack key remove <id>` deletes that key file, so new data is no longer shared with it. `tidepack key list` shows the ids.
- Deleting the pairing record only forgets the local record.

Neither one takes back data the machine already received. It can still decrypt that data. To shut it out of the history as well, run `tidepack rekey`, which rewrites the kept history under a new master key. See [rekey](rekey.md).
