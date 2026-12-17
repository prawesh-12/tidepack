# Testing

What was tested end to end, the automated suites and their latest results, and what nobody has tested yet. House rules for writing tests are in [CONTRIBUTING](../CONTRIBUTING.md#testing).

## Tested end to end

These ran with the real `tidepack` command on two real machines: a Linux laptop on a home connection, and an Ubuntu 24.04 server on AWS, with a private Amazon S3 bucket. Large uploads ran on the upload changes in `7c4d47c` and `afece57`, and using both remotes on `e848211`. The other journeys ran on `c33f6ee`, earlier the same day. Everything on AWS was deleted afterwards.

| Journey | How it was checked | Result |
|---|---|---|
| **Pair** the laptop with the server over SSH | A different expected key was tried first | Wrong key refused, right key added |
| **Hand off over SSH**, work on the server, bring it back | Compared every file's contents and mode, links, Git commits, uncommitted files and a deleted file | All matched, both ways |
| **Hand off through Amazon S3** and back | The same project, with the server allowed into that one bucket only | Work arrived, both ways |
| **Move a live Claude Code chat** to the server and back over SSH | Gave it a code word on the laptop, then asked for it on the server and again at home | It remembered both times, and the file it made on the server came home |
| **Large uploads** on a slow home line | 130 MB to S3 in one run; a 200 MB project over SSH, with the last 66 MB sent in one run after interrupted ones | Both finished, and the 200 MB file matched on the server |
| **Use the server and the bucket** for one project | Went there and back through each, then used the server again | Worked |
| **Resume work another machine still owns** | Tried from the laptop while the server had it | Refused, naming the owner |
| **Resume over unsaved edits** | Edited a file on the laptop first | The edit was kept on a side ref |
| **Lose the network during an S3 upload** | Blocked it after 61 MB, then killed the command | The bucket kept the older snapshot; running it again finished, file intact |
| **Lose the network during an SSH download** | Silenced it for 45 seconds; separately, killed the connection | The first carried on; the second left the folder as it was and finished when run again |
| **Read the bucket as an outsider** | Searched every stored object for names, file contents and chat text | Nothing readable |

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
| Two real machines | The whole journey with a real server, a real bucket and a real agent | By hand, before a release | [Below](#repeating-the-two-machine-test) |

Run the slow suite after changing garbage collection or sync, and the Docker suite after changing a transport.

## Last results

For version 0.3.0, on 2026-12-16. "Final code" is commit `e848211`.

| Check | Result | Code |
|---|---|---|
| Format, lint | Passed | Final code |
| Ordinary, Linux | 390 passed, 8 left to the slow and Docker suites | Final code |
| Crash, Linux | 35 passed, 3 skipped | Final code |
| Slow | 390 passed with the long cases on, plus the 6 big or concurrent tests | Final code |
| Docker | Both passed: OpenSSH, and MinIO including a 600 KB/s line | Final code |
| Licences and security advisories | Passed | Final code |
| Ordinary and crash, macOS | Passed | `26bd451`, same program code as the final code |
| Compatibility with v0.2.0 | Passed | Final code |
| Fuzzing | 102 million inputs over six targets, two minutes each, no crash | `d02e258` |
| Power loss | 400 simulated power cuts in two runs, the second with later cuts. All 174 snapshots confirmed during the rounds survived | `26bd451`, same program code as the final code |

A code review of encryption, pairing, handoff, restore and remote input at `d02e258` found no way in. An AI agent did it, so it doesn't replace the outside review planned before 1.0 ([security](security.md)).

## Repeating the two-machine test

1. Install the same `tidepack` version on both machines, and make sure `ssh HOST` works without a prompt.
2. In a throwaway project on the laptop, run `tidepack init`, then `tidepack pair HOST --ssh HOST`.
3. Start a short agent chat in that folder and give it a word to remember.
4. Run `tidepack handoff HOST`, then the command it prints, on the server.
5. Continue the chat there. Ask for the word, and have it create a file.
6. Run `tidepack handoff --here` on the server, then `tidepack resume ID` on the laptop.
7. Continue the chat again, and run `tidepack verify`.
8. Do it once more through an `s3://` remote, with a file of at least 200 MB, and cut the network partway.

## Plugin checks

| Host | Version checked | Package check | Live skill turn |
|---|---|---|---|
| Claude Code | 2.1.346 (package), 2.1.347 (live) | `claude plugin validate` passes (author/icon warnings only); the two skills of that release listed as provided | Run in a workspace on Linux, two machines over SSH. Asked "can i close my laptop?", the model loaded `status` by itself and answered no while work was unsaved. `/tidepack:handoff devbox` printed the prepare command and did not run it. The same conversation then continued on the second machine |
| Claude Code | 2.1.351 | `claude plugin validate .` passes (warnings only). `claude plugin install tidepack --marketplace <checkout>` installs `tidepack@tidepack` with the skills handoff, setup, status, undo, in a disposable `CLAUDE_CONFIG_DIR` | Not run for setup and undo |
| Codex | 0.178.0 | `codex plugin marketplace add <checkout>` reads `.agents/plugins/marketplace.json`; `codex plugin add tidepack@tidepack` installs 0.3.0; `codex debug prompt-input` lists only the status skill, so setup, undo and handoff stay explicit-only. Disposable `CODEX_HOME` | Not run: no credentials in the disposable home |
| Codex | 0.177.4 | Merge into the personal marketplace (see Install; the marketplace's own name is used for add/remove, `local` or custom) verified in disposable homes: `codex plugin add tidepack@<name>` installs, `plugin list` shows installed/enabled 0.3.0, replace-folder + re-add updates, `codex plugin remove` removes, and unrelated pre-existing entries survive; model-visible prompt lists the status skill and hides the explicit handoff skill | Pending: a disposable `CODEX_HOME` has no credentials (none were copied), so no live turn was run |

Still pending until someone runs them with an authenticated profile: the Claude status skill outside a workspace, every live Codex turn, and the Codex `/hooks` trust review. The package checks above are from clean profiles.

## Not tested yet

- **Codex, live.** Its session files are covered by tests with recorded sessions, but no logged-in Codex chat has moved between machines.
- **A live chat through S3.** The real chat moved over SSH only. S3 carried a recorded one.
- **macOS as one of the two machines.** The test suites run there; the real journey hasn't.
- **Cloudflare R2.** S3 was tested with Amazon and MinIO.
- **The plugin skills in a live chat**, for both agents ([status](#plugin-checks)).
- **The full release workflow with its pinned tools.** It runs for the first time on the next release tag.
- **An outside review of the cryptography.**

## Keeping this page true

Update the results when a release is prepared, or when a suite is rerun on newer code. Say which commit ran, and never carry a result over to code it didn't run on.
