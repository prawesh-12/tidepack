# Remotes: push and pull over SSH, to a folder, or to a bucket

A remote is another place that holds a copy of the workspace's snapshots: another machine, a backup disk, or an S3 bucket. A remote only ever holds encrypted data. It can't read your files, their names, or your ref names. See [security](../security.md).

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
| `ssh://devbox` | The devbox's own Tidepack store (its `~/.local/share/tidepack`), so the devbox can use the workspace directly |
| `ssh://me@devbox:2222/srv/tidepack` | A chosen folder on the devbox. `/~/stores` means `stores` in your home folder there. |
| `file:///mnt/backup/tidepack` | A folder on this machine, such as a mounted backup disk |
| `s3://my-bucket/shop-api` | An S3-compatible bucket and a folder in it, one per project, such as AWS S3, Cloudflare R2, or MinIO |

The scp form `devbox:/srv/x` isn't accepted. Write `ssh://devbox/srv/x`.

Manage remotes with `tidepack remote list` and `tidepack remote remove NAME`. Removing a remote deletes nothing on it. Remotes are listed in `.tidepack.toml`. When adding or removing one (or `pair`) is the only change since the last snapshot, Tidepack saves that edit as a snapshot of its own, so the next `push` sends it. If other files changed too, it is saved with them on the next turn or `snap`.

## SSH remotes

An `ssh://` remote needs nothing beyond SSH. Like Git, `push` runs `tidepack serve --stdio` on the other machine, so Tidepack must be installed there. Tidepack finds it on that machine's `PATH` or in the usual install folders (`~/.cargo/bin`, `~/.local/bin`, Homebrew, `/usr/local/bin`). If it is somewhere else, say where:

```sh
tidepack remote add devbox ssh://devbox --remote-bin /home/me/.cargo/bin/tidepack
```

### SSH settings

- Tidepack runs `ssh` with `BatchMode=yes`, so it never stops to ask anything.
- Your `~/.ssh/config` applies as usual: host aliases, keys, ports, and jump hosts.
- Host-key checking is never turned off. The first time you use a host, run `ssh devbox` once by hand and check the fingerprint.
- To use another SSH command, set `TIDEPACK_SSH_COMMAND`, as with Git's `GIT_SSH_COMMAND`:

  ```sh
  TIDEPACK_SSH_COMMAND="ssh -i ~/.ssh/storage_key" tidepack push nas
  ```

To lock down a machine used only for storage, see [storage box](storage-box.md).

## Bucket remotes (`s3://`)

```sh
tidepack remote add store s3://my-bucket/shop-api
tidepack push store
```

A bucket folder (the prefix) holds one project. Give each project its own, such as `s3://my-bucket/shop-api` and `s3://my-bucket/web-app`. Pushing a second project to a folder that holds another one is refused.

No Tidepack runs anywhere for a bucket remote. Your machine talks to the storage service's S3 API directly, over HTTPS.

**Two machines can't overwrite each other.** Ref updates are conditional writes (`If-Match` and `If-None-Match`). When two machines push at once, exactly one wins, and the other gets a conflict. The bucket must support those headers. AWS S3 and Cloudflare R2 do. A server that ignores them is unsafe for Tidepack remotes, and the test suite's conformance check says so.

### Credentials

Tidepack looks for credentials in this order:

1. `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` (and `AWS_SESSION_TOKEN`) in the environment, or a web identity or container credential variable.
2. The AWS CLI, if it is installed: whatever `aws configure`, `aws login` or `aws sso login` set up, for the profile in `AWS_PROFILE` or the default one. Tidepack runs `aws configure export-credentials` and reads the keys from its output.
3. The EC2 instance role, on an EC2 machine.

The region comes from `AWS_REGION` or `AWS_DEFAULT_REGION` when set. Otherwise Tidepack asks S3 where the bucket is. Check what a machine will use with `aws sts get-caller-identity`.

Tidepack never reads credentials from `.tidepack.toml`, because snapshots capture that file.

For a local server such as MinIO over plain HTTP, set `AWS_ENDPOINT=http://127.0.0.1:9000` and `TIDEPACK_ALLOW_HTTP=1`. Plain HTTP to any other address is refused. `https://` endpoints need no extra setting.

### Access policy

