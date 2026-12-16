# `.tidepack.toml` and `machine.toml`

## `.tidepack.toml` (version 1)

The folder holding this file is the workspace root; commands run anywhere below it find it by walking up. **Unknown keys are an error**, so a typo never silently does nothing. The file is captured in snapshots like any other.

```toml
[workspace]
id = "3f2a…"              # repository id, 32 hex characters, written by `init`; never edit
name = "shop-api"         # display name; defaults to the folder name

[include]
ignored = ["node_modules", "target", ".venv"]   # ignored folders to capture anyway

[exclude]
paths = []                # extra excludes on top of the built-in secret excludes

[agents]
claude = true
codex = true

[encryption]
recipients = []           # keys besides this machine's that may open the store

[compression]
never = []                # paths never compressed

[remotes.devbox]
url = "ssh://me@devbox"
remote_bin = "tidepack"   # optional: tidepack's path on the remote machine (ssh only)

[retention]
keep_last = 50
keep_hourly = 48
keep_daily = 30

[secrets]
allow = []                # paths allowed through the secret scan
```

A Git worktree with an index requires Git on PATH. Tracked files remain in scope when they match a Git ignore rule. Tidepack’s own exclusions still apply.

A remote entry added by `pair` carries no `remote_bin`: pairing never takes the executable for its lookup from this file, because a restored workspace's config is untrusted for choosing what runs on the far machine. A "reader" is an [encryption](encryption.md) recipient whose KEY file reaches remotes on the next push; enrolling one grants that machine decryption of every snapshot already sent and sent later, including past session transcripts. Removing a key stops future wraps but does not revoke access to packs already received — rotating history away from a removed reader is what `rekey` is for. The binding itself (endpoint, recipient, KEY id, progress) is recorded locally, outside this file; see [local state](local-state.md).

Every section except `[workspace]` may be left out; the values above are the defaults (except the examples in `[include]` and `[remotes]`).

`tidepack remote add|remove` edit `[remotes]` in place, keeping the rest of the file (comments and order) as it was. A remote's name is 1 to 32 of `a-z A-Z 0-9 - _`, starting with a letter or digit; its `url` is one of the [remote URLs](wire-protocol.md#remote-urls), stored in its normal form; `remote_bin` may only use `a-z A-Z 0-9 / . _ - + ~` and may not start with `-`.

## `machine.toml`

In `$TIDEPACK_CONFIG_DIR` (default `~/.config/tidepack/`), made on first use, mode `0600`:

```toml
id = "9c1e…"     # 32 hex characters, random; never changes
name = "laptop"  # defaults to the host name; you may edit it
```

Snapshots record both. Ownership of a workspace follows `id`; messages show `name`.

## Keys accepted on the command line

`init --recipient` and `key add` take post-quantum age recipients (`age1pq1…`, as `tidepack key show` prints) only. A secret key given as an argument is refused without being echoed; passphrases are read from stdin (`--passphrase-stdin`) or generated.

When ordinary and protected paths share content, snap writes the protected representation first and selects raw encoding for that chunk. A file that changes during settling can introduce a new protected duplicate after encoding selection. The command reports that conflict and requests a new stable snapshot. Existing compressed copies can remain in historical local or remote packs.
