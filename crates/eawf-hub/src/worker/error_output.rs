//! The error output of a worker: read from its launch on, its end kept, and
//! cleared of control characters and of the Run's secrets before anything
//! leaves this module.
//!
//! What a worker prints is untrusted and may hold the token or the provider
//! key it signs in with, so no raw byte of it is logged, recorded or put in
//! an error.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::task::JoinHandle;

/// The code of the `run.error` records that hold the end of a worker's error
/// output, in order.
pub(crate) const CODE: &str = "worker_error_output";

/// The most bytes of a worker's error output a Run records.
const RECORDED_BYTES: usize = 4 << 10;

/// The most characters one `run.error` record takes as its message.
const MESSAGE_CHARS: usize = 500;

/// The raw bytes kept beyond the longest secret. They are many times
/// [`RECORDED_BYTES`], as control characters among them are dropped.
const KEPT_BYTES: usize = 64 << 10;

/// How long the hub reads on once the worker is gone. A process it left may
/// hold the pipe open for good.
const DRAIN: Duration = Duration::from_secs(1);

/// What stands in place of a removed secret.
const REDACTED: &str = "[redacted]";

/// The fewest characters of a cut-off secret that are removed: fewer tell
/// nothing, and ordinary words end in them.
const TELLING_CHARS: usize = 4;

/// The fewest characters of a word of a secret value that is a secret by
/// itself, as the key in a header line is.
const WORD_CHARS: usize = 8;

/// The length of a part of a secret that is removed wherever it stands, as a
/// worker may shorten a secret itself.
const PART_CHARS: usize = 12;

/// The beginnings that only say of what kind a token or a key is.
const KINDS: [&str; 7] = [
    "sk-ant-oat01-",
    "sk-ant-ort01-",
    "sk-ant-api03-",
    "sk-ant-admin01-",
    "sk-proj-",
    "sk-svcacct-",
    "sk-admin-",
];

/// The beginnings of the names of the provider variables.
const FAMILIES: [&str; 3] = ["CLAUDE_CODE_", "ANTHROPIC_", "OPENAI_"];

/// The words in the name of a provider variable that holds a secret.
const SECRET_WORDS: [&str; 7] = [
    "KEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "CREDENTIAL",
    "CREDENTIALS",
    "HEADERS",
];

/// The secrets of one Run's environment, which its worker may print. `Debug`
/// hides them, and nothing gives them back.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Secrets(Vec<Secret>);

/// One secret, without its gaps.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Secret {
    chars: Vec<char>,
    /// How many characters at its beginning are a name, which is no secret
    /// alone: that of a header or of a user.
    name: usize,
}

impl Secret {
    /// The secret `text`, whose beginning `name` is a name.
    fn new(name: &str, text: &str) -> Self {
        let solid = |text: &str| text.chars().filter(|c| !is_gap(*c)).collect::<Vec<char>>();
        Self {
            chars: solid(text),
            name: solid(name).len(),
        }
    }

    /// How many characters of it are looked for at once: all of a short one.
    fn window(&self) -> usize {
        self.chars.len().min(PART_CHARS)
    }

    /// Whether its first `count` characters, cut off after them, are removed.
    fn tells_at_the_end(&self, count: usize) -> bool {
        let start: String = self.chars[..count].iter().collect();
        self.tells(count) && count > self.name && !KINDS.iter().any(|kind| kind.starts_with(&start))
    }

    /// Whether `count` of its characters tell something about it.
    fn tells(&self, count: usize) -> bool {
        count >= TELLING_CHARS || 2 * count >= self.chars.len()
    }
}

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secrets(hidden)")
    }
}

impl Secrets {
    /// Takes the login token, every provider key and the user and password in
    /// every provider URL out of `env`, the whole environment of a jailed
    /// Run. A value that is empty or blank is no secret.
    pub(crate) fn of(env: &BTreeMap<OsString, OsString>) -> Self {
        let mut secrets = Vec::new();
        for (name, value) in env {
            let Some(name) = name
                .to_str()
                .filter(|name| FAMILIES.iter().any(|family| name.starts_with(family)))
            else {
                continue;
            };
            let value = value.to_string_lossy();
            secrets.extend(of_url(&value));
            if !name.split('_').any(|word| SECRET_WORDS.contains(&word)) {
                continue;
            }
            if name.ends_with("HEADERS") {
                secrets.extend(value.lines().map(|line| {
                    let name = line.find(':').map_or(0, |colon| colon + 1);
                    Secret::new(&line[..name], line)
                }));
            } else {
                secrets.push(Secret::new("", &value));
            }
            // A program may print the key of a header without its name.
            for line in value.lines() {
                let words = match line.split_once(':') {
                    Some((_, words)) if name.ends_with("HEADERS") => words,
                    _ => line,
                };
                secrets.extend(
                    words
                        .split(|c: char| is_gap(c) || c == ':')
                        .filter(|word| word.chars().count() >= WORD_CHARS)
                        .map(|word| Secret::new("", word)),
                );
            }
        }
        secrets.retain(|secret| !secret.chars.is_empty());
        secrets.sort();
        secrets.dedup();
        Self(secrets)
    }

