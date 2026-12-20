//! The line detectors of the leak scan and the identity allow-list.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use regex::Regex;
use sha2::{Digest, Sha256};

use super::{DENY_ENV, Kind};

/// The allow-list of the CI identity step, verbatim: a GitHub users-noreply
/// address with an optional `[bot]` login, or the bare GitHub noreply
/// address.
const IDENTITY_ALLOWED: &str =
    r"^([0-9]+\+[A-Za-z0-9-]+(\[bot\])?@users\.noreply\.github\.com|noreply@github\.com)$";

/// The no-reply co-author addresses commit trailers carry.
const BOT_CO_AUTHORS: [&str; 2] = ["noreply@anthropic.com", "noreply@openai.com"];

/// Second-level domains reserved for documentation (RFC 2606).
const RESERVED_DOMAINS: [&str; 3] = ["example.com", "example.org", "example.net"];

/// Top-level domains reserved for testing and documentation (RFC 2606, RFC 6761).
const RESERVED_TLDS: [&str; 4] = ["example", "invalid", "test", "localhost"];

/// An address whose top-level domain is letters only, so `package@1.2.3`
/// never matches, and which needs a local part, so a decorator or an npm
/// scope never matches.
const EMAIL: &str =
    r"[A-Za-z0-9._%+-]+@((?:[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?\.)+[A-Za-z]{2,63})\b";

/// A path under a Unix home, Users, srv or mnt root. The character before
/// the slash must not continue a word or a relative path, so a nested
/// `srv` folder or a URL path segment is not a root.
const UNIX_PATH: &str = r"(?:^|[^A-Za-z0-9_.~-])/(?:home|Users|srv|mnt)/[A-Za-z0-9._-]";

/// A Windows drive Users path, with plain, doubled (JSON-escaped) or forward
/// separators.
const WINDOWS_PATH: &str =
    r"(?:^|[^A-Za-z0-9])[A-Za-z]:(?:\\{1,2}|/)(?i:users)(?:\\{1,2}|/)[A-Za-z0-9._-]";

/// A name under a private suffix: local, lan, internal, home.arpa or the
/// Tailscale tailnet suffix, captured as group 1. A following word
/// character or `(` means a longer name or a method call, and a following
/// dot and word character a further label or a file extension, as in
/// `settings.local.json`; none of these is a hostname. A dot that ends a
/// sentence still is.
const PRIVATE_NAME: &str = r"(?i)(?:^|[^A-Za-z0-9-])((?:[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\.)+(?:local|lan|internal|home\.arpa|ts\.net))(?:$|[^A-Za-z0-9_(.-]|\.(?:$|[^A-Za-z0-9_-]))";

/// A maximal run of dot-separated numbers; only a run of four parts that
/// each fit in a byte is an IPv4 address, so versions are not.
const DOTTED_NUMBERS: &str = r"[0-9]+(?:\.[0-9]+)+";

/// A maximal run of hostname label characters, the token the deny list
/// is compared with.
const LABEL: &str = r"[A-Za-z0-9-]+";

/// The sha256 digests of tokens that are reported as hostnames.
#[derive(Debug, Default)]
pub struct DenyList(BTreeSet<[u8; 32]>);

impl DenyList {
    /// Parses the value of `EAWF_LEAK_DENY_SHA256`.
    ///
    /// `value` is a comma list of 64-hex sha256 digests, each of a lowercase
    /// token; blanks around entries and empty entries are ignored, and an
    /// unset variable is an empty list.
    ///
    /// # Errors
    ///
    /// Returns an error naming the position of an entry that is not 64 hex
    /// characters.
    pub fn parse(value: Option<&str>) -> Result<Self> {
        let mut digests = BTreeSet::new();
        let entries = value.unwrap_or_default().split(',').map(str::trim);
        for (position, entry) in entries.filter(|entry| !entry.is_empty()).enumerate() {
            digests.insert(
                decode_digest(entry).with_context(|| {
                    format!("{DENY_ENV} entry {} is not a sha256", position + 1)
                })?,
            );
        }
        Ok(Self(digests))
    }
}

/// Decodes 64 hex characters, in either case, into 32 bytes.
fn decode_digest(hex: &str) -> Result<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        bail!("expected 64 hex characters, found {}", bytes.len());
    }
    if !bytes.iter().all(u8::is_ascii_hexdigit) {
        bail!("found a character that is not hex");
    }
    let mut digest = [0_u8; 32];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (slot, pair) in digest.iter_mut().zip(pairs) {
        let text = std::str::from_utf8(pair).context("hex digits are ASCII")?;
        *slot = u8::from_str_radix(text, 16).context("hex digits parse")?;
    }
    Ok(digest)
}

