# Testing

What is tested, how to run it, what the last full run showed, and what nobody has tested yet. House rules for writing tests are in [CONTRIBUTING](../CONTRIBUTING.md#testing).

## The suites

| Suite | What it proves | When it runs | Command |
|---|---|---|---|
| Ordinary | Every command, format and sync rule, on a temporary store | Every pull request, on Linux and macOS | `cargo nextest run --workspace` |
| Crash | Killing `tidepack` at every write point loses no confirmed snapshot ([ADR 0018](adr/0018-crash-testing-failpoints-and-lazyfs.md)) | Every pull request, on Linux and macOS | `cargo nextest run -p tidepack-e2e --features failpoints` |
| Slow | The same rules with big files, thousands of random cases and many machines at once | Weekly, on Linux | `.github/scripts/test-suite.sh slow` |
| Docker | Real OpenSSH and a real S3 server (MinIO), over a network that is slow and breaks | Weekly, on Linux | `.github/scripts/test-suite.sh docker` |
| Power loss | A confirmed snapshot survives losing every unsynced write | Weekly, on Linux | [`tests/lazyfs/run.sh`](../tests/lazyfs/README.md) |
| Compatibility | This version and an older one read each other's stores and talk to each other | By hand, before a release | `.github/scripts/compat-check.sh OLD NEW` |
| Fuzzing | Random bytes never crash the decoders of untrusted data | By hand ([ADR 0017](adr/0017-release-supply-chain.md)) | `cargo +nightly fuzz run TARGET` |
| Two real machines | The whole journey with a real server, a real bucket and a real agent | By hand, before a release | [Below](#two-real-machines) |

Run the slow suite after changing garbage collection or sync, and the Docker suite after changing a transport.

## Last results

For version 0.3.0, on 2026-12-16. "Final code" is commit `e848211`, which has all the fixes listed below.

| Check | Result | Code |
|---|---|---|
| Format, lint | Passed | Final code |
| Ordinary, Linux | 390 passed, 8 left to the slow and Docker suites | Final code |
| Crash, Linux | 35 passed, 3 skipped | Final code |
| Slow | 390 passed with the long cases on, plus the 6 big or concurrent tests | Final code |
| Docker | Both passed: OpenSSH, and MinIO including a 600 KB/s line | Final code |
| Two real machines | Passed, after three fixes | Final code |
| Licences and security advisories | Passed | Final code |
| Ordinary and crash, macOS | Passed | `c33f6ee`, before the three fixes |
| Compatibility with v0.2.0 | Passed | Final code |
| Fuzzing | 102 million inputs over six targets, two minutes each, no crash | `d02e258` |
| Power loss | Passed on 2026-12-12 | `fd06e23` (v0.2.0); not yet run on 0.3.0 |

A code review of encryption, pairing, handoff, restore and remote input at `d02e258` found no way in. An AI agent did it, so it doesn't replace the outside review planned before 1.0 ([security](security.md)).

## Two real machines

A Linux laptop on a home connection (uploads of about 0.6 to 1.2 MB/s), a small Ubuntu 24.04 server on AWS, and a private Amazon S3 bucket. The server could reach only that bucket. The server's SSH key was checked through AWS before the first connection. Everything was deleted afterwards.

### What worked

| Case | Result |
|---|---|
| Pair with the server | The reader was added. A different expected key was refused and nothing was added |
| Laptop to server and back over SSH | File contents, modes, links, Git commits, uncommitted files and a deleted file all matched |
| The same journey through S3 | Matched, with the server using credentials for that one bucket |
| Resume while the server still owns the work | Refused (exit 3), naming the owner |
| Laptop file edited before resuming | The edit was kept on a side ref |
| A real Claude Code chat (2.1.347 and 2.1.348), over SSH | Given a code word on the laptop, it recalled the word on the server, created a file there, and recalled both back on the laptop |
| S3 upload cut off after 61 MB, then killed | The bucket kept the older snapshot; running the command again sent a 400 MB file that arrived intact |
| SSH network silent for 45 seconds during a download | The download carried on and finished |
| SSH connection killed during a download | The folder was left as it was; running the command again finished |
| What the bucket can read | A search of every stored object for names, file contents and chat text found nothing |

### What broke, and the fixes

| Problem | Cause | Fix |
|---|---|---|
| A 200 MB handoff over SSH failed every time with "stopped responding" | A two-minute limit counted from when each piece was queued, even while data was moving | `7c4d47c`: the limit counts only time in which nothing moves |
| A 130 MB push to S3 failed after 34 seconds | The S3 library allows 30 seconds for a whole request, upload included | `afece57`: requests that carry pack bytes get 15 minutes |
| Using the server and the bucket for one project made the laptop report the server as tampered with | Syncing with the bucket lowered the ownership counter in the server's own store | `e848211`: a sync never lowers it ([ADR 0029](adr/0029-a-store-never-lowers-its-own-fence.md)) |

Each fix has a test that fails without it. All three cases were then repeated on the same server and bucket, and passed: the S3 push took 117 seconds and the SSH handoff finished. The project whose counter had already been lowered worked again after its next handoff.

### Repeating it

1. Install the same `tidepack` version on both machines, and make sure `ssh HOST` works without a prompt.
2. In a throwaway project on the laptop, run `tidepack init`, then `tidepack pair HOST --ssh HOST`.
3. Start a short agent chat in that folder and give it a word to remember.
4. Run `tidepack handoff HOST`, then the command it prints, on the server.
5. Continue the chat there. Ask for the word, and have it create a file.
6. Run `tidepack handoff --here` on the server, then `tidepack resume ID` on the laptop.
7. Continue the chat again, and run `tidepack verify`.
8. Do it once more through an `s3://` remote, with a file of at least 200 MB, and cut the network partway.

## Not tested yet

- **Codex, live.** Its session files are covered by tests with recorded sessions, but no logged-in Codex chat has moved between machines.
- **A live chat through S3.** The real chat moved over SSH only. S3 carried a recorded one.
- **macOS as one of the two machines.** The test suites run there; the real journey hasn't.
- **Cloudflare R2.** S3 was tested with Amazon and MinIO.
- **The plugin skills in a live chat**, for both agents ([status](guides/claude-code-and-codex.md#version-support-matrix)).
- **The full release workflow with its pinned tools.** It runs for the first time on the next release tag.
- **An outside review of the cryptography.**

## Keeping this page true

Update the results when a release is prepared, or when a suite is rerun on newer code. Say which commit ran, and never carry a result over to code it didn't run on.