    /// The most bytes a secret takes in UTF-8.
    fn longest(&self) -> usize {
        self.0
            .iter()
            .map(|secret| secret.chars.iter().map(|c| c.len_utf8()).sum())
            .max()
            .unwrap_or(0)
    }
}

/// The secrets in the user part of the URL `value`: the password, and the
/// user with it. That part ends at the last `@` of all, as a password that
/// was not escaped makes a URL a worker complains about.
fn of_url(value: &str) -> Vec<Secret> {
    let Some((_, rest)) = value.split_once("://") else {
        return Vec::new();
    };
    let Some((user, _)) = rest.rsplit_once('@') else {
        return Vec::new();
    };
    match user.trim_end_matches(':').split_once(':') {
        Some((name, _)) => vec![
            Secret::new(&user[..=name.len()], user),
            Secret::new("", &user[name.len() + 1..]),
        ],
        // A token may stand in the place of the user.
        None if user.chars().count() >= WORD_CHARS => {
            vec![Secret::new("", user.trim_end_matches(':'))]
        }
        None => Vec::new(),
    }
}

/// Whether `c` may stand between the characters of a printed secret without
/// hiding it from a reader: white space, a control or an invisible
/// formatting character, or a byte that was no text.
fn is_gap(c: char) -> bool {
    c.is_whitespace() || is_unprintable(c) || c == char::REPLACEMENT_CHARACTER
}

/// Whether `c` steers a terminal or shows as nothing.
fn is_unprintable(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

/// The last raw bytes of an error output.
#[derive(Default)]
struct Kept {
    bytes: Vec<u8>,
    /// Whether bytes before them were dropped.
    cut: bool,
}

impl Kept {
    /// Adds `more` and drops the oldest bytes over `cap`.
    fn push(&mut self, more: &[u8], cap: usize) {
        self.bytes.extend_from_slice(more);
        let over = self.bytes.len().saturating_sub(cap);
        self.cut |= over > 0;
        self.bytes.drain(..over);
    }
}

/// The error output of one worker, which a task of its own reads until the
/// pipe closes, so a worker that prints much never waits for the hub. A drop
/// ends the reading.
pub(crate) struct ErrorOutput {
    kept: Arc<Mutex<Kept>>,
    reading: JoinHandle<()>,
    secrets: Secrets,
}

impl Drop for ErrorOutput {
    fn drop(&mut self) {
        self.reading.abort();
    }
}

impl ErrorOutput {
    /// Starts reading `pipe`, the error output of a worker whose environment
    /// holds `secrets`.
    pub(crate) fn read(
        mut pipe: impl AsyncRead + Send + Unpin + 'static,
        secrets: Secrets,
    ) -> Self {
        let kept = Arc::new(Mutex::new(Kept::default()));
        let into = Arc::clone(&kept);
        let cap = KEPT_BYTES + secrets.longest();
        let reading = tokio::spawn(async move {
            let mut chunk = vec![0; 8 << 10];
            while let Ok(count) = pipe.read(&mut chunk).await
                && count > 0
            {
                into.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(&chunk[..count], cap);
            }
        });
        Self {
            kept,
            reading,
            secrets,
        }
    }

    /// Returns the last lines the worker, which is gone, printed, with no
    /// control character and no secret, at most [`RECORDED_BYTES`] long;
    /// `None` when it printed nothing. A pipe that another process holds
    /// open is read for [`DRAIN`] more.
    pub(crate) async fn ended(mut self) -> Option<String> {
        if tokio::time::timeout(DRAIN, &mut self.reading)
            .await
            .is_err()
        {
            self.reading.abort();
        }
        let kept = std::mem::take(&mut *self.kept.lock().unwrap_or_else(PoisonError::into_inner));
        let secrets = self.secrets.clone();
        // The work takes longer than the hub's other tasks may wait. Without
        // its answer nothing is safe to record.
        tokio::task::spawn_blocking(move || cleared(&kept, &secrets))
            .await
            .unwrap_or_default()
    }
}

/// Splits `text`, the end of an error output, into the messages of the
/// `run.error` records that hold it; joined, they are `text` again.
pub(crate) fn messages(text: &str) -> Vec<String> {
    let characters: Vec<char> = text.chars().collect();
    characters
        .chunks(MESSAGE_CHARS)
        .map(|part| part.iter().collect())
        .collect()
}

/// Returns the last [`RECORDED_BYTES`] of `kept` as text without control
/// characters and `secrets`; `None` when nothing is left. The secrets go
/// before the text is cut, which could leave half of one.
fn cleared(kept: &Kept, secrets: &Secrets) -> Option<String> {
    let text = scrubbed(&kept.bytes, kept.cut, secrets);
    let text = text.trim_end();
    let start = text.ceil_char_boundary(text.len().saturating_sub(RECORDED_BYTES));
    let end = &text[start..];
    (!end.trim().is_empty()).then(|| end.to_owned())
}

/// Returns `bytes`, which a program printed, as text without control
/// characters and `secrets`. The secrets go after the control characters,
/// whose removal could join one again. With `cut` the bytes before them were
/// dropped, so the end of a secret at their start goes too.
pub(crate) fn scrubbed(bytes: &[u8], cut: bool, secrets: &Secrets) -> String {
    let printed = printed(&String::from_utf8_lossy(bytes));
    let removed = removed(&printed, cut, secrets);
    let mut text = String::new();
    let mut before = false;
    for (printed, removed) in printed.iter().zip(removed) {
        if removed && !before {
            text.push_str(REDACTED);
        } else if !removed && printed.part == Part::Text {
            text.push(printed.c);
        }
        before = removed;
    }
    text
}

/// One character of an error output.
struct Printed {
    c: char,
    part: Part,
}

/// What a character of an error output is. A stray start of a control
/// sequence takes the next characters of a secret with it, most often only
/// the letter, so the parts stand in the order they are looked at again as
/// text.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Text,
    /// The letter that ends a control sequence.
    Final,
    /// A parameter of a control sequence.
    Parameter,
    /// The `[` that opens a control sequence.
    Open,
}

