# Security and threat model

This page says what Tidepack protects, from whom, and what it can't protect. If you find a gap, please report it privately as described in [`SECURITY.md`](../SECURITY.md).

## The short version
- **Your machines are trusted. Everything else is not.** Another machine you push to over SSH, a folder on a backup disk and an S3 bucket are all treated as *untrusted storage* ([ADR 0016](adr/0016-remotes-are-untrusted-storage.md)).
- **Encryption is always on.** There's no plaintext mode ([ADR 0005](adr/0005-encryption-always-on-padded.md)).
- **Storage can't read your files, their names, your folder layout, your agent sessions, your ref or machine names, or exact sizes.** It can see how much you store and when.
- **Storage can't change or roll back your data without Tidepack noticing.** It *can* delete it, so keep a second copy or a versioned bucket.

## What we protect against
| Attacker | Can | Tidepack's answer |
|---|---|---|
| Someone who steals or reads the bucket, the backup disk or the storage box | Read every stored byte, list everything | Contents, names and structure are encrypted (XChaCha20-Poly1305). Object ids are keyed hashes ([ADR 0003](adr/0003-keyed-blake3-object-ids.md)). Chunk boundaries are keyed with a provably secure construction ([ADR 0004](adr/0004-keyed-content-defined-chunking.md)). Sizes are padded. Ref names are hidden. |
| A malicious storage server or bucket operator | Also modify, reorder, replay old versions, withhold data | Every object is authenticated and checked against its keyed id. Ref states are sealed and bound to their name. Clients remember the newest state they've seen and refuse anything older ([ADR 0011](adr/0011-refs-cas-ownership-fencing.md)). |
| Someone on the network | Watch and tamper with traffic | SSH (with host-key checking) or HTTPS only; the data inside is encrypted anyway. |
| A stale or compromised second machine with your credentials | Push, and delete after the grace period | Fencing tokens stop stale machines overwriting newer work: their pushes are refused by number, not by clock, and kept under a side ref ([ADR 0011](adr/0011-refs-cas-ownership-fencing.md)). Deletion first marks, then waits out a grace period the storage side enforces ([ADR 0015](adr/0015-gc-grace-leases-fresh-mark.md)). Bucket versioning and Object Lock stop permanent deletion. |
| Another user on the same machine | Read or plant files | Stores are created `0700` / `0600`; group-writable stores and loose identity files are refused. |
| A crash while keys are in memory | Leave a core dump | Core dumps are disabled before any key is loaded. |
| Someone who gets your identity file | Open every store it can open | Out of scope to prevent; use a hardware-key recipient or a passphrase, and `tidepack rekey` after a loss. |

## What storage can see
| Hidden | Visible |
|---|---|
| File contents, names, folder layout, symlink targets, agent sessions, snapshot messages, machine names, ref names, the workspace name | Number of packs and their padded sizes; when uploads happen; padded object sizes (an SSH remote's index); which objects are equal (same keyed id); which packs hold trees; ref version and fence numbers, the owning machine's random id and its lease expiry on SSH remotes (needed for compare-and-swap with fencing); on bucket remotes, object timestamps (`last_modified`) and object counts |

Padding uses the Padmé rule ([Nikitin et al., PETS 2019](https://petsymposium.org/popets/2019/popets-2019-0056.php)): a size reveals only `O(log log n)` bits, at most 12% extra space.

## Known limits
- **Deletion.** Storage can always delete or withhold data. Tidepack detects it; it can't undo it. Keep a versioned bucket, Object Lock, or a second remote.
- **Forking.** A malicious server could show two machines two different, internally consistent histories. Each machine still never goes backwards, and `tidepack doctor --remote` compares notes when both machines are online.
- **Equality.** Identical data has identical keyed ids and sizes, so storage can tell that two pieces are the same, though not what they are. This is inherent to deduplication.
- **Compression and length.** Compressing before encrypting can leak a little through length (the idea behind the CRIME attack). Padding blurs this. For files where an attacker can inject text next to a secret *and* watch many snapshot sizes, turn compression off with `[compression] never = [...]`.
- **Key removal isn't revocation.** Deleting a key file doesn't stop someone who already opened the store. `tidepack rekey` makes a new master key and rewrites the kept history; data copied before that is beyond reach.
- **Post-quantum.** Data is encrypted with 256-bit symmetric keys, which are considered safe against quantum computers. New local identities use hybrid post-quantum `age1pq` recipients (ML-KEM-768 with X25519); a store whose key files are still X25519-only is not post-quantum until you add a recovery key, a passphrase or a post-quantum key file. Recovery keys and passphrases use scrypt and are already post-quantum safe. The CLI adds only post-quantum recipients (`age1pq1…`), recovery keys and passphrases; it never adds a new X25519-only key file.
- **Memory.** Keys are zeroed after use and never dumped, but swap can still hold memory. Use encrypted swap.
- **Your own machines.** Malware running as you can read your files and your identity, as it can for any tool.

## Practices behind the code
- Only reviewed constructions: XChaCha20-Poly1305, BLAKE3 (keyed and key derivation), age, AES inside the Chk-PHTE chunker from [Truong et al., CCS 2025](https://eprint.iacr.org/2025/558), Padmé. No home-made cryptography; a new construction needs an ADR.
- No `unsafe` code in Tidepack's own crates.
- Every decoder of untrusted bytes is fuzzed, and never panics.
- Everything a remote sends back is bounded and checked before it's used: page and reply sizes, footers that must fit their pack exactly, ranges of exactly the length asked ([sync protocol](formats/wire-protocol.md#limits)).
- `tidepack serve` treats its client as untrusted too, since a storage box may serve several people's keys: ids are validated before they name anything, no path comes from client text, nothing is opened through a symlink (`O_NOFOLLOW`, one name at a time), and limits are checked before allocating ([serve](formats/wire-protocol.md#serve)). `--read-only` and an `authorized_keys` forced command lock a key down ([storage box guide](guides/storage-box.md)).
- SSH host-key checking is never turned off, and nothing in a remote URL or a config file can become an `ssh` option or remote shell syntax ([remote URLs](formats/wire-protocol.md#remote-urls)).
- Releases carry signed build-provenance attestations and an SBOM; crates are published with short-lived tokens only; CI actions are pinned to commit SHAs ([ADR 0017](adr/0017-release-supply-chain.md)).
- An outside security review happens before 1.0.
