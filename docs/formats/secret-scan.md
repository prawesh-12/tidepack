# Secret scan

Before a push (and a handoff, which pushes), Tidepack scans the objects about to leave this machine for credential shapes. A finding that isn't allowed blocks the push with exit code 5 and sends nothing. A finding never carries the secret itself: output shows the path, the line number, the rule id, the first four characters of the match and its length.

## Rules

One pass with a regex set, then each matching rule reports its matches. Rules are checked in table order; where two rules match overlapping bytes, the earlier rule wins (so an Anthropic key reports as `anthropic-key`, not `openai-key`).

| Id | Pattern |
|---|---|
| `private-key` | `-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----` |
| `aws-access-key-id` | `\b(?:AKIA\|ASIA)[0-9A-Z]{16}\b` |
| `github-token` | `\b(?:ghp\|gho\|ghu\|ghs\|ghr)_[A-Za-z0-9]{36,}\b` |
| `github-fine-grained-pat` | `\bgithub_pat_[A-Za-z0-9_]{60,}\b` |
| `gitlab-token` | `\bglpat-[A-Za-z0-9_-]{20,}\b` |
| `slack-token` | `\bxox[abprs]-[A-Za-z0-9-]{10,}` |
| `stripe-live-key` | `\b[rs]k_live_[A-Za-z0-9]{20,}\b` |
| `anthropic-key` | `\bsk-ant-[A-Za-z0-9_-]{20,}` |
| `openai-key` | `\bsk-(?:proj-\|svcacct-)?[A-Za-z0-9_-]{32,}` |
| `google-api-key` | `\bAIza[0-9A-Za-z_-]{35}\b` |
| `npm-token` | `\bnpm_[A-Za-z0-9]{36}\b` |
| `url-credentials` | `\b[a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s@]{3,}@` |

(In a Markdown table `\|` is an escaped pipe; the pattern itself uses `|`.)

## What gets scanned

- Workspace files that are new or changed in the snapshots being pushed, compared with the snapshot the remote last had for this ref (`remote_refs`); on a first push, every file.
- Captured agent session files, always, even when unchanged since the last push: transcripts often contain the contents of files such as `.env`.
- Per file, at most the first 8 MiB. A file with a NUL byte in its first 8 KiB counts as binary and is skipped, except for `private-key`, which is checked in binary files too.
- Bytes are read through the store, so what is scanned is exactly what would be sent.

## Allow list

- `tidepack push --allow-secret <glob>` (repeatable) allows a path for one push.
- `[secrets] allow = ["test/fixtures/**", "claude/**"]` in `.tidepack.toml` allows it for every push.

An allowed finding is still reported, as a one-line note on stderr (and in `--json` as `allowed_secrets`), so nothing passes silently. Globs work as elsewhere in the config: a pattern with a `/` is anchored at the workspace root, one without matches at any depth, and `*` doesn't cross `/`.

## Output

```text
error: push blocked: 1 possible secret in files about to leave this machine
  src/config.ts:14  openai-key  sk-a… (43 chars)
hint: remove them and snap again, or allow with --allow-secret 'src/config.ts'
```

Exit code 5. With `--json`, a blocked push prints `{"blocked": true, "findings": [...], "allowed_secrets": [...]}` on stdout before exiting 5; each finding is `{"path", "path_b64", "line", "rule", "preview", "length"}` with the same redaction. A successful push's `--json` gains `allowed_secrets` (usually empty).

The scan catches accidents, not adversaries: it recognises the shapes above and nothing trickier. Everything allowed through is still stored encrypted, so a remote never sees the secret in clear either way; the scan exists because a pushed snapshot can be pulled by every machine that holds a key for the repository.
