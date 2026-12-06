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

A literally empty prefix puts those objects at the bucket root. Ref keys use the hidden name (hex of the keyed hash of the ref name), so the bucket never shows `main`, `fork/try-redis` or a machine name. Pack and index objects are named by the pack id (the BLAKE3 of the pack bytes, as elsewhere).

## Closure: the `.idx` decides presence

An object counts as present on S3 only when its pack's `.idx` object exists. A pusher writes the pack first, then its `.idx`, and waits for every data pack's `.idx` before uploading any tree pack. A pusher stopped between the two writes leaves a pack whose objects read as absent; a later push may send them again in a new pack, and gc removes the orphan. `list_packs` lists the `index/` prefix; `has_packs` checks for `.idx` objects. Because listing an index object doesn't say the pack's size or kind, listing a page also reads each pack's size (HEAD) and first eight bytes (its header). It caches both for the rest of the session, since packs are create-only and never change.

## Refs: sealed records, conditional writes

A ref object is exactly one sealed RefRecord ([wire protocol](wire-protocol.md#ownership)): version, fence, owner and lease length exist only inside it, and expiry is `last_modified + lease_ms` by the server's clock. There is no server to enforce the ownership rules, so the client-side remote, running in the Tidepack process which already holds the repository keys, opens the current record and applies the same rules in the same order as a `serve` remote, and writes with a conditional request: `If-None-Match: *` to create (`PutMode::Create`), `If-Match: <etag>` to replace (`PutMode::Update` with the ETag it just read). The conditional write is what makes checking the rules in the client safe: the write lands only if nobody changed the ref since it was read. A `412` answer means exactly that happened, and the client re-reads and reports a conflict. ETags are passed back exactly as received, quotes and all.

Whether an owner's lease is still live is decided against the server's clock: a short-lived probe lease object is written, read back, and deleted to learn the server's `last_modified` "now"; if that fails, the lease is treated as live (the safe direction).

## Upload leases

`leases/<random id>.json` holds `{"holder":"<random id>","ttl_ms":N}`. It contains no names. Acquire and renew overwrite the object, release deletes it, and expiry is `last_modified + ttl_ms` read from the listing. Values are capped at 24 hours, as on other remotes.

## Reading packs

Range requests are planned before any GET: if the wanted bytes are at least half the pack, the whole pack is fetched once; otherwise ranges are merged into runs whose gaps are under 1 MiB (a merged run is at most 64 MiB), fetched with at most eight GETs in flight, and sliced back to the exact ranges asked for. A reply of the wrong length, or a range past the end of the pack, is an error. Every object downloaded is verified against its keyed id by the client, as on every transport.

## Endpoint rules

HTTPS only. A plain-`http://` endpoint (from `AWS_ENDPOINT`, `AWS_ENDPOINT_URL` or `AWS_ENDPOINT_URL_S3`) is refused unless `TIDEPACK_ALLOW_HTTP=1` is set **and** the host is loopback (`localhost` or a loopback IP). Local test servers such as MinIO use this opt-in. Certificate checks are never disabled. Credentials come from the environment or the usual AWS configuration and credential chain (`object_store`'s defaults); they are never written to `.tidepack.toml`, which snapshots capture. A server that ignores `If-Match`/`If-None-Match` is unsafe for Tidepack remotes: the conformance test (`s3_server_supports_conditional_writes`, and the Docker suite against MinIO) checks both are rejected and says so plainly when they are not.

## Hardening the bucket

Turn on **versioning** and **Object Lock** in governance mode with a retention of at least the gc grace period (24 h by default), and put MFA on any account that can change retention settings. Then a stolen machine's credentials can delete objects on paper (delete markers) but cannot erase history before the retention expires. Tidepack cannot read bucket settings through its object-store client, so `tidepack doctor --remote <name>` prints the two checks to run:

```sh
aws s3api get-bucket-versioning --bucket <bucket>
aws s3api get-object-lock-configuration --bucket <bucket>
```

The IAM policy a machine needs is limited to the bucket prefix: `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject`, `s3:ListBucket` with a prefix condition on the Tidepack prefix. A machine that should only push can be denied `s3:DeleteObject` (gc then runs from a machine that has it).
