//! Replaces personal data in imported legacy rows with a redaction marker:
//! personal email addresses, absolute paths under a home or server root,
//! and private hostnames and addresses.
//!
//! The rules are those of the leak scan's line detector in xtask, written
//! out by hand because this crate has no regular expression engine; the
//! two copies must change together. The machine-local hostname deny list
//! of the leak scan is not applied: it lives in the environment of the
//! machine that runs the scan, not in the imported rows.

use std::ops::Range;

use serde_json::Value;

/// The text that replaces each finding; it matches no rule itself.
pub const REDACTED: &str = "[redacted]";

/// The no-reply co-author addresses commit trailers carry.
const BOT_CO_AUTHORS: [&str; 2] = ["noreply@anthropic.com", "noreply@openai.com"];

/// Second-level domains reserved for documentation (RFC 2606).
const RESERVED_DOMAINS: [&str; 3] = ["example.com", "example.org", "example.net"];

/// Top-level domains reserved for testing and documentation (RFC 2606, RFC
/// 6761).
const RESERVED_TLDS: [&str; 4] = ["example", "invalid", "test", "localhost"];

/// The folders whose children are a person's or a machine's own folders.
const PATH_ROOTS: [&str; 4] = ["home", "Users", "srv", "mnt"];

/// The private name suffixes, in lowercase: local, lan, internal,
/// home.arpa and the Tailscale tailnet suffix.
const PRIVATE_SUFFIXES: [&str; 5] = ["local", "lan", "internal", "home.arpa", "ts.net"];

/// Returns `text` with every finding replaced by [`REDACTED`]; a text with
/// no finding comes back unchanged.
#[must_use]
pub fn scrub_text(text: &str) -> String {
    let mut spans = findings(text);
    if spans.is_empty() {
        return text.to_owned();
    }
    spans.sort_by_key(|span| (span.start, span.end));
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for span in spans {
        if span.end <= at {
            continue;
        }
        if span.start >= at {
            out.push_str(&text[at..span.start]);
            out.push_str(REDACTED);
        }
        at = span.end;
    }
    out.push_str(&text[at..]);
    out
}

