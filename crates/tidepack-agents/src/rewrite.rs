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

/// Find the JSON string literal for `key` in `line` starting at `from`:
/// returns its byte span (quotes included) and decoded value. JSON string
/// bodies are scanned honouring backslash escapes, so a quote inside a
/// value cannot end the literal early.
fn string_span(line: &[u8], key: &str, from: usize) -> Option<(usize, usize, String)> {
    let needle = format!("\"{key}\"");
    let mut at = from;
    while at + needle.len() <= line.len() {
        let found = memfind(&line[at..], needle.as_bytes())? + at;
        let mut i = found + needle.len();
        while i < line.len() && matches!(line[i], b' ' | b'\t') {
            i += 1;
        }
        if line.get(i) != Some(&b':') {
            at = found + needle.len();
            continue;
        }
        i += 1;
        while i < line.len() && matches!(line[i], b' ' | b'\t') {
            i += 1;
        }
        if line.get(i) != Some(&b'"') {
            at = found + needle.len();
            continue;
        }
        let start = i;
        i += 1;
        while i < line.len() {
            match line[i] {
                b'\\' => i += 2,
                b'"' => {
                    let literal = &line[start..=i];
                    let decoded: String = serde_json::from_slice(literal).ok()?;
                    return Some((start, i + 1, decoded));
                }
                _ => i += 1,
            }
        }
        return None;
    }
    None
}

fn memfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Replace the value at `span` in `line` with the JSON encoding of `new`.
fn splice(line: &[u8], span: (usize, usize), new: &str) -> Vec<u8> {
    let encoded = serde_json::to_string(new).unwrap_or_default();
    let mut out = Vec::with_capacity(line.len() + encoded.len());
    out.extend_from_slice(&line[..span.0]);
    out.extend_from_slice(encoded.as_bytes());
    out.extend_from_slice(&line[span.1..]);
    out
}

/// Rewrite the top-level `cwd` of one Claude line when it points at or
/// under `old`. Other lines, and every other byte of this line, stay as
/// they were.
fn rewrite_claude_line(line: &[u8], old: &str, new: &str) -> Vec<u8> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
        return line.to_vec();
    };
    let Some(cwd) = value.get("cwd").and_then(|v| v.as_str()) else {
        return line.to_vec();
    };
    let Some(moved_cwd) = moved_value(cwd, old, new) else {
        return line.to_vec();
    };
    let mut from = 0;
    while let Some((lo, hi, decoded)) = string_span(line, "cwd", from) {
        if decoded == cwd {
            return splice(line, (lo, hi), &moved_cwd);
        }
        from = hi;
    }
    line.to_vec()
}

/// Rewrite one Codex line: `payload.cwd` in `session_meta` and
/// `turn_context` lines, and each matching string in
/// `payload.runtime_workspace_roots` on a `session_meta` line. Nothing
/// else is touched.
fn rewrite_codex_line(line: &[u8], old: &str, new: &str) -> Vec<u8> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
        return line.to_vec();
    };
    let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if kind != "session_meta" && kind != "turn_context" {
        return line.to_vec();
    }
    let Some(payload) = value.get("payload") else {
        return line.to_vec();
    };
    let mut out = line.to_vec();
    if let Some(cwd) = payload.get("cwd").and_then(|v| v.as_str())
        && let Some(moved_cwd) = moved_value(cwd, old, new)
    {
        let mut from = 0;
        while let Some((lo, hi, decoded)) = string_span(&out, "cwd", from) {
            if decoded == cwd {
                out = splice(&out, (lo, hi), &moved_cwd);
                break;
            }
            from = hi;
        }
    }
    if kind == "session_meta"
        && let Some(roots) = payload
            .get("runtime_workspace_roots")
            .and_then(|v| v.as_array())
    {
        for root in roots.iter().filter_map(|v| v.as_str()) {
            let Some(moved_root) = moved_value(root, old, new) else {
                continue;
            };
            let needle = serde_json::to_string(root).unwrap_or_default();
            let encoded = serde_json::to_string(&moved_root).unwrap_or_default();
            // Replace every occurrence of this exact string literal.
            let mut rebuilt = Vec::with_capacity(out.len());
            let mut rest = out.as_slice();
            while let Some(at) = memfind(rest, needle.as_bytes()) {
                rebuilt.extend_from_slice(&rest[..at]);
                rebuilt.extend_from_slice(encoded.as_bytes());
                rest = &rest[at + needle.len()..];
            }
            rebuilt.extend_from_slice(rest);
            out = rebuilt;
        }
    }
    out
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