Give each machine only the project folders it needs. For `s3://my-bucket/shop-api`:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": "s3:ListBucket",
      "Resource": "arn:aws:s3:::my-bucket",
      "Condition": { "StringLike": { "s3:prefix": ["shop-api", "shop-api/*"] } }
    },
    {
      "Effect": "Allow",
      "Action": ["s3:GetObject", "s3:PutObject", "s3:DeleteObject"],
      "Resource": "arn:aws:s3:::my-bucket/shop-api/*"
    }
  ]
}
```

Listing is a bucket action, so it names the bucket and limits the folder with a condition. Tidepack was tested with exactly this policy on an EC2 instance role: everything works inside `shop-api`, and any other folder is refused.

A machine that should only push can be denied `s3:DeleteObject`.

### Harden the bucket

Turn on **versioning** and **Object Lock**, in governance mode with a retention of at least 24 hours, the cleanup grace period. Then stolen credentials can't erase your history for good. `tidepack doctor --remote store` prints the two `aws s3api` commands that check both settings.

The [S3 bucket layout](../formats/s3-layout.md) describes the original layout and the coordinated layout used for new repositories.

## Push and pull

| Command | What it does |
|---|---|
| `tidepack push [REMOTE] [--ref REF]` | Sends the ref's new snapshots. The default ref is the workspace's own. You can leave out the remote name when there is only one. |
| `tidepack pull [REMOTE] [--ref REF]` | Fetches the remote's snapshots and moves the local ref. It never changes the folder. Run `tidepack restore main` to put the files there. |

- **A second push sends only what changed.**
- **An interrupted push continues.** If the connection drops or you close the laptop, run it again. What already arrived isn't sent twice.
- **Pushes stop on secrets.** Before anything is sent, `push` scans the new data for credentials, such as API keys, private keys, and passwords in URLs. If it finds one that isn't allowed, it sends nothing and exits with code 5. Allow a path for one push with `--allow-secret <glob>`, or for good under `[secrets] allow` in `.tidepack.toml`. See [secret scan](../formats/secret-scan.md).
- **Nothing is lost when both machines saved work.** `pull` keeps this machine's line under a separate ref such as `main@laptop-1` and moves `main` to the remote's line. `tidepack log --all-refs` shows both. `push` refuses with "pull first" (exit code 3) when the remote is ahead.
- **Ownership is respected.** When another machine has taken the workspace with `tidepack take`, this machine's pushes are kept under a separate ref. See [two machines, one workspace](two-machines.md).

## When something goes wrong

| Message | What to do |
|---|---|
| `could not connect to devbox over ssh` | Run `ssh devbox` by hand and fix what it reports. |
| `tidepack is not installed on devbox` | Install it there, or set `--remote-bin`. |
| `something on devbox prints text on login` | Make the shell startup files on the devbox print nothing for non-interactive shells. |
| `devbox runs tidepack X with protocol P` | Upgrade the older side. |
| `devbox stopped responding` or `the connection broke` | Push again. It continues where it stopped. |
| `the remote's ref … was tampered with` or `was rolled back` | Exit code 4. Nothing from that remote was kept. Stop trusting that remote. |

## Advanced: move a layout 1 bucket remote

Buckets first used by an older Tidepack use layout 1. They still support push, pull, ownership changes, resume, and cleanup dry runs. Current clients need layout 2 for destructive cleanup and for deleting a repository. Older clients can still write layout 1 directly.

If the first push to a layout 1 bucket stopped after it created the config but before it uploaded the key files, run `tidepack push SOURCE` again from the original checkout. That restores the wrapped keys and publishes the ref in layout 1. A machine that has only that incomplete remote can't rebuild the missing keys. In layout 2, the first config includes all wrapped keys in one write, and a source push can publish a ref after an interrupted setup.

To copy a layout 1 bucket to a new layout 2 prefix:

1. Choose an empty destination prefix outside the prefix that any old cleanup process can reach. Use a separate bucket if the old repository is at the bucket root. Limit the old credentials to the source.
2. Stop writers on the source for the final copy. From a checkout with the keys, list the source refs with `tidepack refs SOURCE --json`. Pull each ref, and check that its local snapshot id matches the source head.
3. Add the destination with `tidepack remote add DEST s3://bucket/prefix`. From an upgraded client, run `tidepack push DEST --ref REF` for each ref. The first client to set up the prefix chooses the layout, so keep older clients away from the destination, even during setup.
4. Check every destination head id against the source. In a fresh checkout with the keys, pull and restore from the destination before you switch writers over. The destination has its own ref versions, leases, and rollback history. Keep the source for history outside the copied refs.
5. Layout 1 has no online way to retire a bucket. To retire the source, the storage administrator must shut out and drain **all** source writers and cleanup processes, including requests already sent. Keep the source if you can't be sure of that, or of exactly which objects it owns.

On file and SSH remotes, upgrade every serving program that can reach the same store. Stop old server processes before you allow cleanup to run at the same time, including processes started from another path to the same folder.