/// Whether `c` may be a parameter of a control sequence.
fn is_parameter(c: char) -> bool {
    ('\u{20}'..='\u{3f}').contains(&c)
}

/// Whether `c` may end a control sequence.
fn is_final(c: char) -> bool {
    ('\u{40}'..='\u{7e}').contains(&c)
}

/// Returns the characters of `text` but the unprintable ones. Line breaks
/// stay and a tab becomes a space. The rest of a control sequence, such as
/// the `[31m` of a colour, is marked as such.
fn printed(text: &str) -> Vec<Printed> {
    let mut printed = Vec::new();
    let mut add = |c, part| printed.push(Printed { c, part });
    let mut characters = text.chars().peekable();
    while let Some(c) = characters.next() {
        match c {
            '\n' => add(c, Part::Text),
            '\t' => add(' ', Part::Text),
            '\u{1b}' | '\u{9b}' => {
                if c == '\u{1b}' {
                    let Some(open) = characters.next_if_eq(&'[') else {
                        continue;
                    };
                    add(open, Part::Open);
                }
                while let Some(c) = characters.next_if(|c| is_parameter(*c)) {
                    add(c, Part::Parameter);
                }
                if let Some(c) = characters.next_if(|c| is_final(*c)) {
                    add(c, Part::Final);
                }
            }
            c if is_unprintable(c) => {}
            c => add(c, Part::Text),
        }
    }
    printed
}

/// Returns for each place of `printed` whether a part of `secrets` stands
/// there, with or without gaps or control sequences between its characters.
/// The start of a secret at the very end goes too, and its end at the very
/// start when the output is `cut` there.
///
/// Every place is looked up once per length of a part, so the work does not
/// grow with the length or the number of the secrets.
fn removed(printed: &[Printed], cut: bool, secrets: &Secrets) -> Vec<bool> {
    // The parts of each length, and whether each is more than a public name.
    let mut parts: BTreeMap<usize, HashMap<&[char], bool>> = BTreeMap::new();
    for secret in &secrets.0 {
        let window = secret.window();
        let known = parts.entry(window).or_default();
        for (at, part) in secret.chars.windows(window).enumerate() {
            let text: String = part.iter().collect();
            let public = at + window <= secret.name
                || window == PART_CHARS && KINDS.iter().any(|kind| kind.contains(&text));
            *known.entry(part).or_default() |= !public;
        }
    }
    let mut removed = vec![false; printed.len()];
    for most in [Part::Text, Part::Final, Part::Parameter, Part::Open] {
        if !printed.iter().any(|printed| printed.part == most) {
            continue;
        }
        let (places, view): (Vec<usize>, Vec<char>) = printed
            .iter()
            .enumerate()
            .filter(|(_, printed)| printed.part <= most && !is_gap(printed.c))
            .map(|(place, printed)| (place, printed.c))
            .unzip();
        let mut remove = |from: usize, count: usize| {
            removed[places[from]..=places[from + count - 1]].fill(true);
        };
        for (&window, known) in &parts {
            // Parts that follow each other are one longer part, whose public
            // beginning goes with the rest.
            let mut from = 0;
            let mut secret = false;
            for at in 0..=view.len() {
                let part = view.get(at..at + window).and_then(|part| known.get(part));
                if let Some(more) = part {
                    secret |= more;
                    continue;
                }
                if secret {
                    remove(from, at - 1 - from + window);
                }
                from = at + 1;
                secret = false;
            }
        }
        let starts = [0, control_remainder(&view)];
        for secret in &secrets.0 {
            for count in 1..secret.window().min(view.len() + 1) {
                let end = view.len() - count;
                if secret.tells_at_the_end(count) && view[end..] == secret.chars[..count] {
                    remove(end, count);
                }
                let tail = &secret.chars[secret.chars.len() - count..];
                for start in starts {
                    if cut && secret.tells(count) && view[start..].starts_with(tail) {
                        remove(start, count);
                    }
                }
            }
        }
    }
    removed
}

