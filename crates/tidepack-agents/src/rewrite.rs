//! Recognising agent session formats and rewriting only the recorded
//! working-folder fields. Message text is never touched: a path mentioned
//! in prose stays as it was written, and the agent copes with that.

/// One line of a Claude Code transcript: an object with string `cwd` and
/// string `sessionId` anywhere in the first 50 lines.
pub(crate) fn claude_format_known(bytes: &[u8]) -> bool {
    for line in bytes.split(|byte| *byte == b'\n').take(50) {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(line)
            && value.get("cwd").is_some_and(|v| v.is_string())
            && value.get("sessionId").is_some_and(|v| v.is_string())
        {
            return true;
        }
    }
    false
}

/// One Codex rollout: the first line is `session_meta` whose payload
/// carries a string `cwd`.
pub(crate) fn codex_format_known(bytes: &[u8]) -> bool {
    let Some(first) = bytes.split(|byte| *byte == b'\n').next() else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(first) else {
        return false;
    };
    value.get("type").and_then(|v| v.as_str()) == Some("session_meta")
        && value
            .get("payload")
            .and_then(|payload| payload.get("cwd"))
            .is_some_and(|v| v.is_string())
}

/// Whether `decoded` is `old` or lives under it.
fn under(decoded: &str, old: &str) -> bool {
    decoded == old
        || decoded
            .strip_prefix(old)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The result of rewriting `decoded` (known to be under `old`) for `new`.
fn moved(decoded: &str, old: &str, new: &str) -> String {
    format!("{new}{}", &decoded[old.len()..])
}

/// `decoded` rewritten from `old` to `new` when it names `old` or a
/// path under it — by string, or by canonical path when the strings
/// differ only in spelling (macOS `/var` vs `/private/var`).
/// `None` when `decoded` is somewhere else entirely.
fn moved_value(decoded: &str, old: &str, new: &str) -> Option<String> {
    if under(decoded, old) {
        return Some(moved(decoded, old, new));
    }
    let decoded_canonical = std::fs::canonicalize(decoded).ok()?;
    let old_canonical = std::fs::canonicalize(old).ok()?;
    let rest = decoded_canonical.strip_prefix(&old_canonical).ok()?;
    if rest.as_os_str().is_empty() {
        Some(new.to_owned())
    } else {
        Some(format!("{new}/{}", rest.to_string_lossy()))
    }
}

type Fields<'a> = std::collections::BTreeMap<String, &'a serde_json::value::RawValue>;

/// Replace only the borrowed JSON literals selected by the adapter. RawValue
/// points into the original line, preserving whitespace and all other fields.
fn rewrite_paths<'a>(
    line: &[u8],
    paths: impl IntoIterator<Item = &'a serde_json::value::RawValue>,
    old: &str,
    new: &str,
) -> Vec<u8> {
    let mut edits = Vec::new();
    for path in paths {
        let literal = path.get();
        if let Ok(decoded) = serde_json::from_str::<String>(literal)
            && let Some(moved) = moved_value(&decoded, old, new)
        {
            let start = literal.as_ptr() as usize - line.as_ptr() as usize;
            edits.push((
                start,
                literal.len(),
                serde_json::Value::String(moved).to_string(),
            ));
        }
    }
    edits.sort_unstable_by_key(|(start, _, _)| *start);
    let mut out = Vec::with_capacity(line.len());
    let mut at = 0;
    for (start, len, encoded) in edits {
        out.extend_from_slice(&line[at..start]);
        out.extend_from_slice(encoded.as_bytes());
        at = start + len;
    }
    out.extend_from_slice(&line[at..]);
    out
}

fn rewrite_claude_line(line: &[u8], old: &str, new: &str) -> Vec<u8> {
    let Ok(fields) = serde_json::from_slice::<Fields>(line) else {
        return line.to_vec();
    };
    rewrite_paths(line, fields.get("cwd").copied(), old, new)
}

fn rewrite_codex_line(line: &[u8], old: &str, new: &str) -> Vec<u8> {
    let Ok(fields) = serde_json::from_slice::<Fields>(line) else {
        return line.to_vec();
    };
    let kind = fields
        .get("type")
        .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok());
    if !matches!(kind.as_deref(), Some("session_meta" | "turn_context")) {
        return line.to_vec();
    }
    let Some(payload) = fields
        .get("payload")
        .and_then(|raw| serde_json::from_str::<Fields>(raw.get()).ok())
    else {
        return line.to_vec();
    };
    let mut paths = Vec::new();
    paths.extend(payload.get("cwd").copied());
    if kind.as_deref() == Some("session_meta")
        && let Some(raw) = payload.get("runtime_workspace_roots")
        && let Ok(roots) = serde_json::from_str::<Vec<&serde_json::value::RawValue>>(raw.get())
    {
        paths.extend(roots);
    }
    rewrite_paths(line, paths, old, new)
}

fn rewrite_lines(bytes: &[u8], rewrite: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for chunk in bytes.split_inclusive(|byte| *byte == b'\n') {
        let (line, ending) = match chunk.last() {
            Some(b'\n') => (&chunk[..chunk.len() - 1], b"\n".as_slice()),
            _ => (chunk, b"".as_slice()),
        };
        out.extend_from_slice(&rewrite(line));
        out.extend_from_slice(ending);
    }
    out
}

/// Claude Code import rewriting.
pub(crate) fn rewrite_claude(bytes: &[u8], old_ws: &[u8], new_ws: &[u8]) -> Vec<u8> {
    let old = String::from_utf8_lossy(old_ws).into_owned();
    let new = String::from_utf8_lossy(new_ws).into_owned();
    if old.is_empty() {
        return bytes.to_vec();
    }
    rewrite_lines(bytes, |line| rewrite_claude_line(line, &old, &new))
}

/// Codex import rewriting.
pub(crate) fn rewrite_codex(bytes: &[u8], old_ws: &[u8], new_ws: &[u8]) -> Vec<u8> {
    let old = String::from_utf8_lossy(old_ws).into_owned();
    let new = String::from_utf8_lossy(new_ws).into_owned();
    if old.is_empty() {
        return bytes.to_vec();
    }
    rewrite_lines(bytes, |line| rewrite_codex_line(line, &old, &new))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_only_recorded_fields() {
        let line = b"{\"type\":\"user\",\"cwd\":\"/home/alice/ws/sub\",\"message\":{\"text\":\"ran in /home/alice/ws\"}}";
        let out = rewrite_claude_line(line, "/home/alice/ws", "/home/bob/shop");
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("\"cwd\":\"/home/bob/shop/sub\""), "{text}");
        assert!(text.contains("ran in /home/alice/ws"), "prose kept: {text}");
        // A longer path that merely shares a text prefix is not under old.
        let line = b"{\"cwd\":\"/home/alice/ws-other\",\"sessionId\":\"x\"}";
        assert_eq!(
            rewrite_claude_line(line, "/home/alice/ws", "/home/bob/shop"),
            line
        );
    }
}