/// The compiled detectors, built once per run.
#[derive(Debug)]
pub struct Detector {
    identity: Regex,
    email: Regex,
    unix_path: Regex,
    windows_path: Regex,
    private_name: Regex,
    dotted_numbers: Regex,
    label: Regex,
    deny: DenyList,
}

impl Detector {
    /// Compiles the detectors.
    ///
    /// `deny` holds the digests of tokens to report as hostnames.
    ///
    /// # Errors
    ///
    /// Returns an error when a pattern does not compile, which a test rules
    /// out for the patterns in this module.
    pub fn new(deny: DenyList) -> Result<Self> {
        Ok(Self {
            identity: Regex::new(IDENTITY_ALLOWED)?,
            email: Regex::new(EMAIL)?,
            unix_path: Regex::new(UNIX_PATH)?,
            windows_path: Regex::new(WINDOWS_PATH)?,
            private_name: Regex::new(PRIVATE_NAME)?,
            dotted_numbers: Regex::new(DOTTED_NUMBERS)?,
            label: Regex::new(LABEL)?,
            deny,
        })
    }

    /// Whether `email`, an author, committer or tagger address, passes the
    /// identity gate.
    pub fn is_allowed_identity(&self, email: &str) -> bool {
        self.identity.is_match(email)
    }

    /// The leak kinds `line` holds, each at most once, in the order
    /// personal email, absolute path, hostname.
    ///
    /// `rust` tells that the line comes from a Rust source file, where a
    /// dotted identifier in code is a field access, not a hostname.
    pub fn kinds_in(&self, line: &str, rust: bool) -> Vec<Kind> {
        let mut kinds = Vec::new();
        if self.has_personal_email(line) {
            kinds.push(Kind::PersonalEmail);
        }
        if self.unix_path.is_match(line) || self.windows_path.is_match(line) {
            kinds.push(Kind::AbsolutePath);
        }
        if self.has_hostname(line, rust) {
            kinds.push(Kind::Hostname);
        }
        kinds
    }

    fn has_personal_email(&self, line: &str) -> bool {
        self.email.captures_iter(line).any(|captures| {
            let address = captures[0].to_ascii_lowercase();
            let domain = captures[1].to_ascii_lowercase();
            !(self.identity.is_match(&address)
                || BOT_CO_AUTHORS.contains(&address.as_str())
                || is_reserved_domain(&domain))
        })
    }

    fn has_hostname(&self, line: &str, rust: bool) -> bool {
        self.private_name.captures_iter(line).any(|captures| {
            captures.get(1).is_some_and(|name| {
                !(rust && is_rust_field_access(line, name.start(), name.as_str()))
            })
        }) || self
            .dotted_numbers
            .find_iter(line)
            .any(|run| is_private_ipv4(run.as_str()))
            || (!self.deny.0.is_empty()
                && self.label.find_iter(line).any(|token| {
                    let digest = Sha256::digest(token.as_str().to_ascii_lowercase().as_bytes());
                    self.deny.0.contains(digest.as_slice())
                }))
    }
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

/// Whether `name`, a private-suffix match starting at byte `start` of a
/// Rust source line, is a field access: every label is an identifier and
/// the name lies in code.
fn is_rust_field_access(line: &str, start: usize, name: &str) -> bool {
    name.split('.')
        .all(|label| !label.contains('-') && !label.starts_with(|c: char| c.is_ascii_digit()))
        && in_rust_code(line, start)
}

/// Whether byte `at` of a Rust source line lies in code: outside a string
/// literal and before a line comment. Quotes are counted on this line
/// only, so a line inside a multi-line string, or after a `'"'` character
/// literal, is misread; a hostname there is then taken for a field access
/// only when every label is an identifier.
fn in_rust_code(line: &str, at: usize) -> bool {
    let bytes = line.as_bytes();
    let mut in_string = false;
    let mut escaped = false;
    for (index, &byte) in bytes[..at].iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if byte == b'"' {
            in_string = true;
        } else if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            return false;
        }
    }
    !in_string
}

