# Checking and repairing a store

Tidepack checks every object against its id whenever it reads one, so damage is never used silently. `tidepack verify` looks for damage before you need the data.

## Check

```sh
tidepack verify              # index, footers, refs, every tree: quick
tidepack verify --read-data  # also re-reads and checks every byte
```

```text
checked 3 packs, 120 objects, 5 snapshots, 40 trees, 2 refs
ok
```

It exits 0 when everything is fine and 4 when something is damaged, so it fits in a cron job or CI job. `--json` gives the same report as one JSON object ([format](../formats/verify.md)).

Two kinds of line are harmless and don't change the exit code:

- `orphan_pack`: a snapshot was interrupted (killed, crashed, power cut) before it was recorded. The pack holds nothing any snapshot uses; `gc` removes it.
- `stale_tmp`: a file left in the store's `tmp/` folder by an interrupted write.

## When something is damaged

Copy the whole store folder first: `~/.local/share/tidepack/<id>/`, or `$TIDEPACK_HOME/<id>/` when that is set, where `<id>` is the `id` in `.tidepack.toml`. Then:

| Report says | Likely cause | What to do |
|---|---|---|
| `index_mismatch` | `meta.db` was damaged, restored from an old backup, or edited | `tidepack verify --rebuild-index` |
| `missing_object` | a pack was deleted, or the index is out of date | `--rebuild-index`; if it's still missing, the pack is gone and must come from another copy of the store |
| `corrupt_pack`, `corrupt_object` | the disk or something else changed bytes in a pack | fetch the data again from another copy of the store; the other snapshots stay usable |
| `tampered_ref` | a ref's record was changed or rolled back | don't trust that ref; restore the store from a copy you trust |

## Rebuilding the index

`meta.db` is a cache of what the packs hold. If it is lost or damaged:

```sh
tidepack verify --rebuild-index
```

```text
old index kept at …/meta.db.bak-1764950000000
rebuilt the index from 3 packs: 120 objects, 5 snapshots
refs: 2 copied from the old index
checked 3 packs, 120 objects, 5 snapshots, 40 trees, 2 refs
ok
```

The old database is renamed, never deleted. If it still opens, refs, checkouts and remote refs are copied from it. If it doesn't, the newest line of snapshots becomes `main` and any other line becomes `recovered/<id>`: look at them with `tidepack log --all-refs`. The first `snap` afterwards reads every file once, because the stat cache starts empty.