/// Scrubs every string of `value` in place, object keys included.
pub fn scrub_value(value: &mut Value) {
    match value {
        Value::String(text) => *text = scrub_text(text),
        Value::Array(items) => items.iter_mut().for_each(scrub_value),
        Value::Object(map) => {
            let entries = std::mem::take(map);
            for (key, mut item) in entries {
                scrub_value(&mut item);
                map.insert(scrub_text(&key), item);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// The byte ranges of every finding in `text`; ranges may overlap. Each
/// range starts and ends on an ASCII byte, so it falls on character
/// boundaries.
fn findings(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    spans.extend(emails(bytes));
    spans.extend(unix_paths(bytes));
    spans.extend(windows_paths(bytes));
    spans.extend(private_names(bytes));
    spans.extend(private_ipv4(bytes));
    spans
}

/// A word character as a regular expression's `\b` sees it; a non-ASCII
/// byte is part of a letter.
const fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

const fn is_local_part(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'%' | b'+' | b'-')
}

const fn is_label(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-'
}

/// The end of the run of bytes from `start` that `class` accepts.
fn run_end(bytes: &[u8], start: usize, class: impl Fn(u8) -> bool) -> usize {
    bytes[start..]
        .iter()
        .position(|byte| !class(*byte))
        .map_or(bytes.len(), |offset| start + offset)
}

/// The start of each label of the dotted name at `start`: a label is a run
/// of letters, digits and hyphens that begins and ends with a letter or
/// digit and is followed by a dot. The first entry is `start`, and each
/// later one follows a label's dot; the last one starts what follows the
/// last label.
fn label_starts(bytes: &[u8], start: usize) -> Vec<usize> {
    let mut starts = vec![start];
    let mut at = start;
    loop {
        let end = run_end(bytes, at, is_label);
        let valid = end > at
            && bytes[at].is_ascii_alphanumeric()
            && bytes[end - 1].is_ascii_alphanumeric()
            && bytes.get(end) == Some(&b'.');
        if !valid {
            return starts;
        }
        at = end + 1;
        starts.push(at);
    }
}

/// Personal addresses: a local part, `@`, labels and a top-level domain of
/// 2 to 63 letters at a word end, unless the address is a GitHub noreply
/// identity or a bot co-author, or its domain is reserved.
fn emails(bytes: &[u8]) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    for (at, _) in bytes.iter().enumerate().filter(|(_, byte)| **byte == b'@') {
        let start = bytes[..at]
            .iter()
            .rposition(|byte| !is_local_part(*byte))
            .map_or(0, |index| index + 1);
        if start == at {
            continue;
        }
        let starts = label_starts(bytes, at + 1);
        let end = starts.iter().skip(1).rev().find_map(|&tld| {
            let end = run_end(bytes, tld, |byte| byte.is_ascii_alphabetic());
            ((2..=63).contains(&(end - tld)) && bytes.get(end).is_none_or(|b| !is_word(*b)))
                .then_some(end)
        });
        let Some(end) = end else {
            continue;
        };
        let address = String::from_utf8_lossy(&bytes[start..end]).to_ascii_lowercase();
        let domain = &address[at + 1 - start..];
        if !(is_noreply_identity(&address)
            || BOT_CO_AUTHORS.contains(&address.as_str())
            || is_reserved_domain(domain))
        {
            spans.push(start..end);
        }
    }
    spans
}

/// The identity allow-list of the CI identity step: a GitHub users-noreply
/// address, or the bare GitHub noreply address. The `[bot]` form never
/// reaches here, as a bracket ends the local part.
fn is_noreply_identity(address: &str) -> bool {
    if address == "noreply@github.com" {
        return true;
    }
    address
        .strip_suffix("@users.noreply.github.com")
        .and_then(|local| local.split_once('+'))
        .is_some_and(|(id, login)| {
            !id.is_empty()
                && id.bytes().all(|byte| byte.is_ascii_digit())
                && !login.is_empty()
                && login.bytes().all(is_label)
        })
}

/// Whether `domain`, in lowercase, is a reserved documentation or test
/// domain or lies under one.
fn is_reserved_domain(domain: &str) -> bool {
    RESERVED_DOMAINS
        .iter()
        .any(|reserved| domain == *reserved || domain.ends_with(&format!(".{reserved}")))
        || domain
            .rsplit('.')
            .next()
            .is_some_and(|tld| RESERVED_TLDS.contains(&tld))
}

/// The end of the path that starts at `start`: it runs to the first blank,
/// quote or closing bracket, or to a comma or semicolon.
fn path_end(bytes: &[u8], start: usize) -> usize {
    run_end(bytes, start, |byte| {
        !byte.is_ascii_whitespace()
            && !matches!(
                byte,
                b'"' | b'\'' | b'`' | b'<' | b'>' | b'|' | b',' | b';' | b')' | b']' | b'}'
            )
    })
}

/// Absolute paths under a home, Users, srv or mnt root, from the slash to
/// the path's end. The byte before the slash must not continue a word or a
/// relative path, so a nested `srv` folder or a URL path segment is not a
/// root.
fn unix_paths(bytes: &[u8]) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    for (at, _) in bytes.iter().enumerate().filter(|(_, byte)| **byte == b'/') {
        let free = at == 0
            || !(bytes[at - 1].is_ascii_alphanumeric()
                || matches!(bytes[at - 1], b'_' | b'.' | b'~' | b'-'));
        let rooted = PATH_ROOTS.iter().any(|root| {
            let rest = &bytes[at + 1..];
            rest.starts_with(root.as_bytes())
                && rest.get(root.len()) == Some(&b'/')
                && rest
                    .get(root.len() + 1)
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(byte))
        });
        if free && rooted {
            spans.push(at..path_end(bytes, at));
        }
    }
    spans
}

/// The length of a Windows separator at `at`: one or two backslashes, or
/// one slash.
fn windows_separator(bytes: &[u8], at: usize) -> Option<usize> {
    match (bytes.get(at), bytes.get(at + 1)) {
        (Some(b'\\'), Some(b'\\')) => Some(2),
        (Some(b'\\' | b'/'), _) => Some(1),
        _ => None,
    }
}

