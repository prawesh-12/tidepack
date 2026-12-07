# Remotes: pushing and pulling over SSH, between folders, and to a bucket

Send a workspace's snapshots to another machine or a backup disk, and fetch them back. A remote only ever holds encrypted data: it can't read your files, their names or your ref names ([security](../security.md)).

```sh
tidepack remote add devbox ssh://devbox
tidepack push
```

```text
pushed main to devbox: 3 snapshots, 48.2 MiB sent in 4 packs (1931 objects)
```

## Kinds of remote

| URL | Where the data goes |
|---|---|
| `ssh://devbox` | devbox's own Tidepack store (its `~/.local/share/tidepack`), so devbox can use the workspace directly |
| `ssh://me@devbox:2222/srv/tidepack` | a chosen folder on devbox; `/~/stores` is under your home there |
| `file:///mnt/backup/tidepack` | a folder on this machine, such as a mounted backup disk |
| `s3://my-bucket/workspaces` | an S3-compatible bucket and prefix (AWS S3, Cloudflare R2, MinIO, …) |

`ssh://` needs nothing set up beyond SSH: `push` runs `tidepack serve --stdio` on the other machine, as git does, so tidepack must be installed there. If it isn't on that machine's `PATH`, say where it is:

```sh
tidepack remote add devbox ssh://devbox --remote-bin /home/me/.cargo/bin/tidepack
```

scp-style `devbox:/srv/x` isn't accepted; write `ssh://devbox/srv/x`.

## Bucket remotes (`s3://`)

```sh
tidepack remote add store s3://my-bucket/workspaces
tidepack push store
```

No Tidepack runs anywhere for a bucket remote: your machine talks to the storage service's S3 API directly, over HTTPS, and ref updates are conditional writes (`If-Match`/`If-None-Match`), so two machines pushing at once can't overwrite each other. Exactly one wins. The other gets a conflict. The bucket must support those headers: AWS S3 and Cloudflare R2 do; a server that ignores them is unsafe for Tidepack remotes, and the test suite's conformance check says so plainly.

Credentials come from the environment or AWS's usual config files and credential chain (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_DEFAULT_REGION`, `AWS_ENDPOINT`, …). Tidepack never reads credentials from `.tidepack.toml`, which snapshots capture. For a local server such as MinIO over plain HTTP, set `AWS_ENDPOINT=http://127.0.0.1:9000` and `TIDEPACK_ALLOW_HTTP=1`; a non-loopback HTTP endpoint is refused. `https://` endpoints need no opt-in.

Give each machine only the prefix it needs. A policy limited to the prefix is enough:

```json
{
  "Version": "2012-10-17",
  "Statement": [{
    "Effect": "Allow",
    "Action": ["s3:GetObject", "s3:PutObject", "s3:DeleteObject", "s3:ListBucket"],
    "Resource": ["arn:aws:s3:::my-bucket/workspaces", "arn:aws:s3:::my-bucket/workspaces/*"]
  }]
}
```

A machine that should only push can be denied `s3:DeleteObject`. Harden the bucket with **versioning** and **Object Lock** (governance mode, retention at least the 24 h gc grace period) so stolen credentials can't erase history permanently; `tidepack doctor --remote store` prints the two `aws s3api` commands that check those settings. The [S3 bucket layout](../formats/s3-layout.md) documents the full layout: packs, `.idx` index objects, sealed refs, leases.

## Push and pull

- `tidepack push [<remote>] [--ref R]` sends the ref's new snapshots (the workspace's own ref by default). The remote name may be left out when there's only one. A second push sends only what changed. Before anything is sent, the push scans what's new for credential shapes (API keys, private keys, passwords in URLs) and refuses with exit code 5 if it finds one that's not allowed; see [secret scan](../formats/secret-scan.md). Allow a path for one push with `--allow-secret <glob>`, or for good under `[secrets] allow` in `.tidepack.toml`.
- `tidepack pull [<remote>] [--ref R]` fetches the remote's snapshots and moves the local ref. It never changes the folder: run `tidepack restore main` to put the files there.
- If both machines took snapshots since they last synced, `pull` keeps this machine's line under a side ref such as `main@laptop-1` and moves `main` to the remote's. Nothing is lost; `tidepack log --all-refs` shows both. `push` refuses with "pull first" (exit code 3) when the remote is ahead.
- When another machine has taken the workspace (`tidepack take`), this machine's pushes are fenced off and kept under a side ref; see [two machines, one workspace](two-machines.md).
- A push that's interrupted (a dropped connection, a closed laptop) resumes: run it again, and what already landed isn't sent twice.

## SSH settings

Tidepack runs `ssh` with `BatchMode=yes`, so it never stops to ask anything. Your `~/.ssh/config` applies as usual (host aliases, keys, ports, jump hosts). To use a different command, set `TIDEPACK_SSH_COMMAND`, as with git's `GIT_SSH_COMMAND`:

```sh
TIDEPACK_SSH_COMMAND="ssh -i ~/.ssh/storage_key" tidepack push nas
```

Host-key checking is never turned off. The first time you use a host, `ssh devbox` once by hand and check the fingerprint.

## When something goes wrong

| Message | What to do |
|---|---|
| could not connect to devbox over ssh | Run `ssh devbox` by hand and fix what it says. |
| tidepack is not installed on devbox | Install it there, or set `--remote-bin`. |
| something on devbox prints text on login | Make your shell startup files print nothing for non-interactive shells. |
| devbox runs tidepack X with protocol P | Upgrade the older side. |
| devbox stopped responding / the connection broke | Push again; it resumes. |
| the remote's ref … was tampered with / was rolled back | Exit code 4. Nothing from that remote was kept; treat it as untrustworthy. |

To lock down a machine used only as storage, see [storage box](storage-box.md).
