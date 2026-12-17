# 0021. Coordinate remote cleanup with publication

- **Status:** Accepted
- **Date:** 2026-12-07

## Context

A push can finish and release its upload lease between the collector's last
ref listing and its sweep. A whole-repository sweep can remove reachable
packs and then encounter a new lease or lose its connection before removing
the refs. A bucket prefix can also contain unrelated application data.

## Options considered

| Option | Consequence |
|---|---|
| Re-list refs and leases immediately before deletion | A writer can still commit between that read and the delete |
| Trust a new lock file or bucket key | A legacy direct writer has no obligation to consult it |
| Validate the observed inventory at publication and retire the repository atomically | A competing writer either wins before the validation or observes the retirement |

## Decision

File and SSH servers bind the collector's observed hidden refs and versions
to the locked sweep. Whole-repository deletion validates all packs and refs
and retires the directory in one rename. Recovery finishes physical removal
after detachment. Both peers retain the original hello grammar. New clients
probe for guarded cleanup. New servers translate the old multi-request cleanup
sequence without deleting packs before the final teardown request. Each backend
applies the one-hour minimum to pack grace using storage timestamps, including
when a legacy client supplies a shorter duration.

On direct object storage the existing layout permits arbitrary writers to
create a lease, publish a ref or rewrite an object independently. A list,
tombstone, or lock key cannot exclude a writer already past that check.
Destructive cleanup requires a storage layout that can fence such publication.
New S3 repositories use a version 2 control record at the create-only
`config` boundary. Conditional replacement of that record publishes a
directory of sealed refs, upload leases, pack locations and cleanup state.
Each upload has a unique physical location. A sweep that wins the CAS retires
the old location first, then reaps its exact keys. Delayed physical deletion
cannot touch a newer upload of the same pack. Teardown retires the incarnation
by CAS and retains a vacant fence at the prefix. Legacy clients reject the
config version. Existing v1 repositories retain ordinary sync, inspection and
restoration.

## Consequences

A cleanup that loses to publication must recompute reachability. A delayed
push whose lease expired must replan before publication. File and SSH
administrators must upgrade the serving executable on every route to a store.
An old server running independently can still execute its original deletion
algorithm. Durable cleanup state is scoped to the affected repository.

A new client's `gc --remote` dry-run can inspect an older SSH server or a
layout 1 S3 prefix. Its mutating GC and teardown commands require an upgraded
serving binary or a layout 2 prefix. Layout 1 can receive pushes, pulls, key
updates and ownership changes during adoption. After copying and verifying
the retained heads at an isolated layout 2 destination, the same cleanup
commands work on that destination. Retirement of the original layout 1 prefix
requires external writer exclusion and identification of its owned keys.
The [remotes guide](../guides/remotes.md#advanced-move-a-layout-1-bucket-remote)
describes the cutover.
