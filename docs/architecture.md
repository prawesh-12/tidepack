# Architecture

This page explains how Tidepack works inside. For *why* each choice was made, follow the ADR links; for exact byte layouts, see [formats](formats/README.md).

## What Tidepack captures
A **snapshot** holds everything in the workspace folder that git would track or that is untracked, plus ignored folders the user chooses to bring along (`node_modules`, `target`, `.venv`), plus `.git/` itself, minus secrets that are excluded by default (`.env`, keys). Excludes always win, even inside forced includes and `.git/`; `.git/` and forced includes are read without any ignore rules, so they come back exactly. The user's global gitignore is never read, so two machines capture the same files. It can also hold the agent's own session files (Claude Code, Codex), so a conversation can continue on another machine. See [ADR 0008](adr/0008-what-a-snapshot-captures.md).

Tidepack doesn't capture running processes, open ports or databases, and doesn't merge concurrent edits.

## Components

```mermaid
flowchart TB
    CLI["tidepack CLI"] --> ENG["Engine"]
    subgraph Engine
        SCAN["Scanner<br/>(walk + ignore rules + stat cache)"]
        CHUNK["Chunker<br/>(whole-file or keyed CDC, keyed BLAKE3, zstd)"]
        CRYPT["Encryption<br/>(XChaCha20-Poly1305, Padmé padding,<br/>master key wrapped with age)"]
        STORE["Local store<br/>(pack files + meta.db SQLite)"]
        REST["Restorer<br/>(minimal writes, reflink for forks)"]
        ADAPT["Agent adapters<br/>(Claude Code, Codex)"]
    end
    ENG --> SCAN --> CHUNK --> CRYPT --> STORE
    ENG --> REST
    ENG --> ADAPT
    STORE <--> TRANS["Transports"]
    TRANS <-->|"ssh: tidepack serve --stdio (no key)"| R1["Another machine's store"]
    TRANS <-->|"S3 API, conditional writes"| R2["S3 / R2 bucket"]
    HOOKS["Agent hooks (Stop)"] -->|"tidepack snap --hook"| CLI
```

The code is a Cargo workspace:

| Crate | Responsibility |
|---|---|
| `tidepack-core` | Object ids, objects (chunk, tree, snapshot), canonical encoding, shared types |
| `tidepack-chunk` | Splitting files into chunks (keyed), keyed hashing, compression |
| `tidepack-store` | Keys and encryption, pack files, `meta.db`, the writer thread, verify, gc, and the keyless storage side a remote serves |
| `tidepack-scan` | Walking the folder, ignore rules, the stat cache, the secret scan |
| `tidepack-engine` | Building snapshots from scan + chunk + store; reading trees back |
| `tidepack-restore` | Diff, minimal restore, forks |
| `tidepack-transport` | The sync protocol (push, pull, the client's index of a remote), ownership (claim, release, fencing, side refs), frames, `serve`, the pipelined stream client, and `file://`, `ssh://` and `s3://` remotes |
| `tidepack-agents` | Session adapters for Claude Code and Codex |
| `tidepack-cli` | The `tidepack` command |
| `tidepack-testkit` | Test helpers only: random trees, tree comparison, fixtures |

The local engine is synchronous (threads); only the transports are async ([ADR 0007](adr/0007-sync-engine-async-transports.md)).

## Data model
Content-addressed, like git's object store, but with a secret key: every object is named by a keyed BLAKE3 hash of its bytes, so only key holders can compute ids ([ADR 0003](adr/0003-keyed-blake3-object-ids.md)).

```mermaid
classDiagram
    class Ref {
        name
        snapshot
        version
        owner
        fence
    }
    class Snapshot {
        root tree
        parents
        machine
        time
        method
        sessions tree
    }
    class Tree {
        entries sorted by name
    }
    class FileEntry {
        name
        mode
        mtime
        size
        chunk ids
    }
    class Chunk {
        bytes (compressed, encrypted)
    }
    class Pack {
        many stored objects
        footer index
    }
    Ref --> Snapshot
    Snapshot --> Tree : root
    Tree --> Tree : sub-folders
    Tree --> FileEntry
    FileEntry --> Chunk
    Pack o-- Chunk : stores many
```

- **Chunk:** a piece of file content. Files up to 1 MiB are one chunk; bigger files are cut at content-defined points chosen by a keyed, attack-resistant chunker ([ADR 0004](adr/0004-keyed-content-defined-chunking.md)).
- **Tree:** one folder listing. An unchanged folder has the same id in every snapshot, so it costs nothing.
- **Snapshot:** root tree, parent, time, machine, capture method, and an optional tree of agent session files.
- **Ref:** a named, versioned pointer to a snapshot (`main`, `fork/try-redis`), updated only by compare-and-swap ([ADR 0011](adr/0011-refs-cas-ownership-fencing.md)).
- **Pack:** many sealed, padded objects in one append-only file of about 32 MiB, with an encrypted index footer ([ADR 0005](adr/0005-encryption-always-on-padded.md)).

## The store

```text
$TIDEPACK_HOME/<repo-id>/          (default ~/.local/share/tidepack/<repo-id>/)
├── meta.db           SQLite, WAL mode: object index, sealed refs, snapshots, stat cache, gc state
├── store.lock        held by any process that writes
├── keys/<id>.age     the master key, wrapped for each allowed identity (age)
├── packs/ab/<id>.pack
└── tmp/              packs being written; safe to empty after a crash
```

**Bytes live in packs; facts about the bytes live in SQLite** ([ADR 0002](adr/0002-packs-for-bytes-sqlite-for-metadata.md)). The SQLite index can be rebuilt from the packs alone (`tidepack verify --rebuild-index`). The store is private to its user (`0700` folders, `0600` files). Each repository has its own key, so two repositories never share chunks, even for identical files. Forks of one workspace use the same repository, so they do share chunks.

A store has two halves. The *storage half* (packs, key files, sealed refs, leases) is all a remote ever holds. The *index half* (where each object is, snapshot list, stat cache) is built only by a process holding the key ([ADR 0016](adr/0016-remotes-are-untrusted-storage.md)).

## Taking a snapshot

```mermaid
flowchart TD
    S["tidepack snap"] --> W["Walk the folder with ignore rules<br/>(+ forced includes)"]
    W --> C{"Changed since last snap?<br/>(size, mtime, ctime, inode)"}
    C -->|"no"| R["Reuse the cached chunk list"]
    C -->|"yes or unsure"| H["Read, chunk, hash (all cores)"]
    H --> N{"Chunk already stored?"}
    N -->|"yes"| SKIP["Just reference it"]
    N -->|"no"| P["Compress, encrypt, send to the writer thread"]
    R --> T["Build trees bottom-up"]
    SKIP --> T
    P --> T
    T --> V["Consistency check (manual snaps)"]
    V --> F["Seal packs: fsync, rename, fsync folder"]
    F --> M["ONE SQLite transaction: index rows + snapshot + ref"]
```

- The stat cache follows git's racy-timestamp rule ([ADR 0009](adr/0009-stat-cache-racy-rule-and-mtimes.md)).
- A single writer thread owns all disk writes; hashing runs in parallel and is slowed by a bounded channel when the writer falls behind ([ADR 0006](adr/0006-single-writer-single-commit-point.md)).
- Snapshots taken by agent hooks happen when the agent has stopped acting, so they're consistent without extra checks ([ADR 0014](adr/0014-hooks-on-stop-never-block.md)).
- The store lock is taken only after the walk, so a slow walk never blocks another process. Trees are put deepest folder first, so every tree is stored after everything it points to.
- If nothing changed (same root tree and same sessions tree as the head), no snapshot is made. If another process moved the ref in the meantime, the snapshot is committed once more on top of the new head, reusing what was already stored; if it moves again, the snap reports that and records nothing.

### Crash safety: data first, pointer last

```mermaid
flowchart LR
    A["1. Append chunks to a pack in tmp/"] --> B["2. Write footer, fsync"]
    B --> C["3. Rename into packs/, fsync folder"]
    C --> D["4. BEGIN: index rows,<br/>snapshot row, ref update"]
    D --> E["5. COMMIT (synchronous = FULL)"]
```

A crash before the SQLite commit (5) leaves the previous state untouched (the new packs are orphans that gc removes). After it the snapshot fully exists. The SQLite commit is the single moment a snapshot starts to exist.

Each arrow is a crash point in test builds. The crash tests kill `tidepack` at every one of them and at random moments, and a power-loss test on [LazyFS](https://github.com/dsrhaslab/lazyfs) drops every unsynced write. The kill tests check the committed tree. After each LazyFS cut, `tidepack verify` must pass and a fresh checkout restored from the last acknowledged snapshot must match the expected files ([ADR 0018](adr/0018-crash-testing-failpoints-and-lazyfs.md), [verify](formats/verify.md)). A restore killed halfway can be run again; it also removes the temp files the killed one left.

## Restore and fork
Restore takes a snapshot first (so it can be undone), writes only files that differ, reads chunks in pack order, writes each file to a temporary name and renames it into place, and never follows a symlink while writing, so it can't write outside the workspace. It plans every change before making one, so a restore that would lose files no snapshot tracks stops with nothing changed ([restore rules](formats/restore.md)). Fork makes a new folder for a parallel agent from a snapshot, on its own ref `fork/<name>`. It is a restore into an empty folder: files the source folder still holds unchanged (by the stat-cache rule) are cloned with `FICLONE` where the filesystem can, or copied, both through descriptors opened without following symlinks; changed files come from the store. Never hard links, so an edit in one copy can't change the other ([fork rules](formats/restore.md#fork)).

## Moving snapshots between machines

```mermaid
sequenceDiagram
    participant L as Laptop (push)
    participant R as Remote (tidepack serve over SSH, or S3)
    L->>R: hello (protocol, repo id)
    L->>R: list packs
    R-->>L: pack ids and sizes
    L->>R: footers of packs I haven't seen
    R-->>L: encrypted footers (L decrypts them: now L knows what R holds)
    Note over L: trees-first walk against L's own index of R
    loop until nothing is missing
        L->>R: pack of missing objects (sealed, resumable)
        R-->>L: ack
    end
    L->>R: compare-and-swap ref: expect version v, new sealed ref record
    alt ref still at v
        R-->>L: ok (v+1)
    else someone else moved it
        R-->>L: conflict
    end
```

- The remote never learns object ids, sizes or names: the client works out what's missing from the remote's encrypted footers ([sync protocol](formats/wire-protocol.md)). Trees are checked first: if a folder's tree is already on the remote, nothing under it needs checking. An object counts as present only after everything it points to ([ADR 0010](adr/0010-sync-trees-first-closure-rule.md)).
- Stored bytes travel as they are: already compressed, padded and encrypted. Data packs land before tree packs, and tree packs go one at a time with every tree after its children, so a push stopped at any point leaves nothing half-linked; running it again sends only what didn't land.
- Pull fetches only what the local store lacks and verifies each downloaded object before storing it. It commits verified objects in batches, then publishes the snapshot rows and ref updates in one transaction. If the local ref has snapshots the remote doesn't, its head is kept under a side ref (`main@laptop-1`) before the ref moves; nothing local is discarded.
- A machine's own store can serve as a remote. Packs it receives are indexed the next time it opens the store with its key.
- Every ref read from a remote is checked against its sealed record and against the newest version this machine has seen, so a rolled-back or edited ref is refused ([ADR 0011](adr/0011-refs-cas-ownership-fencing.md)).
- Over SSH, `tidepack serve --stdio` runs on the other machine, the way git does, and never loads a key; S3 uses HTTPS and conditional writes for refs ([ADR 0012](adr/0012-transports-ssh-stdio-and-s3.md)). On S3 there is no server to enforce the ref rules, so the client-side remote runs them in the Tidepack process (which already holds the keys) and the conditional write makes that check atomic ([ADR 0019](adr/0019-s3-ref-rules-run-in-the-client.md)); layout 2 publishes pack locations, sealed refs, leases and cleanup state through a conditional write to one control object. Layout 1 uses a separate `.idx` for pack presence ([S3 layout](formats/s3-layout.md)). What storage can and can't see is listed in [security](security.md).

## Two machines, one workspace

```mermaid
sequenceDiagram
    participant Lap as Laptop
    participant Ref as Ref (remote)
    participant Dev as Devbox
    Lap->>Ref: handoff: push S, release ownership (fence 7 to 8)
    Dev->>Ref: resume: claim ownership (fence 8 to 9)
    Note over Lap: a stale agent on the laptop<br/>still holds fence 7
    Lap->>Ref: push S' with fence 7
    Ref-->>Lap: rejected, saved as main@laptop-1
    Dev->>Ref: push S2 with fence 9
    Ref-->>Dev: ok
```

Every ref has a version (for compare-and-swap) and a fencing token (a number that only goes up). A machine that no longer owns the workspace can't overwrite it; its work is kept under a side ref instead, and so are its local snapshots once it knows another machine owns the ref. Lease expiry is decided by the remote's clock only. Nothing is merged silently ([ADR 0011](adr/0011-refs-cas-ownership-fencing.md)).

When the remote is the devbox's own store, the devbox hands back by releasing the ref there (`handoff --here`), and the laptop claims it over its usual route. The devbox never needs to reach the laptop ([ADR 0028](adr/0028-release-in-this-machines-own-store.md)).

## Agent sessions
Adapters find an agent's session files for the workspace, store them in the snapshot, and on another machine place them where the agent expects, rewriting only the recorded working-folder fields. Tidepack never edits the agent's own databases ([ADR 0013](adr/0013-agent-sessions-copy-and-rewrite-cwd.md)).

## Garbage collection

```mermaid
stateDiagram-v2
    [*] --> Live : referenced by a snapshot
    Live --> Candidate : gc mark (no snapshot uses it)
    Candidate --> Live : a new snapshot references it again
    Candidate --> Deleted : grace period passed, fresh mark agrees, no active upload lease
    Deleted --> [*]
```

Retention forgets old snapshots; unused packs wait out a grace period and a fresh re-check before deletion, and any upload lease still active holds them back. Remotes have no key, so a key holder drives their gc, sweeping only packs an earlier run marked, while an SSH store enforces the grace period and leases itself; on S3 the bucket's own timestamps and conditional writes play that part. `tidepack rekey` rewrites the kept history under a new master key to revoke access ([ADR 0015](adr/0015-gc-grace-leases-fresh-mark.md); rules in [gc](formats/gc.md)).

## Prior art
Tidepack borrows from [git's object model](https://git-scm.com/book/en/v2/Git-Internals-Git-Objects), [restic's repository format](https://restic.readthedocs.io/en/stable/100_references.html), [Borg's security model](https://borgbackup.readthedocs.io/en/stable/internals/security.html), [Breaking and Fixing Content-Defined Chunking](https://eprint.iacr.org/2025/558), and [fencing tokens](https://martin.kleppmann.com/2016/02/08/how-to-do-distributed-locking.html).
