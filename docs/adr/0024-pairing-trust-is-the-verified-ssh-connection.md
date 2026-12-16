# 0024. Pairing trust is the verified SSH connection

- **Status:** Accepted
- **Date:** 2026-12-14

## Context

Enrolling a new reader means wrapping the repository master key for that reader's public recipient. A mistake — enrolling an attacker's key, or the wrong machine's key — grants decryption of every snapshot sent before and after. The manual flow has the user copy a 1,959-character post-quantum recipient from one terminal to another, which fails in the opposite direction: people cannot reliably transcribe it, so it arrives late, wrong, or not at all.

OpenSSH already gives this machine a verified channel to a named host: the host key is checked against `known_hosts` before any password or agent authentication, interactive prompts are disabled with `BatchMode=yes`, and unknown-host handling stays outside Tidepack. The question is what proof beyond that channel a pairing prompt should demand.

## Options considered

| Option | For | Against |
|---|---|---|
| Full recipient comparison (show both strings, require equality) | Independent of the channel | Nobody compares 1,959 characters by eye; a prefix check would be theatre, and inventing a fingerprint scheme is home-made cryptography |
| Trust the verified SSH login, show a recognisable form | The host key and the user's own login authentication already prove which machine answered; the prompt exists to catch user error (wrong host, wrong workspace), which a labelled short form plus host and workspace names does well | A compromised SSH account or host yields its recipient — but that account is exactly what the user already trusts with a shell |
| Out-of-band fingerprint from a second channel | Strongest | No second channel exists in the guided flow; adds setup the feature exists to remove |

## Decision

The trust anchor for pairing is the SSH connection the user already verified (known host key plus their login). Tidepack adds no fingerprint scheme and never weakens host-key checking. The confirmation prompt shows the recipient in a recognisable shortened form, labelled "for recognition only, not a security check", together with the host, the workspace, and what enrolling a reader grants (every snapshot, past and future, including session transcripts; removal does not revoke that access). Non-interactive enrollment instead requires `--expect-recipient` carrying the full recipient obtained independently, compared as a canonical full string — never fed back from the same lookup it approves.

The lookup itself is a fixed remote command, `tidepack key show --json`, chosen on this command line (`--remote-bin` on `pair`), never from the workspace config: a restored workspace must not choose what runs on the far side during pairing. A storage endpoint whose SSH key is forced to `serve` cannot answer it and stays unpaired; manual `key add` remains the path for offline and storage-only cases.

## Consequences

- What gets easier: pairing is one reviewed action on an already-trusted connection, with no transcription.
- What gets harder: the prompt must carry the consequences honestly — enrolling a reader grants historical access, and removing the key later does not take it back (only `rekey` rotates history away from a removed reader).
- What would make us revisit this: pairing over a channel weaker than a verified SSH login, or a second independent channel becoming part of the guided flow.