/// How many characters at the start of `view` may be the rest of a control
/// sequence whose start was cut off.
fn control_remainder(view: &[char]) -> usize {
    let open = usize::from(view.first() == Some(&'['));
    let parameters = view[open..]
        .iter()
        .take_while(|c| is_parameter(**c))
        .count();
    let end = open + parameters;
    end + usize::from(view.get(end).is_some_and(|c| is_final(*c)))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::time::Duration;

    use tokio::io::AsyncWriteExt as _;

    use super::{
        ErrorOutput, KEPT_BYTES, Kept, MESSAGE_CHARS, RECORDED_BYTES, REDACTED, Secrets, cleared,
        messages,
    };

    /// A made-up secret, joined at run time.
    fn made_up(name: &str) -> String {
        ["sk-", "ant-", "oat", "01-", name].concat()
    }

    fn environment(pairs: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
        pairs
            .iter()
            .map(|&(name, value)| (name.into(), value.into()))
            .collect()
    }

    /// The secrets of a Run whose Claude token is `token`.
    fn token(token: &str) -> Secrets {
        Secrets::of(&environment(&[("CLAUDE_CODE_OAUTH_TOKEN", token)]))
    }

    /// What is left of an output of `parts`, each its own read.
    fn left(parts: &[&[u8]], secrets: &Secrets) -> String {
        let mut kept = Kept::default();
        for part in parts {
            kept.push(part, KEPT_BYTES + secrets.longest());
        }
        cleared(&kept, secrets).unwrap_or_default()
    }

    /// Checks that `text` holds no 6 characters in a row of `secret`, gaps
    /// aside.
    fn holds_none(text: &str, secret: &str) {
        let text: String = text.chars().filter(|c| !super::is_gap(*c)).collect();
        for at in 0..=secret.len() - 6 {
            assert!(!text.contains(&secret[at..at + 6]), "{text:?}");
        }
    }

    #[test]
    fn worker_error_output_keeps_the_last_lines_as_plain_text() {
        let none = token("");
        assert_eq!(left(&[], &none), "");
        assert_eq!(left(&[b" \n\t\r\n"], &none), "");
        assert_eq!(left(&[b"one\r\n", b"two\n"], &none), "one\ntwo");
        assert_eq!(
            left(
                &[b"\x1b[1;31mred\x1b[0m\x07 a\tb \xc2\x9b2Kc\x00\x7f"],
                &none
            ),
            "red a b c"
        );
        assert_eq!(left(&[b"a\xffb"], &none), "a\u{fffd}b");
        assert_eq!(left(&["a\u{202e}b\u{200b}".as_bytes()], &none), "ab");
        // An unfinished sequence takes no text with it.
        assert_eq!(left(&[b"a\x1b[31\nb\x1b"], &none), "a\nb");
    }

    #[test]
    fn worker_error_output_is_cut_at_4_kib_of_whole_characters() {
        let none = token("");
        let exact = "x".repeat(RECORDED_BYTES);
        assert_eq!(left(&[exact.as_bytes()], &none), exact);
        assert_eq!(left(&[b"y", exact.as_bytes()], &none), exact);
        let wide = "\u{20ac}".repeat(RECORDED_BYTES);
        let cut = left(&[wide.as_bytes()], &none);
        assert_eq!(cut, "\u{20ac}".repeat(RECORDED_BYTES / 3));
        // Control characters do not push the lines out.
        let blank = vec![0; KEPT_BYTES - 5];
        assert_eq!(left(&[b"early", b"lines", &blank], &none), "lines");
    }

    #[test]
    fn worker_error_output_is_split_into_messages_that_join_again() {
        assert!(messages("").is_empty());
        for length in [1, MESSAGE_CHARS, MESSAGE_CHARS + 1, 4096] {
            let text = "\u{e9}".repeat(length);
            let parts = messages(&text);
            assert_eq!(parts.len(), length.div_ceil(MESSAGE_CHARS));
            assert!(parts.iter().all(|p| p.chars().count() <= MESSAGE_CHARS));
            assert_eq!(parts.concat(), text);
        }
    }

    #[test]
    fn error_output_holds_no_secret_printed_whole_or_over_two_reads() {
        let secret = made_up("whole0123456789");
        let secrets = token(&secret);
        let line = format!("login {secret} refused\n");
        let clean = format!("login {REDACTED} refused");
        assert_eq!(left(&[line.as_bytes()], &secrets), clean);
        for at in 0..line.len() {
            let (one, two) = line.as_bytes().split_at(at);
            assert_eq!(left(&[one, two], &secrets), clean, "{at}");
        }
        let twice = format!("{secret}{secret}");
        holds_none(&left(&[twice.as_bytes()], &secrets), &secret);
    }

    #[test]
    fn error_output_holds_no_secret_cut_by_a_size_limit() {
        let secret = made_up("cut0123456789abcdef");
        let secrets = token(&secret);
        // The secret crosses the start of what is recorded, then the start
        // of what is kept, at each of its characters.
        for limit in [RECORDED_BYTES, KEPT_BYTES + secrets.longest()] {
            for shown in 0..=secret.len() {
                // Bytes that leave no text keep the start of what is kept in
                // what is recorded.
                let text = 200;
                let filler = if limit == RECORDED_BYTES { b'x' } else { 0 };
                let mut after = vec![filler; limit - shown - text];
                after.extend(vec![b'x'; text]);
                let shown_text = left(&[secret.as_bytes(), &after], &secrets);
                assert!(shown_text.len() <= RECORDED_BYTES);
                assert!(shown_text.ends_with("xxx"));
                holds_none(&shown_text, &secret);
            }
        }
    }

    #[test]
    fn error_output_holds_no_secret_that_ends_unfinished() {
        let secret = made_up("end0123456789");
        let secrets = token(&secret);
        // Up to here the start says only of what kind the secret is.
        let kind = made_up("").len();
        for shown in kind + 1..secret.len() {
            for after in ["", "\n", " \x1b[0m\n"] {
                let text = format!("login {}{after}", &secret[..shown]);
                let left = left(&[text.as_bytes()], &secrets);
                assert_eq!(left, format!("login {REDACTED}"), "{shown}");
            }
        }
        // Fewer characters tell nothing, and words end in them.
        assert_eq!(left(&[b"two errors"], &secrets), "two errors");
        let plain = token("made-up-0123456789");
        for shown in 4..18 {
            let text = format!("login {}", &"made-up-0123456789"[..shown]);
            assert_eq!(
                left(&[text.as_bytes()], &plain),
                format!("login {REDACTED}")
            );
        }
    }

    #[test]
    fn error_output_holds_no_secret_with_characters_between_its_own() {
        let secret = made_up("gaps0123456789");
        let secrets = token(&secret);
        let gaps: [&[u8]; 12] = [
            b"\n",
            b"\r\n",
            b"\t",
            b" ",
            b"\0",
            b"\x1b",
            b"\x08",
            b"\xff",
            b"\x1b[31m",
            b"\x1b[0m\n  ",
            b"\xc2\x9b1m",
            b"\xe2\x80\x8b",
        ];
        for gap in gaps {
            // Between all of its characters, then at each single place.
            let mut spread = Vec::new();
            for byte in secret.bytes() {
                spread.push(byte);
                spread.extend(gap);
            }
            let shown = left(&[b"login ", &spread, b"refused"], &secrets);
            assert!(shown.starts_with("login "), "{gap:?}: {shown:?}");
            assert!(shown.ends_with("refused"), "{gap:?}: {shown:?}");
            holds_none(&shown, &secret);
            for at in 1..secret.len() {
                let (one, two) = secret.as_bytes().split_at(at);
                let shown = left(&[b"login ", one, gap, two, b" refused"], &secrets);
                assert_eq!(shown, format!("login {REDACTED} refused"), "{gap:?} {at}");
            }
        }
    }

    #[test]
    fn error_output_holds_no_secret_of_the_provider_environment() {
        let keys = ["key", "auth", "header", "openai"].map(|name| made_up(&format!("{name}-0123")));
        let [key, auth, header, openai] = &keys;
        let headers = format!("X-Gateway: Bearer {header}\nX-Team: core");
        let env = environment(&[
            ("ANTHROPIC_API_KEY", key),
            // A key read from a file often ends in a line break.
            ("ANTHROPIC_AUTH_TOKEN", &format!("{auth}\n")),
            ("ANTHROPIC_CUSTOM_HEADERS", &headers),
            ("OPENAI_API_KEY", openai),
            ("ANTHROPIC_BASE_URL", "https://gateway.invalid"),
            ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "4096"),
            ("OPENAI_IDENTITY_KEY", ""),
            ("TERM", "xterm"),
        ]);
        let secrets = Secrets::of(&env);

        let printed =
            format!("{key} {auth} {header} {openai} https://gateway.invalid 4096 xterm\n{headers}");
        let shown = left(&[printed.as_bytes()], &secrets);

        for key in &keys {
            holds_none(&shown, key);
        }
        assert!(
            shown.contains(" https://gateway.invalid 4096 xterm\n"),
            "{shown}"
        );
        assert_eq!(format!("{secrets:?}"), "Secrets(hidden)");
        assert_eq!(left(&[b"plain"], &token("")), "plain");
        assert_eq!(left(&[b"plain"], &token(" \n")), "plain");
    }

    #[test]
    fn worker_error_output_with_a_long_secret_is_cleared_in_bounded_time() {
        // Made of parts that repeat, of parts that never do, and of many
        // words.
        let secrets = [
            "a".repeat(8000),
            (0..8000).map(|n| format!("{n:x}")).collect::<String>()[..8000].to_owned(),
            (0..890).map(|n| format!("{n:08} ")).collect(),
        ];
        let texts = [
            vec![0xff; 140 << 10],
            vec![b'a'; 140 << 10],
            b"\x1b[1;31m".repeat(20 << 10),
            b"\xc2\x9ba".repeat(40 << 10),
        ];
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for secret in secrets {
                let secrets = Secrets::of(&environment(&[("ANTHROPIC_AUTH_TOKEN", &secret)]));
                for text in &texts {
                    left(&[text], &secrets);
                }
            }
            done.send(()).unwrap();
        });
        // Work of the secret's length times the text's takes many minutes.
        finished.recv_timeout(Duration::from_secs(15)).unwrap();
    }

    #[test]
    fn error_output_holds_no_secret_whose_start_was_cut_inside_a_colour() {
        let secret = made_up("tail0123456789");
        let secrets = token(&secret);
        for colour in [&b"\x1b[1;31m"[..], b"\xc2\x9b1;31m"] {
            for tail in 4..=secret.len() {
                let (head, tail) = secret.split_at(secret.len() - tail);
                for kept in 0..=colour.len() {
                    let end = b" refused";
                    let blank = KEPT_BYTES + secrets.longest() - kept - tail.len() - end.len();
                    let shown = left(
                        &[
                            head.as_bytes(),
                            colour,
                            tail.as_bytes(),
                            &vec![0; blank],
                            end,
                        ],
                        &secrets,
                    );
                    let rest = shown.strip_suffix(&format!("{REDACTED} refused"));
                    assert!(
                        rest.map(|rest| rest.trim_start_matches(char::REPLACEMENT_CHARACTER))
                            .is_some_and(|rest| "[1;31m".ends_with(rest)),
                        "{kept} {tail}: {shown}"
                    );
                }
            }
        }
    }

    #[test]
    fn error_output_holds_no_secret_of_a_provider_url() {
        let password = ["pass", "word", "-0123"].concat();
        for name in ["ANTHROPIC_BASE_URL", "OPENAI_BASE_URL"] {
            // An unescaped mark of the path or the host may stand in it.
            for password in [
                password.clone(),
                format!("a/{password}"),
                format!("a@{password}"),
                "p-0".to_owned(),
            ] {
                let url = format!("https://administrator:{password}@gateway.invalid/v1");
                let secrets = Secrets::of(&environment(&[(name, &url)]));
                let text = format!("{url} administrator:{password} ({password}) administrator x");
                assert_eq!(
                    left(&[text.as_bytes()], &secrets),
                    format!(
                        "https://{REDACTED}@gateway.invalid/v1 {REDACTED} ({REDACTED}) administrator x"
                    )
                );
            }
            // A token may stand alone in the place of the user.
            let alone = made_up("alone0123456789");
            for end in ["", ":"] {
                let url = format!("https://{alone}{end}@gateway.invalid");
                let secrets = Secrets::of(&environment(&[(name, &url)]));
                assert_eq!(
                    left(&[format!("{url} ({alone})").as_bytes()], &secrets),
                    format!("https://{REDACTED}{end}@gateway.invalid ({REDACTED})")
                );
            }
            for url in [
                "https://gateway.invalid:8080/v1",
                "https://@gateway.invalid",
            ] {
                let secrets = Secrets::of(&environment(&[(name, url)]));
                assert_eq!(left(&[url.as_bytes()], &secrets), url);
            }
        }
    }

    #[test]
    fn error_output_holds_no_secret_the_worker_shortened() {
        let secret = made_up(&(10..60).map(|n| format!("{n}")).collect::<String>());
        let secrets = token(&secret);
        let kind = made_up("");
        for shown in kind.len() + 1..secret.len() {
            let text = format!("login {}... refused", &secret[..shown]);
            let clean = format!("login {REDACTED}... refused");
            assert_eq!(left(&[text.as_bytes()], &secrets), clean, "{shown}");
        }
        for shown in 12..secret.len() {
            let end = &secret[secret.len() - shown..];
            let text = format!("login ...{end} refused");
            let clean = format!("login ...{REDACTED} refused");
            assert_eq!(left(&[text.as_bytes()], &secrets), clean, "{shown}");
        }
        let text = format!("login {}...{} x", &secret[..60], &secret[30..50]);
        let clean = format!("login {REDACTED}...{REDACTED} x");
        assert_eq!(left(&[text.as_bytes()], &secrets), clean);
    }

    #[test]
    fn worker_error_output_keeps_the_kind_of_a_secret_and_ordinary_words() {
        let kind = made_up("");
        let secret = made_up("kept0123456789");
        let headers = format!("X-Gateway-Authorization: Bearer {secret}");
        for (name, value) in [
            ("CLAUDE_CODE_OAUTH_TOKEN", &secret),
            ("ANTHROPIC_CUSTOM_HEADERS", &headers),
        ] {
            let secrets = Secrets::of(&environment(&[(name, value)]));
            for text in [
                format!("a token starts with {kind}, not with x"),
                format!("a token starts with {kind}"),
                "the header X-Gateway-Authorization: none is refused".to_owned(),
                "the header X-Gateway-Authorization".to_owned(),
            ] {
                assert_eq!(left(&[text.as_bytes()], &secrets), text, "{name}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn worker_error_output_held_open_is_waited_for_a_bounded_time() -> std::io::Result<()> {
        let secret = made_up("held0123456789");
        let (mut held, pipe) = tokio::io::duplex(64);
        let output = ErrorOutput::read(pipe, token(&secret));
        held.write_all(b"the end ").await?;
        held.write_all(&secret.as_bytes()[..20]).await?;
        let started = tokio::time::Instant::now();

        let shown = output.ended().await;

        assert_eq!(shown, Some(format!("the end {REDACTED}")));
        assert!(started.elapsed() <= Duration::from_secs(2));
        Ok(())
    }
}

/// Whole Runs, whose worker is a shell script the hub fixture starts.
#[cfg(all(test, target_os = "linux"))]
mod run_tests {
    use std::error::Error;
    use std::fs;
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::{CODE, REDACTED};
    use crate::worker::supervise::Launcher;
    use crate::worker::supervise::tests::{
        Fixture, Log, SUBSCRIPTION, TestResult, files_with, shell_worker,
    };

    /// A user layer that sets an API key as the Claude login.
    fn on_api_key() -> String {
        SUBSCRIPTION.replace("subscription", concat!("api", "_key"))
    }

    fn made_up(name: &str) -> String {
        ["sk-", "ant-", "api", "03-", name].concat()
    }

    /// The error output the Run `run` recorded, its records joined.
    fn recorded(fixture: &Fixture, run: &str) -> Result<String, Box<dyn Error>> {
        let mut text = String::new();
        for error in fixture.of("run.error", run)? {
            if error["code"] == CODE {
                assert_eq!(error["class"], "worker", "{error}");
                let message = error["message"].as_str().ok_or("no message")?;
                assert!(message.chars().count() <= 500, "{error}");
                text.push_str(message);
            }
        }
        Ok(text)
    }

    /// The hub's answer to `eawf run show` of the ended Run `run`, or to
    /// `eawf run list`. The hub answers a moment after the log file holds the
    /// ending, so a Run still shown as running is asked for again.
    async fn shown(fixture: &Fixture, run: Option<&str>) -> Result<Value, Box<dyn Error>> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let params = json!({"route": "run.detail", "key": run});
            let answer = fixture.call("projection.read", params).await?;
            if answer["rows"][0]["status"]["value"] != "RUNNING" {
                return Ok(answer);
            }
            if tokio::time::Instant::now() > deadline {
                return Err(format!("the Run stays running: {answer}").into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_error_output_of_a_crash_is_recorded_and_shown() -> TestResult {
        let worker = shell_worker("echo 'cannot start:' >&2; echo '  no \"form\"' >&2; exit 1")?;
        let fixture = Fixture::new(worker, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        assert_eq!(fixture.ended(&run).await?["exit_class"], "crash");

        let lines = "cannot start:\n  no \"form\"";
        assert_eq!(recorded(&fixture, &run)?, lines);
        let answer = shown(&fixture, Some(&run)).await?;
        assert_eq!(
            answer["rows"][0]["facts"]["error_output"], lines,
            "{answer}"
        );
        // A list of Runs does not carry it.
        let list = shown(&fixture, None).await?;
        assert_eq!(list["rows"][0]["facts"], json!({}), "{list}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_error_output_of_1_mib_blocks_nothing_and_leaves_at_most_4_kib() -> TestResult {
        let worker = shell_worker(
            "head -c 1048576 /dev/zero | tr '\\0' x >&2; echo ' the last line' >&2; exit 1",
        )?;
        let fixture = Fixture::new(worker, SUBSCRIPTION).await?;
        let started = tokio::time::Instant::now();
        let run = fixture.run().await?;

        assert_eq!(fixture.ended(&run).await?["exit_class"], "crash");

        assert!(started.elapsed() < Duration::from_secs(30));
        let text = recorded(&fixture, &run)?;
        assert_eq!(text.len(), 4096);
        assert!(text.ends_with("x the last line"), "{text}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_error_output_of_a_completed_run_is_not_recorded() -> TestResult {
        let worker = shell_worker(
            r#"head -c 1048576 /dev/zero | tr '\0' x >&2; echo noise >&2; exec "$0" report"#,
        )?;
        let fixture = Fixture::new(worker, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        assert_eq!(fixture.ended(&run).await?["status"], "COMPLETED");

        assert!(fixture.of("run.error", &run)?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_error_output_of_a_run_without_a_report_is_recorded() -> TestResult {
        let worker = shell_worker(r#"echo 'form refused' >&2; exec "$0" no_report"#)?;
        let fixture = Fixture::new(worker, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        assert_eq!(fixture.ended(&run).await?["exit_class"], "no_report");

        assert_eq!(recorded(&fixture, &run)?, "form refused");
        Ok(())
    }

    /// `claude auth status` runs before the worker of a `claude -p` Run, and
    /// its failure ends the Run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_error_output_of_a_failed_login_check_is_recorded() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let bin = tempfile::tempdir()?;
        let claude = bin.path().join("claude");
        fs::write(
            &claude,
            "#!/bin/sh\necho \"no login: $CLAUDE_CODE_OAUTH_TOKEN\" >&2\nexit 1\n",
        )?;
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755))?;
        let layer = format!("{SUBSCRIPTION}[providers.claude]\ndriver = \"cli\"\n");
        let fixture = Fixture::with(Launcher::Drivers, &layer, |workers| {
            workers.env.insert("PATH".into(), bin.path().into());
        })
        .await?;
        let run = fixture.run().await?;

        assert_eq!(fixture.ended(&run).await?["status"], "FAILED");

        assert_eq!(recorded(&fixture, &run)?, format!("no login: {REDACTED}"));
        Ok(())
    }

    /// The first turn prints and ends at its turn cap; the salvage turn
    /// plays the scenario `$SECOND`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_error_output_of_a_capped_turn_is_kept_unless_the_salvage_reports() -> TestResult
    {
        for (second, text) in [("report", ""), ("no_report", "first turn")] {
            let root = tempfile::tempdir()?;
            let mark = fs::canonicalize(root.path())?.join("mark");
            let worker = shell_worker(&format!(
                r#"if [ -e '{0}' ]; then exec "$0" {second}; fi; : > '{0}'; echo 'first turn' >&2; exec "$0" error_max_turns"#,
                mark.display()
            ))?;
            let fixture = Fixture::new(worker, SUBSCRIPTION).await?;
            let run = fixture.run().await?;

            assert_eq!(fixture.ended(&run).await?["exit_class"], "turn_cap");

            assert_eq!(fixture.of("run.launch", &run)?.len(), 2, "{second}");
            assert_eq!(recorded(&fixture, &run)?, text, "{second}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_error_output_held_by_a_left_process_does_not_hold_up_the_end() -> TestResult {
        // The left process keeps only the error output, and one of the two
        // writes to it without a pause.
        for left in ["sleep 45", "sh -c 'while echo tick >&2; do :; done'"] {
            let worker = shell_worker(&format!(
                "echo 'the cause' >&2; setsid {left} </dev/null >/dev/null & sleep 0.2; exit 1"
            ))?;
            let fixture = Fixture::new(worker, SUBSCRIPTION).await?;
            let started = tokio::time::Instant::now();
            let run = fixture.run().await?;

            assert_eq!(fixture.ended(&run).await?["exit_class"], "crash");

            let took = started.elapsed();
            assert!(took < Duration::from_secs(8), "{left}: {took:?}");
            assert!(!recorded(&fixture, &run)?.is_empty(), "{left}");
        }
        Ok(())
    }

    /// A worker that prints the value of `variable` whole, over two writes,
    /// broken by a colour, and at last up to its middle, then exits 1.
    fn printer(variable: &str) -> Result<Launcher, Box<dyn Error>> {
        shell_worker(&format!(
            r#"s=${variable}; h=${{s%"${{s#????????????????????}}"}}; t=${{s#????????????????????}}
echo "whole $s" >&2; printf 'two %s' "$h" >&2; sleep 0.2; echo "$t" >&2
printf 'red %s\033[31m\n%s\n' "$h" "$t" >&2; printf 'cut %s' "$h" >&2; exit 1"#
        ))
    }

    /// The Runs play on this test's one thread, whose log is kept down to
    /// the trace level.
    #[tokio::test]
    async fn error_output_holds_no_secret_in_a_record_a_log_line_or_an_answer() -> TestResult {
        let on_key = on_api_key();
        for (variable, layer) in [
            ("CLAUDE_CODE_OAUTH_TOKEN", SUBSCRIPTION),
            ("ANTHROPIC_API_KEY", on_key.as_str()),
        ] {
            let log = Log::default();
            let writer = log.clone();
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_ansi(false)
                    .with_max_level(tracing::Level::TRACE)
                    .with_writer(move || writer.clone())
                    .finish(),
            );
            let secret = made_up("printed-0123456789-abcdef");
            let fixture = Fixture::with(printer(variable)?, layer, |workers| {
                if layer == SUBSCRIPTION {
                    fs::write(&workers.claude_token, &secret).unwrap();
                } else {
                    workers.env.insert(variable.into(), (&secret).into());
                }
            })
            .await?;
            tracing::trace!("the log is kept");

            let run = fixture.run().await?;

            assert_eq!(fixture.ended(&run).await?["exit_class"], "crash");
            assert_eq!(
                recorded(&fixture, &run)?,
                format!("whole {REDACTED}\ntwo {REDACTED}\nred {REDACTED}\ncut {REDACTED}"),
                "{variable}"
            );
            let answer = shown(&fixture, Some(&run)).await?.to_string();
            assert!(answer.contains("whole"), "{answer}");
            let base = fixture.main.parent().ok_or("no parent")?;
            let own = &fixture.hub.workers.claude_token;
            for part in [&secret[..20], &secret[20..]] {
                for file in files_with(base, part)? {
                    assert_eq!(&file, own, "{variable}");
                }
                // No message shows the text, as a leak would be in it.
                assert!(!answer.contains(part), "{variable}: answer");
                let log = log.text();
                assert!(!log.is_empty() && !log.contains(part), "{variable}: log");
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn error_output_holds_no_secret_cut_by_the_size_limit_of_a_run() -> TestResult {
        let secret = made_up("limit-0123456789-abcdef");
        // 4,096 bytes from the end lie in the middle of the token.
        let worker = shell_worker(
            r#"printf 'login %s' "$CLAUDE_CODE_OAUTH_TOKEN" >&2; head -c 4080 /dev/zero | tr '\0' x >&2; exit 1"#,
        )?;
        let fixture = Fixture::with(worker, SUBSCRIPTION, |workers| {
            fs::write(&workers.claude_token, &secret).unwrap();
        })
        .await?;
        let run = fixture.run().await?;

        assert_eq!(fixture.ended(&run).await?["exit_class"], "crash");

        let text = recorded(&fixture, &run)?;
        assert_eq!(text, format!("login {REDACTED}{}", "x".repeat(4080)));
        Ok(())
    }
}
