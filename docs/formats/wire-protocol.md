# Sync protocol

How two stores exchange snapshots through a remote: what a remote stores, the messages a client sends it, the rules a remote enforces without a key, and the checks a client makes on everything it gets back. Every remote (another machine over SSH, a folder, an S3 bucket) is **untrusted storage** ([ADR 0016](../adr/0016-remotes-are-untrusted-storage.md)): it never sees an object id, an object boundary, a file name, a file size or a ref name.

Over `ssh://` and `file://`, the messages below travel as [frames](#frames) between the client and `tidepack serve --stdio` ([below](#serve)). In-process, the same calls go through the `Remote` trait in `tidepack-transport`, and `LocalRemote` serves a folder directly with the same rules; the sync tests run over both.

## What a remote stores

A remote is the storage half of a store ([meta.db](meta-db.md)), with no key and no object index. A machine's own store can serve as a remote for others: the layout is the same, `<home>/<repo id>/`.

| Kept on the remote | What the remote can read |
|---|---|
| Pack files, exactly as made by a client ([pack format](pack.md)) | Pack ids, sizes, the tree-pack flag |
| Key files `keys/<16 hex>.age` | Nothing (age-encrypted); the name is the first 8 bytes of the file's BLAKE3, in hex |
| The sealed repository config ([encryption](encryption.md), record type 2) | Only the repository id |
| Refs: hidden name, `version`, `fence`, `owner`, lease expiry, sealed ref record | The numbers compare-and-swap needs, and random machine ids |
| Upload leases | Random ids and times |

A pack received this way gets a `packs` row with `indexed = 0`. Its `objects` and `snapshots` rows are written only when a process holding the key opens the store ([below](#index-catch-up)).

### Hidden ref names and sealed ref records

`hidden = BLAKE3-keyed(name_key, ref name)`, 64 hex on the wire. The real name exists only inside the sealed ref record (record type 1, associated-data context = the hidden name in hex, see [encryption](encryption.md)):

```json
{"v":1,"repo_id":"…","name":"main","snapshot":"<64 hex>","version":42,"fence":8,"owner":null,"owner_name":null,"lease_ms":604800000}
```

The record's `version` and `fence` always equal the plaintext numbers stored beside it.

### Ref names

A ref name is 1 to 100 characters of `a-z 0-9 . _ / -`, starts with a letter or digit, and has no `..`, no `//`, no trailing `/` and no `.lock` suffix. One `@` is allowed only in a **side ref**, `<ref>@<machine>-<n>`: `<machine>` is the machine's display name lowercased, with every run of other characters turned into one `-`, trimmed of `-` and cut to 32 characters (`machine` if nothing is left), and `<n>` is a number from 1 without leading zeros, the smallest not yet taken. A side ref keeps a line of snapshots that would otherwise have been overwritten, such as `main@laptop-1`. Selectors such as `main@laptop-1@-2` work on side refs as on any ref.

## Messages

Each request and reply is one JSON object with a type field `t`. Unknown fields are refused. Bulk bytes travel in a body after the JSON.

| Request `t` | Fields | Body | Reply |
|---|---|---|---|
| `hello` | `protocol: 1`, `tool_version`, `repo_id` | none | `hello_ok { protocol, tool_version, exists, machine_id? }` |
| `init_repo` | `repo_id` | `u32 len + sealed config`, then each key file as `u32 len + bytes` | `ok` |
| `sealed_config` / `key_files` | none | none | `ok`, body: the config / the key files, each `u32 len + bytes` |
| `put_key_file` | none | the key file | `ok` |
| `list_packs` | `after?` (64 hex) | none | `ok { packs: [[id_hex, size, is_tree], …], more }` |
| `has_packs` | `count` | `count × 32` bytes | `ok`, body: bitmap, 1 bit per id, least significant bit first |
| `put_pack` | `pack_id` | the pack file | `ok` |
| `get_footers` | `count` | `count × 32` bytes | `ok`, body: per pack `id (32) len (u32) header (8) sealed footer` |
| `get_ranges` | `pack_id`, `ranges: [[offset, len], …]` | none | `ok`, body: the ranges, concatenated |
| `read_ref` | `hidden` | none | `ok { ref? }` (absent: no such ref) |
| `list_refs` | none | none | `ok { refs: [...] }` |
| `cas_ref` | `hidden`, `expect_version?`, `machine`, `fence`, `expect_new_fence`, `owner_change?`, `force?` | the new sealed record | `cas_ok { version, fence }` / `cas_conflict { current? }` / `cas_fenced { current }` |
| `lease_acquire` / `lease_renew` / `lease_release` | `ttl_ms` / `lease_id`, `ttl_ms` / `lease_id` | none | `lease { lease_id, expires_ms }` / `lease { … }` / `ok` |
| `gc_marks` | `pack_ids` | none | `ok { gc_marks: [[pack_id, marked_ms], …] }` (a read; works on `--read-only` remotes) |
| `gc_mark` | `pack_ids` | none | `ok { gc_marks: [[pack_id, marked_ms], …] }` |
| `gc_sweep` | `pack_ids`, `grace_ms` | none | `ok { gc_deleted: [pack_id, …], gc_kept: [[pack_id, reason], …] }` |
| `gc_delete_repo` | none | none | `ok` |
| `cleanup_ready` | none | none | `ok` when guarded cleanup is available |
| `gc_sweep_checked` | `pack_ids`, `grace_ms`, `refs` | none | same as `gc_sweep` |
| `gc_delete_checked` | `packs`, `grace_ms`, `refs` | none | `ok { gc_kept: [...] }`. An empty list acknowledges removal of the entire observed repository |
| `bye` | none | none | (the connection closes) |

A ref in a reply is `{hidden, version, fence, owner, lease_expires_ms, sealed}`, with `sealed` in base64. Integers are little-endian. Every call other than `hello` needs a `hello` first. A remote answers `hello` with `hello_ok` even when the client's protocol differs, so the client can name the remote's version; every later call is then refused with `protocol_mismatch`.

Any request can get `err { code, message }`:

| `code` | Means |
|---|---|
| `repo_mismatch` | The remote holds another repository under that id |
| `protocol_mismatch` | The remote speaks another protocol version |
| `busy` | Another writer held the remote's store lock for 30 s |
| `corrupt_upload` | A pack's bytes don't hash to its id, or its header, trailer or size are wrong |
| `not_found` | No such pack, lease or repository |
| `limit` | Over a limit below |
| `protocol` | A frame or message the remote can't read, a request id that doesn't increase, a call before `hello`, a bad id; the remote closes the connection after this |
| `read_only` | A write (`init_repo`, `put_key_file`, `put_pack`, `cas_ref`, a lease, `gc_mark`, `gc_sweep`, `gc_delete_repo`) to a remote served with `--read-only` |
| `internal` | Anything else |

### Coordinated cleanup

Protocol 1 hello stays byte-compatible. A client probes with the read-only
`cleanup_ready` on the cleanup connection before marking. An older server
rejects the unknown request and closes the connection. The client reports
that the serving binary needs an upgrade. It never falls back to an
unconditional sweep or delete. Inspection and ordinary sync use the original
messages.

The checked requests carry lowercase hex BLAKE3 digests. For `refs`, sort the
complete observed ref set by raw hidden name, then hash each 32-byte hidden
name followed by its unsigned 64-bit big-endian version and the 32-byte BLAKE3
digest of its sealed record. The sealed record distinguishes refs recreated at
the same version. For `packs`, hash the
sorted concatenation of the complete list of 32-byte pack IDs. The empty set
hashes the empty byte string. The server compares the view under the same
store lock as the destructive operation. A ref mismatch keeps the candidates
or returns a retryable conflict. All teardown predicates apply to the whole
repository, even if its pack set is empty. A busy repository, a changed
inventory, or an unrecognized file can prevent deletion. A blocked reply may
identify a single blocking pack. Checked teardown ends the open repository
session. Retry starts with a fresh hello.

For checked and legacy requests, the serving store takes its own mark and
sweep timestamps and enforces at least 3,600,000 ms of grace for every pack.
A shorter requested duration uses that floor. A longer duration is honored
for both the preview and the deletion.

An older client lists refs before its final ordinary sweep. An upgraded server
remembers that listing and validates it at sweep time. For the old teardown
sequence, the first pack page captures the ref view. The subsequent sweep
stages the requested set and grace without removing live packs. Only the
explicit delete commits, after checking the complete set, refs, leases and
grace again. Disconnect discards the staged request.

A connection must release outstanding upload leases before another hello.
While a connection holds upload leases, its ref CAS must find them live under
the same lock as publication. A delayed writer whose lease expired must restart
its push. A standalone ownership claim preserves the snapshot and compares its
ref version. The server fences that claim against repository retirement.

### Limits

Everything a remote sends back is bounded, so a hostile remote can't make a client allocate without bound; a remote refuses requests over the same limits with `limit`.

| What | Limit |
|---|---|
| Packs per `list_packs` page | 10,000 |
| Ids per `has_packs` or `get_footers` | 10,000 (clients ask for 16 footers at a time) |
| Pack ids per `gc_marks`, `gc_mark` or `gc_sweep` | 10,000 |
| Ranges per `get_ranges` | 1,024, at most 64 MiB in all; each reply exactly the length asked |
| A frame header / body | 1 MiB / 64 MiB |
| Requests in flight on one connection | 4 |
| A pack | 64 MiB |
| A sealed footer | 16 MiB |
| A key file, the sealed config, a sealed ref record | 64 KiB |
| An upload lease | 1 ms to 24 hours |
| An ownership lease (`claim`, `renew`) | 1 ms to 90 days; the default is 7 days |
| A machine id in `cas_ref` | 1 to 64 bytes |

## Frames

```text
frame := header_len u32 LE | header (UTF-8 JSON object) | body_len u64 LE | body
```

- The header is one message of the table above, with a request id `rid` (u64) after its fields: `{"t":"put_pack","pack_id":"…","rid":7}`. A reply echoes its request's `rid`.
- Request ids start at 1 and increase on each connection. `serve` handles requests strictly in order, one at a time; the client keeps up to 4 in flight and matches replies by `rid`, in order.
- Limits are checked before anything is allocated, and a body is read as it arrives, never allocated up front from the length the peer sent.
- An over-limit frame, a header that isn't a JSON object of a known message, or a frame cut short: `serve` answers `err { code: "protocol" }` and closes. A clean end of the stream between frames is a normal close.

## `serve`

`tidepack serve --stdio [--root <path>] [--read-only]` serves one client on stdin and stdout. It is synchronous; it writes nothing to stdout but frames, and logs to stderr.

- **The store root** is `--root` (a leading `~/` is the serving user's home) or the machine's default (`TIDEPACK_HOME`, usually `~/.local/share/tidepack`). The repository is `<root>/<repo id>/`, named by `hello`'s `repo_id`, which must be exactly 32 lowercase hex digits. If that folder doesn't exist, `hello_ok` says `exists: false` and the client may send `init_repo`.
- **No key.** `serve` never loads a key or an identity and never opens the index half of a store; it reads `machine.toml` only for the machine id, and creates nothing in the config folder.
- **The client is untrusted too.** Every path is built from the root and ids `serve` has parsed, never from client text. Inside the repository folder, every file and folder is opened one name at a time with `O_NOFOLLOW`; a symlink anywhere (the repository folder, `packs/`, a pack's folder, a pack, a key file, `meta.db`) is refused. Frame, id-count and range limits are checked before reading or allocating.
- **`--read-only`** refuses every write with `read_only`; reads work as usual. For a key that may only pull.
- **On `bye` or the end of input,** the upload leases this connection took are released, and `serve` exits 0. After a `protocol` error it exits 1.

## Remote URLs

| Form | Meaning |
|---|---|
| `file:///abs/path` | A store root on this machine. `serve` runs as a child process of this tidepack. |
| `ssh://[user@]host[:port]` | The remote machine's default store root, so a push lands in that machine's own store. |
| `ssh://[user@]host[:port]/abs/path`, `…/~/path` | A store root on the remote; `/~/` is the remote user's home. |
| `s3://bucket/prefix` | An S3-compatible bucket and prefix. No server runs anywhere. See [S3 bucket layout](s3-layout.md). |

scp syntax (`host:path`) is refused as ambiguous; the error shows the `ssh://` spelling. A user name and host may only use `a-z A-Z 0-9 . _ -` (an IPv6 address goes in brackets), and neither may start with `-`, so nothing in a URL can reach `ssh` as an option. A URL is stored, and its refs remembered, in its normal form (default port 22 dropped, no trailing `/`).

### Starting `serve` over SSH

```text
<ssh> -o BatchMode=yes -o ServerAliveInterval=15 [-p port] [user@]host -- <run> serve --stdio [--root '<path>']
```

- `<ssh>` is `$TIDEPACK_SSH_COMMAND` if set, run as `sh -c '<value> "$@"' sh <args…>` (as git runs `GIT_SSH_COMMAND`), else `ssh`.
- `<run>` is the remote's `remote_bin` from `.tidepack.toml` when one is set. It may only use `a-z A-Z 0-9 / . _ - + ~` and may not start with `-`: it ends up in a remote shell command, and the config file may have come with someone else's project.
- With no `remote_bin`, `<run>` finds the binary on the remote ([ADR 0032](../adr/0032-find-tidepack-on-the-remote.md)). Commands that `ssh` runs get a shorter `PATH` than a login, which misses the folders installers use:

  ```text
  sh -c '<find>' tidepack
  ```

  `<find>` is this fixed POSIX `sh` text, with no single quote in it. It takes `tidepack` from `PATH`, else the first executable of `$HOME/.cargo/bin/tidepack` (the install script and Cargo), `$HOME/.local/bin/tidepack` (a release archive), `/home/linuxbrew/.linuxbrew/bin/tidepack`, `/opt/homebrew/bin/tidepack` and `/usr/local/bin/tidepack`, and runs it with the arguments that follow. With none found it prints `tidepack: command not found` on stderr and exits 127.

  ```sh
  p=$(command -v tidepack) || for p in "$HOME/.cargo/bin/tidepack" "$HOME/.local/bin/tidepack" /home/linuxbrew/.linuxbrew/bin/tidepack /opt/homebrew/bin/tidepack /usr/local/bin/tidepack; do [ -x "$p" ] && break; p=; done; [ -n "$p" ] || { echo "tidepack: command not found" >&2; exit 127; }; exec "$p" "$@"
  ```

- `pair`'s public-key lookup runs `<run> key show --json` the same way (`key show --existing-only --json` when re-checking a paired host), with `StrictHostKeyChecking=yes` added. An `authorized_keys` forced command replaces whatever is asked for, so a [locked-down storage box](../guides/storage-box.md) is unaffected.
- `<path>` is single-quoted, each `'` written `'\''`, because ssh joins its arguments into one shell string on the remote.
- Host-key checking is never turned off. An unknown host fails under `BatchMode`; the fix is to `ssh host` once by hand and check the fingerprint.

### What the client reports

| Situation | How it is told apart | Error |
|---|---|---|
| ssh couldn't log in | `ssh` exits 255 before any reply | could not connect to `host` over ssh (with ssh's last stderr line) |
| No tidepack on the remote | exit 127, or stderr says "not found", before any reply | tidepack is not installed on `host` |
| A login script prints text | the first bytes aren't a frame | something on `host` prints text on login |
| Another protocol | `hello_ok.protocol` ≠ 1 | `host` runs tidepack X with protocol P |
| No reply, and no byte moved in either direction, for 120 s | a timer per request that any sent or received byte restarts; the connection is then dropped | `host` stopped responding |
| The stream ends or breaks later | | the connection to `host` broke |

The client keeps the last 16 KiB of the remote's stderr for these messages and logs it at debug level. A `serve` child is killed if the client exits without closing the connection.

## What a remote enforces

A remote checks only what needs no key.

**`put_pack`.**

1. Take the store lock (wait at most 30 s).
2. If the pack is listed already: done (packs are idempotent).
3. Stream the bytes into `tmp/`, hashing as they arrive. The BLAKE3 must equal the pack id.
4. Structural checks: header magic and version, encrypted flag set, no unknown flags, trailer magic, `footer_offset ≥ 8`, `footer_offset + footer_len + 16 = size`.
5. fsync, rename into `packs/`, fsync the folder.
6. `INSERT` the `packs` row with `indexed = 0`, in one transaction.

A pack that fails a check is deleted from `tmp/`; nothing about it is kept. A pack becomes listed only once it is durable.

**`cas_ref`**, in one `BEGIN IMMEDIATE` transaction, with fencing ([ADR 0011](../adr/0011-refs-cas-ownership-fencing.md)). `owner_change` is `{"kind":"release"}`, `{"kind":"claim","lease_ms":…}` or `{"kind":"renew","lease_ms":…}`; `force` is sent only when true. The rules, in order:

```text
cur = the ref's row (may be absent)
1. expect_version differs from cur.version (absent counts as none): the reply is cas_conflict { cur }.
2. cur exists and the request's fence < cur.fence: the reply is cas_fenced { cur }.
3. a claim, cur.owner is another machine whose lease is live, and no force: the reply is cas_conflict { cur }.
4. version = cur.version + 1 (or 1); the owner change sets the rest:
     none: owner, fence and lease are unchanged
     release: owner none, fence + 1, no lease
     claim: owner is the requesting machine, fence + 1, lease = now + lease_ms
     renew: only if cur.owner is the requesting machine (else cas_conflict), lease = now + lease_ms
5. the resulting fence differs from expect_new_fence: the reply is cas_conflict { cur }.
6. store the numbers and the client's sealed record: the reply is cas_ok { version, fence }.
```

A refused request changes nothing. "Live" and "now" are the serving machine's clock only; a client never compares its own clock with a lease. A release bumps the fence too, so a machine that handed a ref off holds a fence below the ref's and is fenced off even before anyone claims it.

**`init_repo`** creates the store only if there is none: built in a staging folder and renamed into place. Key files are create-only, and their names must match their contents.

## What a client checks

### Every ref read from a remote

1. The sealed record must open with the record key, for this repository and this hidden name. Otherwise: **tampered**.
2. Its `name` must be the ref asked for, its `version` and `fence` must equal the plaintext numbers, and its `owner` must equal the plaintext owner. Otherwise: **tampered**.
3. Compared with this machine's `remote_refs` row for that remote and ref: a lower `version` (or the ref gone) is **rolled back**; the same `version` with a different snapshot is **tampered**. Either is refused, naming what was expected and what was found.

`remote_refs` never moves backwards: a lower version than the one recorded is ignored. Its `fence` column is not the ref's fence but the one this machine **holds** there: set when it claims the ref, 0 if it never did. A remote showing a fence below the held one is **tampered**.

What this can't catch: a remote showing two clients two different histories that are each consistent. Each client still never goes backwards ([security](../security.md)).

### The client's index of a remote

`remote_packs` and `remote_index` in the client's `meta.db` say what the remote holds. At the start of every push and pull, the client lists every pack id (all pages), fetches the footers of packs it hasn't seen, opens each with the footer key and records its entries. A footer must be for the pack asked for, open, fit the listed size exactly (entries tile the pack from byte 8 to the footer) and match the listed tree flag; otherwise the sync stops. If packs left the remote (its gc), the client re-reads every footer and replaces its index of that remote, because the index keeps one location per object.

An object is on a remote only if a listed pack holds it.

### Everything fetched

Every object fetched is opened (AEAD) and checked against its keyed id before it is stored. Pull writes verified objects in batches. If a later batch fails, earlier verified objects can be reused on retry. Snapshot rows and ref updates commit together after verification.

## Push

```text
hello (an empty remote gets init_repo with the sealed config and this store's key files)
upload lease (1 hour, renewed after 20 minutes, released at the end, also after a failure)
refresh the index; read the remote ref R, with the checks above
R = the local head: up to date
R's fence above the fence this machine holds: fenced (below)
R not an ancestor of the local head (by first parents, at most 100,000): stop, "pull first"
retained history = local head back to R; send snapshots missing in eligible packs
trees-first walk from their root and session trees, against the client's index:
    skip equal subtrees of the live remote head while its packs remain eligible; otherwise enumerate descendants
data packs: per local pack holding missing chunks,
    whole if at least half its bytes are missing, encodings are current, and all extra entries are already on the target,
    otherwise the missing entries' stored bytes copied into new packs (never decrypted)
    up to 4 uploads at once; on a failure no new one starts, and those in flight finish first
tree packs: missing trees, each after its missing children, then the new snapshots oldest first,
    copied into new packs and sent one at a time, each after the one before landed
confirm the packs used and the uploaded packs are still eligible; retry boundedly on changes
cas_ref(expect R's version, the held fence, a new sealed record: version + 1, same fence and owner;
        renew with the record's lease_ms when this machine owns R)
    ok: record it in remote_refs   conflict: stop, "someone pushed meanwhile"   fenced: below
```

**Fenced.** The ref was handed off since this machine last held it. The push changes nothing on the ref and keeps the local head instead:

- If the head is the remote head this machine last saw (or before it), the remote already has it: nothing more is sent.
- Otherwise the head goes to a side ref on the remote: this machine's active side ref (below) if the remote's copy of it is on the head's line, else the first `<ref>@<machine>-<n>` free both here and on the remote. It is pushed like any ref, and a side ref has no owner or fence.
- Locally, the side ref holds the head too and becomes the active one, and the local ref adopts the remote's [ownership](#ownership), so later snapshots here go to the side ref.

The command reports both names and exits 3. Nothing is merged.

**Reviewed pushes and a losing CAS.** A push carrying a reviewed remote expectation (guided apply) is checked against that tuple at the leased read and again at the final CAS, including the release-only CAS. A `cas_conflict` or `cas_fenced` reply is first authenticated against the sealed record; if the tuple moved, the push reports the movement (exit 3, naming the found version/fence/snapshot and its owner where known) and never redirects to a side ref. If the tuple is unchanged, the backend's refusal stands. Losing the CAS loses only the ref move: packs and key wraps already uploaded stay on the remote until garbage collection, and are never retracted. A reader enrolled after the freeze holds no wrap for those packs unless one was in the reviewed set.

**Closure.** Data lands before trees, and a tree pack is sent only after every pack before it landed, a remote never holds a tree whose children it lacks. An indexed tree from an abandoned push can survive collection of its descendants. Only a subtree of a live ref establishes closure. Local tree packs are never sent whole: one can hold a tree whose child sits in an older pack the remote lacks.

**Resuming.** Run push again. The index refresh finds every pack that landed, and the walk skips what they hold. Packs a failed push left stay on the remote; no ref reaches them, so a gc of the remote may remove them once the upload lease has ended.

## Pull

```text
hello (the remote must hold this repository); refresh the index; read the remote ref R, with the checks above
R in the local store and an ancestor of the local head: up to date (the local ref adopts R's ownership)
fetch R's snapshots back to one the local store has (first parents, at most 100,000);
    an ancestor the remote no longer holds ends the chain there
for each fetched snapshot, newest first, its closure: trees the local store lacks, level by level;
    then the chunks they name that it lacks. A snapshot is kept only when its whole closure
    verifies: an ancestor whose trees or chunks a remote gc removed truncates the chain there
    instead of failing the pull (the head itself incomplete is still an error)
fetching: ranges grouped by pack and sorted by offset, at most 1,024 ranges and 32 MiB per request;
    one range over a pack when at least half of it is needed
commit checked objects in batches; in a final transaction publish snapshot rows and the ref:
    no local ref: create it at R
    the local head is R's ancestor, or is the remote head this machine last saw: move it to R
    otherwise: keep the local head under the side ref <ref>@<machine>-<n> (or under this machine's
        active side ref, if that already holds it), then move the ref to R
    the local ref adopts R's ownership
record R in remote_refs
```

Pull never discards a local snapshot and never stores a byte it hasn't checked against its keyed id.

## Ownership

A ref (never a side ref) can have an owner: the one machine whose snapshots and pushes move it. Every change of owner bumps the ref's **fence**, which only goes up and belongs to one ref on one remote.

- **Claim** (`tidepack take`): `cas_ref` with the ref's own fence and `claim` (default lease 7 days). It succeeds if nobody owns the ref, its lease ran out, it is this machine's already, or with `force`. On success this machine holds the new fence, its local copy of the ref takes the new owner, and its active side ref is forgotten. Refused against a live owner, the command names the owner and when the lease runs out.
- **Release** (a handoff): `cas_ref` with the held fence and `release`. Nobody owns the ref afterwards, and the fence is one higher than anything held.
- **Release in the local store** (`tidepack handoff --here`): the same change made by a local commit instead of `cas_ref`, on the machine whose own store is the remote. The commit expects the version it read, clears the owner and raises the fence by one, so the next claim over the wire finds an ordinary released ref.
- **Adopt** (after any sync): the local ref takes the remote's owner, unless the remote's fence is 0. Its fence becomes the remote's, but never lower than it was, and at least one higher when the owner changes. This store may be another machine's remote, and that machine must never see its fence go back ([ADR 0029](../adr/0029-a-store-never-lowers-its-own-fence.md)).
- **Renew:** every push by the owner that moves the ref renews its lease.
- **Listing** (`tidepack refs <remote>`): `list_refs`, with every record opened and checked as above; refs it shows are sorted by name and appear once.

### Snapshots of a ref owned elsewhere

Before committing a snapshot, the engine reads the local ref:

| The local ref | The snapshot goes to |
|---|---|
| fence 0 (never handed off) | the ref |
| owned by this machine | the ref |
| owned by another machine, or no owner with a fence above 0 (handed off, not claimed yet) | this machine's **active side ref**, started from the ref's head when there is none, with a warning naming the owner |

The active side ref is kept in the `meta` row `active_side_ref:<ref>`, so repeated snapshots (an agent's hook firing on every turn) go to one side ref, not a new one each time. A store that is also some other machine's remote shares its `refs` table with `serve`, so a claim from that other machine is seen by the next local snapshot at once.

## Index catch-up

When a store is opened with the key, before anything reads its index, every pack with `indexed = 0` (received while serving) is indexed: its footer is opened, an `objects` row is written for each entry and a `snapshots` row for each snapshot (read and checked against its id), then `indexed = 1`. One transaction per 64 packs, under the store lock. A pack whose footer doesn't open stays unindexed and `verify` reports it. Ref rows are always hidden name, numbers and sealed record, so a ref moved by a remote session reads correctly afterwards.

A complete ref listing must include names this machine previously authenticated for the same remote and repository. Omission is a rollback error, including after manual deletion of a served ref. The protocol has no authenticated ref-deletion record. Whole-repository retirement checks its own repository identity and inventory.
