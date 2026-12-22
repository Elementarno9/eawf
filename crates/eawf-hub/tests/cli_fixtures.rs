//! The recorded `claude -p` stream-json transcripts that the `cli` driver
//! tests replay: one per measured item, each a valid JSON line stream that
//! opens with `system/init` and carries nothing that identifies the machine,
//! the account or the session it was recorded on.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// One transcript per measured item, by file name.
const TRANSCRIPTS: [&str; 8] = [
    "c3-isolation.jsonl",
    "c4-json-schema.jsonl",
    "c5-steer-priority-next.jsonl",
    "c6-rate-limit-event.jsonl",
    "interrupt.jsonl",
    "can-use-tool.jsonl",
    "can-use-tool-deny.jsonl",
    "plan-login-init.jsonl",
];

/// The Claude Code version every transcript was recorded with.
const RECORDED_VERSION: &str = "2.1.355";

/// The value the scrub writes in place of every session id.
const SESSION_PLACEHOLDER: &str = "00000000-0000-0000-0000-000000000000";

/// The value the scrub writes in place of every account or usage-scope id.
const ACCOUNT_PLACEHOLDER: &str = "000000000000";

/// Keys whose value names an account or an organisation.
const ACCOUNT_KEYS: [&str; 6] = [
    "accountUuid",
    "account_uuid",
    "accountId",
    "account_id",
    "organizationUuid",
    "organization_uuid",
];

/// Substrings that open a bearer credential.
const TOKEN_PREFIXES: [&str; 2] = ["sk-ant-", "Bearer "];

/// The kinds of identifying data a committed transcript must not carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LeakClass {
    AbsolutePath,
    Email,
    Token,
    SessionId,
    AccountId,
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude-p")
}

/// Parses every non-empty line of one transcript.
fn read_lines(name: &str) -> Result<Vec<Value>, Box<dyn Error>> {
    let text = fs::read_to_string(fixture_dir().join(name))?;
    let mut lines = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|error| format!("{name}:{}: not JSON: {error}", index + 1))?;
        lines.push(value);
    }
    Ok(lines)
}

/// Whether `text` holds an absolute path: a Unix path of at least two
/// segments that does not continue a word, URL or relative path, or a
/// Windows drive path.
fn has_absolute_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    let segment = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    for (at, &byte) in bytes.iter().enumerate() {
        if byte == b'\\' && at >= 2 && bytes[at - 1] == b':' && bytes[at - 2].is_ascii_alphabetic()
        {
            return true;
        }
        if byte != b'/' {
            continue;
        }
        if at > 0 && (segment(bytes[at - 1]) || matches!(bytes[at - 1], b':' | b'/')) {
            continue;
        }
        let first = bytes[at + 1..].iter().take_while(|&&b| segment(b)).count();
        let next = at + 1 + first;
        if first > 0
            && bytes.get(next) == Some(&b'/')
            && bytes.get(next + 1).is_some_and(|&b| segment(b))
        {
            return true;
        }
    }
    false
}

/// Whether `text` holds an email address: a local part, `@`, and a domain
/// with a dot followed by at least two letters.
fn has_email(text: &str) -> bool {
    let local = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-');
    let domain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-');
    text.match_indices('@').any(|(at, _)| {
        let before = text[..at].chars().next_back().is_some_and(local);
        let host: String = text[at + 1..].chars().take_while(|&c| domain(c)).collect();
        let tld = host.rsplit('.').next().unwrap_or_default();
        before
            && host.contains('.')
            && tld.len() >= 2
            && tld.chars().all(|c| c.is_ascii_alphabetic())
    })
}

