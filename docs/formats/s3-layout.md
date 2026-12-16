# S3 bucket layout

An `s3://bucket/prefix` remote is a bucket (or a prefix of one) holding Tidepack's storage half: sealed packs, sealed ref records, key files and upload leases. There is no Tidepack server anywhere: the client talks to the storage service's S3 API directly, over HTTPS, through the [`object_store`](https://docs.rs/object_store) crate with conditional writes enabled ([ADR 0012](../adr/0012-transports-ssh-stdio-and-s3.md)). The bucket is untrusted storage ([ADR 0016](../adr/0016-remotes-are-untrusted-storage.md)): it never sees a key, a file name, an object id, a ref name or a machine name. Time-based decisions use the server's clock (object `last_modified` stamps), never the client's.

```text
<prefix>/config                              "TPCF" || version u8 (1) || repo id (16) || sealed config record   (create-only)
<prefix>/keys/<key-id>.age                   key files                                                  (create-only)
<prefix>/packs/<ab>/<pack-id>.pack           pack files, exactly as on disk                           (create-only)
<prefix>/index/<pack-id>.idx                 pack header (8 bytes) || sealed footer (from the pack)   (create-only, written after the pack)
<prefix>/refs/<hidden ref name>.ref          sealed RefRecord, nothing in plaintext                   (conditional write)
<prefix>/leases/<lease-id>.json              {"holder":"<random id>","ttl_ms":N}                       (overwrite / delete)
<prefix>/gc/marks/<run id>.json             garbage-collection marks (see [gc](gc.md))
```

The table above is layout 1. Existing layout 1 repositories retain normal sync and read access. New clients refuse destructive cleanup there before marking or tombstoning. A writer can complete its last pack listing, then create a ref with a conditional write against that ref alone. Neither an extra lease listing nor a conditional write against another object fences that commit. Clients must leave a v1 repository in place when adopting layout 2 at a fresh prefix. A legacy process already using an overlapping prefix with broad deletion rights must be stopped before using the new prefix.

A literally empty prefix puts those objects at the bucket root. Ref keys use the hidden name (hex of the keyed hash of the ref name), so the bucket never shows `main`, `fork/try-redis` or a machine name. Pack and index objects are named by the pack id (the BLAKE3 of the pack bytes, as elsewhere).

## Coordinated S3 layout 2

New repositories use one control object at `config`. Its first five bytes are `TPCF` and byte 2, which a layout 1 client rejects during hello. The rest is JSON. Each update writes a fresh random revision with one conditional PUT against the ETag read with the previous contents. Creation uses If-None-Match. Clients retry a lost condition from the current record. Ordinary updates admit a control record up to 32 MiB. A 64 MiB hard limit reserves room for tombstones and retirement when the directory is full. Each update reads and replaces the complete control record. During a paginated listing the client can reuse a decoded directory only while the current control ETag matches the one it read for that directory.

A conditional update to the control revision followed by HEAD samples the server clock. The control record holds the current repository ID, a random incarnation, sealed config, key files, sealed ref records and server-clock timestamps, upload leases, the published pack directory, staged uploads, and a queue of retired pack locations. Binary fields use hexadecimal or JSON byte arrays. A pack location is a random 128-bit name under `tidepack-v2/<incarnation>/data/`, ending in `.pack`. Pack entries carry the size, tree flag and footer offset/length for range reads. A reader discovers published data through the directory. The bucket receives no plaintext ref, object or workspace names.

| Control field | Encoding |
|---|---|
| `revision`, `repo` | A random 16-byte array and either the repository record below or JSON null for a vacant prefix |
| `id`, `incarnation`, `sealed`, `keys` | Hex repo ID, random 16-byte array, sealed config byte array, and map of key filename to key-file bytes |
| `refs` | Map of hex hidden ref to `{sealed, at}` with a sealed record byte array and server-clock timestamp in milliseconds |
| `packs` | Map of hex pack ID to `{location, size, tree, footer_offset, footer_len, mark, tombstone}`. Location is a 16-byte array, tree is a boolean, and mark and tombstone are nullable timestamps |
| `leases`, `staging` | Maps of random hex lease IDs or staging locations to server-clock expiry in milliseconds. Staging expires after 24 hours |
| `pending` | Optional timed publication. A ref carries `kind:"ref"`, `hidden`, `sealed` and nullable `before_ms`. A lease carries `kind:"lease"`, `id`, `ttl_ms` and nullable `before_ms` |
| `garbage`, `revoked`, `deleting` | Arrays of retired published locations and revoked staging locations, and the teardown-in-progress boolean |

A GET resolves `pending` using that GET's Last-Modified. A pending ref or lease takes effect only if the control PUT landed strictly before its deadline, or if the deadline is null. The effective ref timestamp is that PUT time and a granted lease expires one TTL later. A writer resolves the current record before conditionally replacing it. The publisher confirms its ref or grant from the resolved directory before reporting success. A mark, tombstone or staging expiry of `18446744073709551615` requests the timestamp of this revision: the mark or tombstone starts then, and staging expires 24 hours later. Each resolved field carries its concrete timestamp into subsequent revisions.

The teardown ref digest hashes the concatenation of each fixed-width hidden name and BLAKE3 of its sealed bytes, in hidden-name order. It can be checked after rekey without opening the old records. A normal sweep uses the verified ref digest in [the wire protocol](wire-protocol.md).

A writer registers a unique location in the control record before its single create-only payload PUT. Publishing the directory entry is the final CAS. Expired staged uploads move to a durable revocation queue. Cleanup replaces each uncommitted location with an empty object. That zero-byte fence rejects even a create-only upload delayed beyond teardown. Published payloads have already completed their PUT and can be deleted outright. Clients bind writes to the incarnation observed at hello. A push holds a lease registered in the control record. A delayed ref publication after its lease expires or the incarnation changes fails. Ownership changes on an existing ref use the same control CAS.

A sweep compares the complete observed ref set, checks active leases and grace, and first records tombstones in the directory. A later sweep retires eligible pack locations in one CAS. Retired locations are never reused, so cleanup can delete each exact key and acknowledge it later, even after another client has uploaded the same pack ID. Teardown compares the complete pack and ref sets and applies grace to all packs together. Its CAS fences every writer before any published pack is reclaimed. Deleting clients can resume the durable retirement queue. A vacant control record at the end fences stale clients across recreation. No operation enumerates the bucket for teardown.

A layout 1 and layout 2 initializer that both observed a missing config compete on the same create-only key. The winner selects the layout. A layout 2 initializer publishes the config and every initial key file together. A first initializer can write only the absence or exact vacant revision it observed at hello. If initialization loses the race, reconnect to learn the winning layout. A layout 1 writer with an open legacy session cannot discover admission to a layout 2 repository; a legacy client with broad permissions can still delete anything at an overlapping prefix using its old teardown command.

To adopt layout 2, choose a fresh prefix outside all legacy cleanup scopes, push each ref to it with a current client, and verify a pull with the intended keys. Existing history and keys remain in the original prefix. Retiring layout 1 requires quiescing all writers, excluding outstanding requests at the storage service, and independently identifying repository-owned keys. Do not run the old bucket-wide teardown. On versioned buckets, deleting the current version leaves historical versions subject to the operator's lifecycle policy.

## Layout 1 closure

An object counts as present on S3 only when its pack's `.idx` object exists. A pusher writes the pack first, then its `.idx`, and waits for every data pack's `.idx` before uploading any tree pack. A pusher stopped between the two writes leaves a pack whose objects read as absent; a later push may send them again in a new pack, and the abandoned pack remains in the legacy prefix until externally coordinated maintenance. `list_packs` lists the `index/` prefix; `has_packs` checks for `.idx` objects. Because listing an index object doesn't say the pack's size or kind, listing a page also reads each pack's size (HEAD) and first eight bytes (its header). Listings of general-purpose S3 buckets resume after the last exact, direct index key and stop after one page and its lookahead. Backends with unordered listing use the same exclusive offset and retain at most one page plus lookahead while choosing the smallest IDs.

## Layout 1 ref records

A ref object is exactly one sealed RefRecord ([wire protocol](wire-protocol.md#ownership)): version, fence, owner and lease length exist only inside it, and expiry is `last_modified + lease_ms` by the server's clock. There is no server to enforce the ownership rules, so the client-side remote, running in the Tidepack process which already holds the repository keys, opens the current record and applies the same rules in the same order as a `serve` remote, and writes with a conditional request: `If-None-Match: *` to create (`PutMode::Create`), `If-Match: <etag>` to replace (`PutMode::Update` with the ETag it just read). The conditional write is what makes checking the rules in the client safe: the write lands only if nobody changed the ref since it was read. A `412` answer means exactly that happened, and the client re-reads and reports a conflict. ETags are passed back exactly as received, quotes and all.

Whether an owner's lease is still live is decided against the server's clock: a short-lived probe lease object is written, read back, and deleted to learn the server's `last_modified` "now"; if that fails, the lease is treated as live (the safe direction).

## Layout 1 upload leases

`leases/<random id>.json` holds `{"holder":"<random id>","ttl_ms":N}`. It contains no names. New writers acquire with a create-only PUT and renew with a conditional replacement against the ETag read with the lease body. Release deletes the object. Expiry is `last_modified + ttl_ms` read from the listing. Values are capped at 24 hours, as on other remotes. A renewal also records `valid_before_ms` (the previous expiry) and a fresh random `revision`. A conditional renewal has to land before that deadline by the new object's own server timestamp. An expired, missing or replaced lease cannot be revived by retry. Older clients ignore both fields and cannot be fenced on layout 1.

## Reading packs

Range requests are planned before any GET: if the wanted bytes are at least half the pack, the whole pack is fetched once; otherwise ranges are merged into runs whose gaps are under 1 MiB (a merged run is at most 64 MiB), fetched with at most eight GETs in flight, and sliced back to the exact ranges asked for. A reply of the wrong length, or a range past the end of the pack, is an error. The client checks the GET response range and size before allocating its buffer. It checks each body chunk against the remaining length, including whole pack, header, footer, ref, lease and config reads. Footer batches share the wire protocol’s 64 MiB reply limit, including the 36-byte framing for each pack. Every object downloaded is verified against its keyed id by the client, as on every transport.

## Time limits

A request that carries pack bytes, up or down, may take 15 minutes, body included; every other request may take 30 seconds. `AWS_TIMEOUT` (for example `AWS_TIMEOUT=1h`), when set, replaces both.

## Endpoint rules

HTTPS only. A plain-`http://` endpoint (from `AWS_ENDPOINT`, `AWS_ENDPOINT_URL` or `AWS_ENDPOINT_URL_S3`) is refused unless `TIDEPACK_ALLOW_HTTP=1` is set **and** the host is loopback (`localhost` or a loopback IP). Local test servers such as MinIO use this opt-in. Certificate checks are never disabled. Credentials come from the environment or the usual AWS configuration and credential chain (`object_store`'s defaults); they are never written to `.tidepack.toml`, which snapshots capture. A server that ignores `If-Match`/`If-None-Match` is unsafe for Tidepack remotes: the conformance test (`s3_server_supports_conditional_writes`, and the Docker suite against MinIO) checks both are rejected and says so plainly when they are not.

## Hardening the bucket

Turn on **versioning** and **Object Lock** in governance mode with a retention of at least the gc grace period (24 h by default), and put MFA on any account that can change retention settings. Then a stolen machine's credentials can delete objects on paper (delete markers) but cannot erase history before the retention expires. Tidepack cannot read bucket settings through its object-store client, so `tidepack doctor --remote <name>` prints the two checks to run:

```sh
aws s3api get-bucket-versioning --bucket <bucket>
aws s3api get-object-lock-configuration --bucket <bucket>
```

The IAM policy a machine needs is limited to the bucket prefix: `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject`, `s3:ListBucket` with a prefix condition on the Tidepack prefix. A machine that should only push can be denied `s3:DeleteObject` (gc then runs from a machine that has it).