/// Windows paths under a drive's Users folder, with plain, doubled or
/// forward separators, from the drive letter to the path's end.
fn windows_paths(bytes: &[u8]) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    for at in 0..bytes.len() {
        let free = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        if !free || !bytes[at].is_ascii_alphabetic() || bytes.get(at + 1) != Some(&b':') {
            continue;
        }
        let Some(first) = windows_separator(bytes, at + 2) else {
            continue;
        };
        let folder = at + 2 + first;
        let named = bytes
            .get(folder..folder + 5)
            .is_some_and(|name| name.eq_ignore_ascii_case(b"users"));
        let Some(second) = named
            .then(|| windows_separator(bytes, folder + 5))
            .flatten()
        else {
            continue;
        };
        let child = folder + 5 + second;
        if bytes
            .get(child)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(byte))
        {
            spans.push(at..path_end(bytes, at));
        }
    }
    spans
}

/// Whether the byte at `end`, after a private name, ends the name: the end
/// of the text, a byte that continues no name, call or file name, or a dot
/// that ends a sentence.
fn ends_name(bytes: &[u8], end: usize) -> bool {
    let continues = |byte: u8| byte.is_ascii_alphanumeric() || b"_(.-".contains(&byte);
    match bytes.get(end) {
        None => true,
        Some(b'.') => bytes
            .get(end + 1)
            .is_none_or(|byte| !(byte.is_ascii_alphanumeric() || b"_-".contains(byte))),
        Some(byte) => !continues(*byte),
    }
}

/// Names under a private suffix, as many labels as precede it. A following
/// word character or `(` means a longer name or a method call, and a
/// following dot and word character a further label or a file extension,
/// as in `settings.local.json`.
fn private_names(bytes: &[u8]) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let free = at == 0 || !is_label(bytes[at - 1]);
        let found = free.then(|| label_starts(bytes, at)).and_then(|starts| {
            starts.iter().skip(1).rev().find_map(|&suffix| {
                PRIVATE_SUFFIXES.iter().find_map(|name| {
                    let end = suffix + name.len();
                    (bytes
                        .get(suffix..end)
                        .is_some_and(|text| text.eq_ignore_ascii_case(name.as_bytes()))
                        && ends_name(bytes, end))
                    .then_some(end)
                })
            })
        });
        match found {
            Some(end) => {
                spans.push(at..end);
                at = end;
            }
            None => at += 1,
        }
    }
    spans
}

/// IPv4 addresses in the RFC 1918 private and RFC 6598 shared ranges: a
/// maximal run of dot-separated numbers is one only when it has four parts
/// that each fit in a byte, so a version is not.
fn private_ipv4(bytes: &[u8]) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if !bytes[at].is_ascii_digit() {
            at += 1;
            continue;
        }
        let mut end = run_end(bytes, at, |byte| byte.is_ascii_digit());
        while bytes.get(end) == Some(&b'.') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit) {
            end = run_end(bytes, end + 1, |byte| byte.is_ascii_digit());
        }
        let run = String::from_utf8_lossy(&bytes[at..end]);
        let octets: Vec<Option<u8>> = run.split('.').map(|part| part.parse().ok()).collect();
        let private = match octets.as_slice() {
            [Some(a), Some(b), Some(_), Some(_)] => {
                *a == 10
                    || (*a == 172 && (16..=31).contains(b))
                    || (*a == 192 && *b == 168)
                    || (*a == 100 && (64..=127).contains(b))
            }
            _ => false,
        };
        if private {
            spans.push(at..end);
        }
        at = end;
    }
    spans
}

#[cfg(test)]
mod tests {
    use eawf_layout::Repo;

    use super::*;

    /// Joins parts so no source line of this module reads as a leak.
    fn joined(parts: &[&str]) -> String {
        parts.concat()
    }

    fn scrubbed(parts: &[&str]) -> String {
        scrub_text(&joined(parts))
    }

