# Pairing a compute host

`pair` enrolls another machine's public key as a reader of this workspace, fetched over the SSH connection you already trust — no copying a 1,959-character recipient by hand. Use it when you can already ssh to the machine and it runs Tidepack. For a storage-only host (including an SSH key forced to `serve`), an offline machine, or a custom store root, keep using the manual `key add` flow in [handoff](handoff.md); pairing only speaks to a normal login shell.

```sh
# on the laptop, in the workspace:
tidepack pair devbox --ssh devbox
```

Before connecting, pairing says what it is about to do: the far side runs `tidepack key show --json`, which creates that machine's identity if it has none yet. The reply must be one bounded JSON object with one recipient, or pairing stops without enrolling anything.

## The prompt

The confirmation shows the host, the workspace, and the recipient in a short recognisable form, labelled "for recognition only, not a security check" — the SSH host key and your login are what prove the machine; nobody compares 1,959 characters by eye. Read the warning before answering: adding a reader lets that machine decrypt **every snapshot already sent and sent later, including past session transcripts**. `--show-full-recipient` prints the whole key at the prompt if you want it.

Non-interactive runs need `--expect-recipient` with the full key obtained independently (for example from `key show` on the host beforehand). It compares the complete string fetched over SSH; a different key is refused and nothing is enrolled. There is no `--yes` flag, and piped stdin never counts as consent: confirmation is read from the terminal.

On success a KEY file for the new reader is added locally (it reaches the remote on the next push), a `[remotes.NAME]` entry for `ssh://HOST` is written, and the binding — endpoint, recipient, KEY id, progress — is recorded in the machine-local [pairing record](../formats/local-state.md). Pairing again with the same endpoint and key verifies the binding and changes nothing.

## When the binding changes

If the name is later paired with a different endpoint or a different key, `pair` exits 3 and leaves the record untouched. That is the moment to check the host actually changed (new machine? reinstalled identity?) before pairing under a new name. Pairing never deletes or replaces an existing reader as a side effect.

## Removing a reader is not revoking access

`key remove <id>` stops future wraps for that key, and deleting the pairing record only forgets the local binding. Neither takes back packs the machine has already received — it can still decrypt those forever. To rotate history away from a removed reader, run `rekey` (see [rekey](rekey.md)); that rewrites the kept history under a new master key. Pairing a replacement key is not a rotation: use `pair` (or `key add`) to enroll, `key remove` to stop enrolling, and `rekey` when past access itself must go.
