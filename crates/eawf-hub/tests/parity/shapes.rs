//! The value shapes the normaliser recognises, written as small patterns
//! over characters: a backtracking matcher with the few regular-expression
//! forms the recorded rules use (literals, counted character classes,
//! optional and repeated groups, alternatives and word boundaries).
//!
//! The recorded rules are Python regular expressions; each pattern below
//! names the expression it ports, so a rule can be checked against the
//! recording tools by eye.

use Atom::{Alt, Boundary, Lit, Opt, Rep, Star};
use Class::{Among, ClockPart, Digit, Hex, Lower, LowerOrDash, Space, Upper, Word};

/// A set of characters one position may hold.
#[derive(Clone, Copy, Debug)]
pub enum Class {
    /// `\d`
    Digit,
    /// `[0-9a-f]`
    Hex,
    /// `[A-Z]`
    Upper,
    /// `[a-z]`
    Lower,
    /// `[a-z-]`
    LowerOrDash,
    /// `\w`
    Word,
    /// `\s`
    Space,
    /// `[\d:.]`
    ClockPart,
    /// One of the characters listed.
    Among(&'static str),
}

impl Class {
    fn holds(self, c: char) -> bool {
        match self {
            Self::Digit => c.is_ascii_digit(),
            Self::Hex => c.is_ascii_digit() || ('a'..='f').contains(&c),
            Self::Upper => c.is_ascii_uppercase(),
            Self::Lower => c.is_ascii_lowercase(),
            Self::LowerOrDash => c.is_ascii_lowercase() || c == '-',
            Self::Word => is_word(c),
            Self::Space => c.is_whitespace(),
            Self::ClockPart => c.is_ascii_digit() || c == ':' || c == '.',
            Self::Among(set) => set.contains(c),
        }
    }
}

/// One element of a pattern.
#[derive(Clone, Copy, Debug)]
pub enum Atom {
    /// The text itself.
    Lit(&'static str),
    /// Between `min` and `max` characters of the class, as many as fit
    /// first.
    Rep(Class, usize, usize),
    /// The group once, else not at all.
    Opt(&'static [Atom]),
    /// The group as often as it matches, at least once each time.
    Star(&'static [Atom]),
    /// The first alternative that lets the rest match.
    Alt(&'static [&'static [Atom]]),
    /// `\b`: a word character on exactly one side.
    Boundary,
}

/// The continuation a partial match hands its end position to.
type Then<'a> = &'a mut dyn FnMut(usize) -> Option<usize>;

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Matches `atoms` at `pos` and hands each end position, in priority
/// order, to `then` until it accepts one.
fn run(atoms: &[Atom], text: &[char], pos: usize, then: Then<'_>) -> Option<usize> {
    let Some((first, rest)) = atoms.split_first() else {
        return then(pos);
    };
    match *first {
        Atom::Lit(lit) => {
            let mut at = pos;
            for c in lit.chars() {
                if text.get(at) != Some(&c) {
                    return None;
                }
                at += 1;
            }
            run(rest, text, at, then)
        }
        Atom::Rep(class, min, max) => {
            let fits = text
                .get(pos..)
                .unwrap_or_default()
                .iter()
                .take(max)
                .take_while(|c| class.holds(**c))
                .count();
            (min..=fits)
                .rev()
                .find_map(|count| run(rest, text, pos + count, then))
        }
        Atom::Opt(group) => {
            let with = run(group, text, pos, &mut |end| run(rest, text, end, then));
            with.or_else(|| run(rest, text, pos, then))
        }
        Atom::Star(group) => star(group, rest, text, pos, then),
        Atom::Alt(options) => options
            .iter()
            .find_map(|option| run(option, text, pos, &mut |end| run(rest, text, end, then))),
        Atom::Boundary => {
            let before = pos.checked_sub(1).and_then(|at| text.get(at));
            let after = text.get(pos);
            if before.is_some_and(|c| is_word(*c)) == after.is_some_and(|c| is_word(*c)) {
                None
            } else {
                run(rest, text, pos, then)
            }
        }
    }
}

/// Matches `group` as often as it advances, then `rest`, preferring more
/// repetitions.
fn star(
    group: &'static [Atom],
    rest: &[Atom],
    text: &[char],
    pos: usize,
    then: Then<'_>,
) -> Option<usize> {
    let more = run(group, text, pos, &mut |end| {
        if end > pos {
            star(group, rest, text, end, then)
        } else {
            None
        }
    });
    more.or_else(|| run(rest, text, pos, then))
}

/// Whether `pattern` matches the whole of `text`.
pub fn is_match(pattern: &[Atom], text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    run(pattern, &chars, 0, &mut |end| (end == len).then_some(end)).is_some()
}

/// Replaces every leftmost, non-overlapping match of `pattern` in `text`
/// with what `with` makes of the matched text, as Python's `re.sub` does.
pub fn replace_all(pattern: &[Atom], text: &str, with: impl Fn(&str) -> String) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while pos < chars.len() {
        match run(pattern, &chars, pos, &mut Some) {
            Some(end) if end > pos => {
                let matched: String = chars.get(pos..end).unwrap_or_default().iter().collect();
                out.push_str(&with(&matched));
                pos = end;
            }
            _ => {
                if let Some(c) = chars.get(pos) {
                    out.push(*c);
                }
                pos += 1;
            }
        }
    }
    out
}

const fn digits(n: usize) -> Atom {
    Rep(Digit, n, n)
}

const fn hex(n: usize) -> Atom {
    Rep(Hex, n, n)
}

/// `\.\d+` or `[.,]\d+`, the fraction of a time.
const FRACTION: &[Atom] = &[Lit("."), Rep(Digit, 1, usize::MAX)];
const FRACTION_OR_COMMA: &[Atom] = &[Rep(Among(".,"), 1, 1), Rep(Digit, 1, usize::MAX)];
/// `[+-]\d{2}:\d{2}`
const OFFSET: &[Atom] = &[Rep(Among("+-"), 1, 1), digits(2), Lit(":"), digits(2)];
/// `(Z|[+-]\d{2}:\d{2})`
const ZONE: &[Atom] = &[Alt(&[&[Lit("Z")], OFFSET])];
const UUID: &[Atom] = &[
    hex(8),
    Lit("-"),
    hex(4),
    Lit("-"),
    hex(4),
    Lit("-"),
    hex(4),
    Lit("-"),
    hex(12),
];

/// `\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})?`,
/// anchored: an RFC 3339 date-time (N1).
pub const TIME_VALUE: &[Atom] = &[
    digits(4),
    Lit("-"),
    digits(2),
    Lit("-"),
    digits(2),
    Rep(Among("T "), 1, 1),
    digits(2),
    Lit(":"),
    digits(2),
    Lit(":"),
    digits(2),
    Opt(FRACTION),
    Opt(ZONE),
];

/// The whole-value shapes of N5, N4, N3 and N1 in the recorded order: the
/// first that matches the start of a string replaces the whole string.
pub const VALUE_SHAPES: &[(&[Atom], &str)] = &[
    // ^sha256:[0-9a-f]{64}$
    (&[Lit("sha256:"), hex(64)], "<sha256>"),
    // ^[0-9a-f]{64}$
    (&[hex(64)], "<hex64>"),
    // ^[0-9a-f]{40}$
    (&[hex(40)], "<git-oid>"),
    (UUID, "<uuid>"),
    // ^[A-Z]{2,6}-[0-9a-f]{12}$
    (&[Rep(Upper, 2, 6), Lit("-"), hex(12)], "<event-id>"),
    // ^(root|gen)-[0-9a-f]{16}$
    (
        &[Alt(&[&[Lit("root")], &[Lit("gen")]]), Lit("-"), hex(16)],
        "<generated-id>",
    ),
    // ^evt-[0-9a-f]{32}$
    (&[Lit("evt-"), hex(32)], "<event-id>"),
    // ^[0-9a-f]{32}$
    (&[hex(32)], "<hex32>"),
    // ^[a-z][a-z-]*-[0-9a-f]{64}$
    (
        &[
            Rep(Lower, 1, 1),
            Rep(LowerOrDash, 0, usize::MAX),
            Lit("-"),
            hex(64),
        ],
        "<prefixed-hex64>",
    ),
    // ^EVT-[0-9a-f]{32}$
    (&[Lit("EVT-"), hex(32)], "<event-id>"),
    // ^\d+@\d{4}-\d{2}-\d{2}T[\d:.]+[+-]\d{2}:\d{2}$
    (
        &[
            Rep(Digit, 1, usize::MAX),
            Lit("@"),
            digits(4),
            Lit("-"),
            digits(2),
            Lit("-"),
            digits(2),
            Lit("T"),
            Rep(ClockPart, 1, usize::MAX),
            Rep(Among("+-"), 1, 1),
            digits(2),
            Lit(":"),
            digits(2),
        ],
        "<daemon-instance>",
    ),
    // ^\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}Z$
    (
        &[
            digits(4),
            Lit("-"),
            digits(2),
            Lit("-"),
            digits(2),
            Lit("T"),
            digits(2),
            Lit("-"),
            digits(2),
            Lit("-"),
            digits(2),
            Lit("Z"),
        ],
        "<time>",
    ),
];

/// How an inline shape rewrites its match.
#[derive(Clone, Copy, Debug)]
pub enum Token {
    /// The match becomes this text.
    Fixed(&'static str),
    /// A duration key in embedded JSON: the key and colon stay, the number
    /// becomes the quoted `<duration>`.
    DurationValue,
}

impl Token {
    /// The replacement of `matched`.
    pub fn apply(self, matched: &str) -> String {
        match self {
            Self::Fixed(token) => token.to_owned(),
            Self::DurationValue => {
                // The key holds word characters only, so the first colon is
                // the one after it; the number follows the spaces after it.
                let colon = matched.find(':').map_or(matched.len(), |at| at + 1);
                let (key, tail) = matched.split_at(colon);
                let spaces = tail.len() - tail.trim_start().len();
                format!("{key}{}\"<duration>\"", &tail[..spaces])
            }
        }
    }
}

/// The inline shapes of N4, N1 and N2, applied in this order to a string
/// longer than 20 characters and to an object key as long, each wherever
/// it occurs.
pub const INLINE_SHAPES: &[(&[Atom], Token)] = &[
    // \b<uuid>\b
    (
        &[
            Boundary,
            hex(8),
            Lit("-"),
            hex(4),
            Lit("-"),
            hex(4),
            Lit("-"),
            hex(4),
            Lit("-"),
            hex(12),
            Boundary,
        ],
        Token::Fixed("<uuid>"),
    ),
    // \b[0-9a-f]{48}\b
    (&[Boundary, hex(48), Boundary], Token::Fixed("<hex48>")),
    // evt-[0-9a-f]{32}
    (&[Lit("evt-"), hex(32)], Token::Fixed("<event-id>")),
    // \b[0-9a-f]{32}\b
    (&[Boundary, hex(32), Boundary], Token::Fixed("<hex32>")),
    // \b[A-Z]{2,6}-[0-9a-f]{12}\b
    (
        &[Boundary, Rep(Upper, 2, 6), Lit("-"), hex(12), Boundary],
        Token::Fixed("<event-id>"),
    ),
    // \b(root|gen)-[0-9a-f]{16}\b
    (
        &[
            Boundary,
            Alt(&[&[Lit("root")], &[Lit("gen")]]),
            Lit("-"),
            hex(16),
            Boundary,
        ],
        Token::Fixed("<generated-id>"),
    ),
    // \d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}([.,]\d+)?(Z|[+-]\d{2}:\d{2})?
    (
        &[
            digits(4),
            Lit("-"),
            digits(2),
            Lit("-"),
            digits(2),
            Rep(Among("T "), 1, 1),
            digits(2),
            Lit(":"),
            digits(2),
            Lit(":"),
            digits(2),
            Opt(FRACTION_OR_COMMA),
            Opt(ZONE),
        ],
        Token::Fixed("<time>"),
    ),
    // \b\d{2}:\d{2}(:\d{2})?\b
    (
        &[
            Boundary,
            digits(2),
            Lit(":"),
            digits(2),
            Opt(&[Lit(":"), digits(2)]),
            Boundary,
        ],
        Token::Fixed("<clock>"),
    ),
    // \b\d+[dhms](?: \d+[dhms])* old\b
    (
        &[
            Boundary,
            Rep(Digit, 1, usize::MAX),
            Rep(Among("dhms"), 1, 1),
            Star(&[
                Lit(" "),
                Rep(Digit, 1, usize::MAX),
                Rep(Among("dhms"), 1, 1),
            ]),
            Lit(" old"),
            Boundary,
        ],
        Token::Fixed("<age> old"),
    ),
    // \bsilent \d+s\b
    (
        &[
            Boundary,
            Lit("silent "),
            Rep(Digit, 1, usize::MAX),
            Lit("s"),
            Boundary,
        ],
        Token::Fixed("silent <duration>"),
    ),
    // ("(?:uptime\w*|elapsed\w*|duration\w*|\w+_seconds|\w+_ms)":\s*)-?\d+(?:\.\d+)?
    (
        &[
            Lit("\""),
            Alt(&[
                &[Lit("uptime"), Rep(Word, 0, usize::MAX)],
                &[Lit("elapsed"), Rep(Word, 0, usize::MAX)],
                &[Lit("duration"), Rep(Word, 0, usize::MAX)],
                &[Rep(Word, 1, usize::MAX), Lit("_seconds")],
                &[Rep(Word, 1, usize::MAX), Lit("_ms")],
            ]),
            Lit("\":"),
            Rep(Space, 0, usize::MAX),
            Opt(&[Lit("-")]),
            Rep(Digit, 1, usize::MAX),
            Opt(FRACTION),
        ],
        Token::DurationValue,
    ),
    // \b20\d{2}-\d{2}-\d{2}\b
    (
        &[
            Boundary,
            Lit("20"),
            digits(2),
            Lit("-"),
            digits(2),
            Lit("-"),
            digits(2),
            Boundary,
        ],
        Token::Fixed("<date>"),
    ),
    // \b[0-9a-f]{40}\b
    (&[Boundary, hex(40), Boundary], Token::Fixed("<git-oid>")),
    // \b[0-9a-f]{12}\b
    (&[Boundary, hex(12), Boundary], Token::Fixed("<hex12>")),
];

/// Applies every inline shape to `text`, in order.
pub fn inline(text: &str) -> String {
    INLINE_SHAPES
        .iter()
        .fold(text.to_owned(), |text, (pattern, token)| {
            replace_all(pattern, &text, |matched| token.apply(matched))
        })
}