    #[test]
    fn scrub_replaces_a_personal_address_but_not_reserved_or_noreply_ones() {
        assert_eq!(
            scrubbed(&["by a.person", "@", "mail-box.co."]),
            "by [redacted]."
        );
        assert_eq!(scrubbed(&["x", "@", "host.co.uk"]), "[redacted]");
        for quiet in [
            "eawf@0.1.0",
            "@scope/package@1.2.3",
            "user@localhost",
            "@ alone",
            "noreply@anthropic.com",
            "noreply@github.com",
            "12345+fixture@users.noreply.github.com",
        ] {
            assert_eq!(scrub_text(quiet), quiet);
        }
        for domain in ["example.com", "ci.example.org", "build.example", "box.test"] {
            let line = joined(&["someone", "@", domain]);
            assert_eq!(scrub_text(&line), line);
        }
        assert_eq!(scrubbed(&["someone", "@", "notexample.com"]), REDACTED);
    }

    #[test]
    fn scrub_replaces_home_and_server_paths_to_their_end() {
        for root in ["home", "Users", "srv", "mnt"] {
            assert_eq!(
                scrubbed(&["cwd=\"/", root, "/alice/eawf\" next"]),
                "cwd=\"[redacted]\" next",
                "{root}"
            );
        }
        assert_eq!(
            scrubbed(&["file:///", "home/a/b, c"]),
            "file://[redacted], c"
        );
        for windows in [
            joined(&["C:", r"\Users\alice\x y"]),
            joined(&["D:", r"\\users\\alice y"]),
            joined(&["c:/", "Users/alice y"]),
        ] {
            assert_eq!(scrub_text(&windows), "[redacted] y", "{windows}");
        }
        for quiet in [
            joined(&["/usr/", "srv/data"]),
            joined(&["host/", "srv/data"]),
            joined(&["./", "home/alice"]),
            joined(&["~/", "srv/x"]),
            joined(&["/", "home/"]),
            joined(&["/", "homes/alice"]),
            joined(&["C:", r"\Program Files\x"]),
        ] {
            assert_eq!(scrub_text(&quiet), quiet);
        }
    }

    #[test]
    fn scrub_replaces_private_names_and_addresses_only() {
        for suffix in ["local", "lan", "internal", "home.arpa", "ts.net", "LOCAL"] {
            assert_eq!(
                scrubbed(&["ssh box-1.", suffix, " now"]),
                "ssh [redacted] now",
                "{suffix}"
            );
        }
        assert_eq!(scrubbed(&["ssh box.", "local."]), "ssh [redacted].");
        for quiet in [
            joined(&["dev.", "localhost"]),
            joined(&["state.", "internal()"]),
            joined(&[Repo::LOCAL_DIR_REL, "research"]),
            joined(&["settings.", "local.json"]),
            "local".to_owned(),
        ] {
            assert_eq!(scrub_text(&quiet), quiet);
        }
        let ip = |octets: [u16; 4]| octets.map(|octet| octet.to_string()).join(".");
        for inside in [
            [10, 0, 0, 1],
            [172, 31, 255, 255],
            [192, 168, 1, 1],
            [100, 64, 0, 1],
        ] {
            assert_eq!(scrub_text(&ip(inside)), REDACTED, "{inside:?}");
        }
        for outside in [[172, 15, 0, 1], [8, 8, 8, 8], [10, 0, 0, 256]] {
            assert_eq!(scrub_text(&ip(outside)), ip(outside));
        }
        let version = format!("{}.4", ip([10, 1, 2, 3]));
        assert_eq!(scrub_text(&version), version);
    }

    #[test]
    fn scrub_value_reaches_nested_strings_and_keys() {
        let path = joined(&["/", "home/alice/x"]);
        let mut value = serde_json::json!({
            "a": [path.clone(), 1, null, {"b": path.clone()}],
            path.clone(): true,
        });
        scrub_value(&mut value);
        assert_eq!(
            value,
            serde_json::json!({"a": [REDACTED, 1, null, {"b": REDACTED}], REDACTED: true})
        );
    }

    #[test]
    fn scrub_keeps_text_without_findings_and_multibyte_text_intact() {
        assert_eq!(scrub_text(""), "");
        assert_eq!(scrub_text("Eä Workflow"), "Eä Workflow");
        assert_eq!(scrubbed(&["é/", "home/a"]), "é[redacted]");
        assert_eq!(REDACTED, scrub_text(REDACTED));
    }
}