/// Whether `run`, a run of dot-separated numbers, is an IPv4 address in the
/// RFC 1918 private or RFC 6598 shared ranges.
fn is_private_ipv4(run: &str) -> bool {
    let octets: Vec<u8> = run
        .split('.')
        .filter_map(|part| part.parse().ok())
        .collect();
    match (octets.as_slice(), run.split('.').count()) {
        ([a, b, _, _], 4) => {
            *a == 10
                || (*a == 172 && (16..=31).contains(b))
                || (*a == 192 && *b == 168)
                || (*a == 100 && (64..=127).contains(b))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Joins parts so no source line of this module reads as a leak.
    fn joined(parts: &[&str]) -> String {
        parts.concat()
    }

    fn ipv4(octets: [u16; 4]) -> String {
        octets.map(|octet| octet.to_string()).join(".")
    }

    fn detector() -> Detector {
        Detector::new(DenyList::default()).unwrap()
    }

    fn kinds(line: &str) -> Vec<Kind> {
        detector().kinds_in(line, false)
    }

    #[test]
    fn identity_allows_noreply_and_bot_forms_only() {
        let detector = detector();
        for allowed in [
            "12345+fixture@users.noreply.github.com",
            "41898282+github-actions[bot]@users.noreply.github.com",
            "noreply@github.com",
        ] {
            assert!(detector.is_allowed_identity(allowed), "{allowed}");
        }
        let noreply = "@users.noreply.github.com";
        for refused in [
            String::new(),
            joined(&["fixture", noreply]),
            joined(&["someone", "@", "example.com"]),
            joined(&["x12345+fixture", noreply]),
            joined(&["12345+fixture", noreply, ".evil"]),
        ] {
            assert!(!detector.is_allowed_identity(&refused), "{refused}");
        }
    }

    #[test]
    fn personal_email_needs_a_dot_tld_that_is_not_a_version() {
        let personal = joined(&["a.person", "@", "mail-box.co"]);
        assert_eq!(kinds(&format!("by {personal}.")), [Kind::PersonalEmail]);
        for quiet in [
            "eawf@0.1.0",
            "@scope/package@1.2.3",
            "    @pytest.fixture",
            "user@localhost",
            "@ alone",
        ] {
            assert!(kinds(quiet).is_empty(), "{quiet}");
        }
    }

    #[test]
    fn personal_email_skips_reserved_domains_and_allowed_addresses() {
        for domain in [
            "example.com",
            "EXAMPLE.org",
            "example.net",
            "ci.example.com",
            "build.example",
            "host.invalid",
            "box.test",
            "dev.localhost",
        ] {
            let line = joined(&["someone", "@", domain]);
            assert!(kinds(&line).is_empty(), "{domain}");
        }
        for address in [
            "noreply@anthropic.com",
            "noreply@openai.com",
            "12345+fixture@users.noreply.github.com",
            "noreply@github.com",
        ] {
            assert!(kinds(address).is_empty(), "{address}");
        }
        for near_miss in ["example.co", "notexample.com", "example.com.co"] {
            let line = joined(&["someone", "@", near_miss]);
            assert_eq!(kinds(&line), [Kind::PersonalEmail], "{near_miss}");
        }
    }

    #[test]
    fn absolute_path_matches_each_root_and_windows_users() {
        for root in ["home", "Users", "srv", "mnt"] {
            let line = joined(&["cwd=\"/", root, "/alice/eawf\""]);
            assert_eq!(kinds(&line), [Kind::AbsolutePath], "{root}");
        }
        assert_eq!(kinds(&joined(&["/", "srv/x"])), [Kind::AbsolutePath]);
        assert_eq!(
            kinds(&joined(&["file:///", "home/a"])),
            [Kind::AbsolutePath]
        );
        for windows in [
            joined(&["C:", r"\Users\alice"]),
            joined(&["\"D:", r#"\\users\\alice""#]),
            joined(&["c:/", "Users/alice"]),
        ] {
            assert_eq!(kinds(&windows), [Kind::AbsolutePath], "{windows}");
        }
    }

    #[test]
    fn absolute_path_skips_nested_relative_and_bare_roots() {
        for quiet in [
            joined(&["/usr/", "srv/data"]),
            joined(&["host/", "srv/data"]),
            joined(&["./", "home/alice"]),
            joined(&["~/", "srv/x"]),
            joined(&["/", "home/"]),
            joined(&["/", "home/<user>"]),
            joined(&["/", "homes/alice"]),
            joined(&["C:", r"\Program Files\x"]),
        ] {
            assert!(kinds(&quiet).is_empty(), "{quiet}");
        }
    }

    #[test]
    fn hostname_matches_each_private_suffix() {
        for suffix in ["local", "lan", "internal", "home.arpa", "ts.net", "LOCAL"] {
            let line = joined(&["ssh box-1.", suffix, " now"]);
            assert_eq!(kinds(&line), [Kind::Hostname], "{suffix}");
        }
        assert_eq!(kinds(&joined(&["box.", "local"])), [Kind::Hostname]);
    }

    #[test]
    fn hostname_skips_longer_names_and_method_calls() {
        for quiet in [
            joined(&["dev.", "localhost"]),
            joined(&["state.", "internal()"]),
            joined(&["a.", "local_x"]),
            joined(&[".ea/", "local/research"]),
            "local".to_owned(),
        ] {
            assert!(kinds(&quiet).is_empty(), "{quiet}");
        }
    }

    #[test]
    fn hostname_skips_a_further_extension_but_not_a_final_dot() {
        for quiet in [
            joined(&["CLAUDE.", "local.md"]),
            joined(&["settings.", "local.json"]),
            joined(&["box.", "lan.example"]),
        ] {
            assert!(kinds(&quiet).is_empty(), "{quiet}");
        }
        for loud in [
            joined(&["ssh box.", "local."]),
            joined(&["box.", "local. Then"]),
        ] {
            assert_eq!(kinds(&loud), [Kind::Hostname], "{loud}");
        }
    }

    #[test]
    fn hostname_in_rust_skips_field_access_in_code_only() {
        let detector = detector();
        let field = joined(&["let a = inputs.", "local;"]);
        for quiet in [
            field.clone(),
            joined(&["f(&self.layers.", "local)"]),
            joined(&["let q = \"\\\"\"; ea.", "local"]),
        ] {
            assert!(detector.kinds_in(&quiet, true).is_empty(), "{quiet}");
        }
        for loud in [
            joined(&["\"nas.", "local\""]),
            joined(&["// nas.", "local"]),
            joined(&["\"a\\\" nas.", "local\""]),
            joined(&["let h = box-1.", "local;"]),
        ] {
            assert_eq!(detector.kinds_in(&loud, true), [Kind::Hostname], "{loud}");
        }
        assert_eq!(detector.kinds_in(&field, false), [Kind::Hostname]);
    }

    #[test]
    fn hostname_matches_private_and_shared_ranges_at_their_edges() {
        for inside in [
            [10, 0, 0, 1],
            [172, 16, 0, 1],
            [172, 31, 255, 255],
            [192, 168, 1, 1],
            [100, 64, 0, 1],
            [100, 127, 0, 1],
        ] {
            assert_eq!(kinds(&ipv4(inside)), [Kind::Hostname], "{inside:?}");
        }
        for outside in [
            [172, 15, 0, 1],
            [172, 32, 0, 1],
            [192, 169, 1, 1],
            [100, 63, 0, 1],
            [100, 128, 0, 1],
            [8, 8, 8, 8],
            [10, 0, 0, 256],
        ] {
            assert!(kinds(&ipv4(outside)).is_empty(), "{outside:?}");
        }
        assert!(kinds(&format!("{}.4", ipv4([10, 1, 2, 3]))).is_empty());
        assert!(kinds("10.1.2").is_empty());
        let second = format!("{},{}", ipv4([8, 8, 8, 8]), ipv4([10, 0, 0, 1]));
        assert_eq!(kinds(&second), [Kind::Hostname]);
    }

    #[test]
    fn hostname_matches_a_denied_token_in_any_case() {
        let digest: String = Sha256::digest(b"quillon-box")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let deny = DenyList::parse(Some(&format!(" ,{},", digest.to_uppercase()))).unwrap();
        let detector = Detector::new(deny).unwrap();
        assert_eq!(
            detector.kinds_in("{\"hostname\":\"Quillon-Box\"}", false),
            [Kind::Hostname]
        );
        assert!(detector.kinds_in("quillon-boxes", false).is_empty());
        assert!(detector.kinds_in("quillon", false).is_empty());
    }

    #[test]
    fn deny_list_refuses_an_entry_that_is_not_a_sha256() {
        assert!(DenyList::parse(None).unwrap().0.is_empty());
        assert!(DenyList::parse(Some("")).unwrap().0.is_empty());
        let short = "a".repeat(63);
        let long = "a".repeat(65);
        let not_hex = "g".repeat(64);
        for bad in [short.as_str(), long.as_str(), not_hex.as_str(), "é"] {
            assert!(DenyList::parse(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn one_line_reports_each_kind_once_in_order() {
        let line = joined(&[
            "{\"by\":\"a.person",
            "@",
            "mail-box.co\",\"host\":\"box.",
            "local\",\"cwd\":\"/",
            "srv/a\",\"again\":\"/",
            "home/b\"}",
        ]);
        assert_eq!(
            kinds(&line),
            [Kind::PersonalEmail, Kind::AbsolutePath, Kind::Hostname]
        );
    }
}
