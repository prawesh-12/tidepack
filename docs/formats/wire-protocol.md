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
| `hello` | `protocol: 1`, `tool_version`, `repo_id` | — | `hello_ok { protocol, tool_version, exists, machine_id? }` |
| `init_repo` | `repo_id` | `u32 len + sealed config`, then each key file as `u32 len + bytes` | `ok` |
| `sealed_config` / `key_files` | — | — | `ok`, body: the config / the key files, each `u32 len + bytes` |
| `put_key_file` | — | the key file | `ok` |
| `list_packs` | `after?` (64 hex) | — | `ok { packs: [[id_hex, size, is_tree], …], more }` |
| `has_packs` | `count` | `count × 32` bytes | `ok`, body: bitmap, 1 bit per id, least significant bit first |
| `put_pack` | `pack_id` | the pack file | `ok` |
| `get_footers` | `count` | `count × 32` bytes | `ok`, body: per pack `id (32) len (u32) header (8) sealed footer` |
| `get_ranges` | `pack_id`, `ranges: [[offset, len], …]` | — | `ok`, body: the ranges, concatenated |
| `read_ref` | `hidden` | — | `ok { ref? }` (absent: no such ref) |
| `list_refs` | — | — | `ok { refs: [...] }` |
| `cas_ref` | `hidden`, `expect_version?`, `machine`, `fence`, `expect_new_fence` | the new sealed record | `cas_ok { version, fence }` / `cas_conflict { current? }` |
| `lease_acquire` / `lease_renew` / `lease_release` | `ttl_ms` / `lease_id`, `ttl_ms` / `lease_id` | — | `lease { lease_id, expires_ms }` / `lease { … }` / `ok` |
| `bye` | — | — | (the connection closes) |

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
| `read_only` | A write (`init_repo`, `put_key_file`, `put_pack`, `cas_ref`, a lease) to a remote served with `--read-only` |
| `internal` | Anything else |

### Limits

Everything a remote sends back is bounded, so a hostile remote can't make a client allocate without bound; a remote refuses requests over the same limits with `limit`.

| What | Limit |
|---|---|
| Packs per `list_packs` page | 10,000 |
| Ids per `has_packs` or `get_footers` | 10,000 (clients ask for 16 footers at a time) |
| Ranges per `get_ranges` | 1,024, at most 64 MiB in all; each reply exactly the length asked |
| A frame header / body | 1 MiB / 64 MiB |
| Requests in flight on one connection | 4 |
| A pack | 64 MiB |
| A sealed footer | 16 MiB |
| A key file, the sealed config, a sealed ref record | 64 KiB |
| An upload lease | 1 ms to 24 hours |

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
| `s3://bucket/prefix` | Object storage (not in this build yet). |

scp syntax (`host:path`) is refused as ambiguous; the error shows the `ssh://` spelling. A user name and host may only use `a-z A-Z 0-9 . _ -` (an IPv6 address goes in brackets), and neither may start with `-`, so nothing in a URL can reach `ssh` as an option. A URL is stored, and its refs remembered, in its normal form (default port 22 dropped, no trailing `/`).

### Starting `serve` over SSH

```text
<ssh> -o BatchMode=yes -o ServerAliveInterval=15 [-p port] [user@]host -- <remote_bin> serve --stdio [--root '<path>']
```

- `<ssh>` is `$TIDEPACK_SSH_COMMAND` if set, run as `sh -c '<value> "$@"' sh <args…>` (as git runs `GIT_SSH_COMMAND`), else `ssh`.
- `<remote_bin>` is the remote's `remote_bin` from `.tidepack.toml`, else `tidepack`. It may only use `a-z A-Z 0-9 / . _ - + ~` and may not start with `-`: it ends up in a remote shell command, and the config file may have come with someone else's project.
- `<path>` is single-quoted, each `'` written `'\''`, because ssh joins its arguments into one shell string on the remote.
- Host-key checking is never turned off. An unknown host fails under `BatchMode`; the fix is to `ssh host` once by hand and check the fingerprint.

### What the client reports

| Situation | How it is told apart | Error |
|---|---|---|
| ssh couldn't log in | `ssh` exits 255 before any reply | could not connect to `host` over ssh (with ssh's last stderr line) |
| No tidepack on the remote | exit 127, or stderr says "not found", before any reply | tidepack is not installed on `host` |
| A login script prints text | the first bytes aren't a frame | something on `host` prints text on login |
| Another protocol | `hello_ok.protocol` ≠ 1 | `host` runs tidepack X with protocol P |
| No reply for 120 s | a timer per request; the connection is then dropped | `host` stopped responding |
| The stream ends or breaks later | | the connection to `host` broke |

The client keeps the last 16 KiB of the remote's stderr for these messages and logs it at debug level. A `serve` child is killed if the client exits without closing the connection.

## What a remote enforces

A remote checks only what needs no key.

**`put_pack`:**

1. Take the store lock (wait at most 30 s).
2. If the pack is listed already: done (packs are idempotent).
3. Stream the bytes into `tmp/`, hashing as they arrive. The BLAKE3 must equal the pack id.
4. Structural checks: header magic and version, encrypted flag set, no unknown flags, trailer magic, `footer_offset ≥ 8`, `footer_offset + footer_len + 16 = size`.
5. fsync, rename into `packs/`, fsync the folder.
6. `INSERT` the `packs` row with `indexed = 0`, in one transaction.