/// Whether `text` holds a bearer credential or a JSON Web Token.
fn has_token(text: &str) -> bool {
    let jwt = text.match_indices("eyJ").any(|(at, _)| {
        let body = &text[at..];
        let run = body
            .chars()
            .take_while(|&c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .count();
        run >= 12 && body[run..].starts_with('.')
    });
    jwt || TOKEN_PREFIXES.iter().any(|prefix| text.contains(prefix))
}

fn scan_text(text: &str, found: &mut Vec<LeakClass>) {
    if has_absolute_path(text) {
        found.push(LeakClass::AbsolutePath);
    }
    if has_email(text) {
        found.push(LeakClass::Email);
    }
    if has_token(text) {
        found.push(LeakClass::Token);
    }
}

fn scan_object(object: &Map<String, Value>, found: &mut Vec<LeakClass>) {
    for (key, value) in object {
        scan_text(key, found);
        let text = value.as_str();
        if key == "session_id" && text.is_some_and(|id| id != SESSION_PLACEHOLDER) {
            found.push(LeakClass::SessionId);
        }
        if ACCOUNT_KEYS.contains(&key.as_str()) && text.is_some_and(|id| id != ACCOUNT_PLACEHOLDER)
        {
            found.push(LeakClass::AccountId);
        }
        // A usage scope is keyed by an id derived from the account.
        if key == "usageScopes"
            && let Some(scopes) = value.as_object()
        {
            let ids = scopes
                .values()
                .filter_map(Value::as_object)
                .flat_map(Map::keys);
            if ids.into_iter().any(|id| id != ACCOUNT_PLACEHOLDER) {
                found.push(LeakClass::AccountId);
            }
        }
        scan(value, found);
    }
}

fn scan(value: &Value, found: &mut Vec<LeakClass>) {
    match value {
        Value::String(text) => scan_text(text, found),
        Value::Array(items) => items.iter().for_each(|item| scan(item, found)),
        Value::Object(object) => scan_object(object, found),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Every leak class found in one line, sorted and without repeats.
fn leaks(value: &Value) -> Vec<LeakClass> {
    let mut found = Vec::new();
    scan(value, &mut found);
    found.sort_unstable();
    found.dedup();
    found
}

#[test]
fn every_transcript_parses_and_opens_with_system_init() -> TestResult {
    for name in TRANSCRIPTS {
        let lines = read_lines(name)?;
        let first = lines.first().ok_or(format!("{name}: empty transcript"))?;
        assert_eq!(first["type"], "system", "{name}: first line type");
        assert_eq!(first["subtype"], "init", "{name}: first line subtype");
        assert_eq!(
            first["claude_code_version"], RECORDED_VERSION,
            "{name}: version"
        );
        let last = lines.last().ok_or(format!("{name}: empty transcript"))?;
        assert_eq!(last["type"], "result", "{name}: last line type");
    }
    Ok(())
}

#[test]
fn no_transcript_carries_a_path_email_token_session_or_account_id() -> TestResult {
    let mut failures = Vec::new();
    for name in TRANSCRIPTS {
        for (index, line) in read_lines(name)?.iter().enumerate() {
            let found = leaks(line);
            if !found.is_empty() {
                failures.push(format!("{name}:{}: {found:?}", index + 1));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "leaks in transcripts:\n{}",
        failures.join("\n")
    );
    Ok(())
}

#[test]
fn scanner_finds_each_leak_class() {
    // Built at run time so this file itself carries no leak literal.
    let path = ["", "home", "someone", "run"].join("/");
    let windows = ["C:", "Users", "someone"].join("\\");
    let email = ["someone", "example.org"].join("@");
    let cases = [
        (serde_json::json!({ "cwd": path }), LeakClass::AbsolutePath),
        (
            serde_json::json!({ "blocked_path": windows }),
            LeakClass::AbsolutePath,
        ),
        (
            serde_json::json!({ "text": format!("mail {email} now") }),
            LeakClass::Email,
        ),
        (
            serde_json::json!({ "text": format!("{}0123456789", TOKEN_PREFIXES[0]) }),
            LeakClass::Token,
        ),
        (
            serde_json::json!({ "jwt": format!("{}hbGciOiJIUzI1NiJ9.e30.sig", "eyJ") }),
            LeakClass::Token,
        ),
        (
            serde_json::json!({ "session_id": "11111111-2222-4333-8444-555555555555" }),
            LeakClass::SessionId,
        ),
        (
            serde_json::json!({ "accountUuid": "1234abcd" }),
            LeakClass::AccountId,
        ),
        (
            serde_json::json!({ "usageScopes": { "others": { "abcdef012345": {} } } }),
            LeakClass::AccountId,
        ),
    ];
    for (value, class) in cases {
        assert_eq!(leaks(&value), vec![class], "{value}");
    }
}

#[test]
fn scanner_passes_placeholders_and_relative_text() {
    let clean = serde_json::json!({
        "session_id": SESSION_PLACEHOLDER,
        "cwd": "<cwd>",
        "blocked_path": "<cwd>/permission-probe.txt",
        "source": "cc-plugin-verbs@builtin",
        "text": "Please run /login, see https://example.org/a/b and docs/rules/x.md",
        "usageScopes": { "others": { "000000000000": {} } },
    });
    assert_eq!(leaks(&clean), Vec::new());
}