A pack that fails a check is deleted from `tmp/`; nothing about it is kept. A pack becomes listed only once it is durable.

**`cas_ref`**, in one `BEGIN IMMEDIATE` transaction: read the ref; if `expect_version` is absent the ref must not exist (the result is version 1, fence 0), otherwise it must be at `expect_version` (the result is that version + 1, with its fence unchanged). If the resulting fence differs from `expect_new_fence`, or the version doesn't match, the answer is `cas_conflict` with the current ref and nothing changes. Otherwise the numbers and the new sealed record are stored. Only ownership changes a fence ([ADR 0011](../adr/0011-refs-cas-ownership-fencing.md)), and that isn't built yet: today every fence stays 0.

**`init_repo`** creates the store only if there is none: built in a staging folder and renamed into place. Key files are create-only, and their names must match their contents.

## What a client checks

### Every ref read from a remote

1. The sealed record must open with the record key, for this repository and this hidden name. Otherwise: **tampered**.
2. Its `name` must be the ref asked for, and its `version` and `fence` must equal the plaintext numbers. Otherwise: **tampered**.
3. Compared with this machine's `remote_refs` row for that remote and ref: a lower `version` (or the ref gone) is **rolled back**; the same `version` with a different snapshot is **tampered**. Either is refused, naming what was expected and what was found.

`remote_refs` never moves backwards: a lower version than the one recorded is ignored.

What this can't catch: a remote showing two clients two different histories that are each consistent. Each client still never goes backwards ([security](../security.md)).

### The client's index of a remote

`remote_packs` and `remote_index` in the client's `meta.db` say what the remote holds. At the start of every push and pull, the client lists every pack id (all pages), fetches the footers of packs it hasn't seen, opens each with the footer key and records its entries. A footer must be for the pack asked for, open, fit the listed size exactly (entries tile the pack from byte 8 to the footer) and match the listed tree flag; otherwise the sync stops. If packs left the remote (its gc), the client re-reads every footer and replaces its index of that remote, because the index keeps one location per object.

An object is on a remote only if a listed pack holds it.

### Everything fetched

Every object fetched is opened (AEAD) and checked against its keyed id before it is stored. A pull stores everything in one write transaction, so an object that fails a check leaves nothing behind.

## Push

```text
hello (an empty remote gets init_repo with the sealed config and this store's key files)
upload lease (1 hour, renewed after 20 minutes, released at the end, also after a failure)
refresh the index; read the remote ref R, with the checks above
R = the local head: up to date
R not an ancestor of the local head (by first parents, at most 100,000): stop, "pull first"
new snapshots = local head back to R, or to a snapshot the remote holds already
trees-first walk from their root and session trees, against the client's index:
    a tree the remote has is not descended into; missing trees and chunks are collected
data packs: per local pack holding missing chunks,
    whole as it is if the missing entries are at least half its entry bytes and the remote lacks it,
    otherwise the missing entries' stored bytes copied into new packs (never decrypted)
    up to 4 uploads at once; on a failure no new one starts, and those in flight finish first
tree packs: missing trees, each after its missing children, then the new snapshots oldest first,
    copied into new packs and sent one at a time, each after the one before landed
cas_ref(expect R's version, a new sealed record: version + 1, same fence and owner)
    ok: record it in remote_refs   conflict: stop, "someone pushed meanwhile"
```

**Closure:** because data lands before trees, and a tree pack is sent only after every pack before it landed, a remote never holds a tree whose children it lacks. That is what lets the walk skip everything under a tree the remote has. Local tree packs are never sent whole: one can hold a tree whose child sits in an older pack the remote lacks.

**Resuming:** run push again. The index refresh finds every pack that landed, and the walk skips what they hold. Packs a failed push left stay on the remote; no ref reaches them, so a gc of the remote may remove them once the upload lease has ended.

## Pull

```text
hello (the remote must hold this repository); refresh the index; read the remote ref R, with the checks above
R in the local store and an ancestor of the local head: up to date
fetch R's snapshots back to one the local store has (first parents, at most 100,000)
trees-first walk on the remote's trees: fetch trees the local store lacks, level by level;
    then the chunks they name that the local store lacks
fetching: ranges grouped by pack and sorted by offset, at most 1,024 ranges and 32 MiB per request;
    one range over a pack when at least half of it is needed
one write transaction: every object (each checked first), the snapshot rows, then the ref:
    no local ref: create it at R
    the local head is R's ancestor, or is the remote head this machine last saw: move it to R
    otherwise: keep the local head under the side ref <ref>@<machine>-<n>, then move the ref to R
record R in remote_refs
```

Pull never discards a local snapshot and never stores a byte it hasn't checked against its keyed id.

## Index catch-up

When a store is opened with the key, before anything reads its index, every pack with `indexed = 0` (received while serving) is indexed: its footer is opened, an `objects` row is written for each entry and a `snapshots` row for each snapshot (read and checked against its id), then `indexed = 1`. One transaction per 64 packs, under the store lock. A pack whose footer doesn't open stays unindexed and `verify` reports it. Ref rows are always hidden name, numbers and sealed record, so a ref moved by a remote session reads correctly afterwards.
