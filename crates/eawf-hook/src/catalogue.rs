//! The message catalogue and the only writer to standard output and
//! standard error. Every string the hook shows a host or the operator is
//! the rendering of one entry, filled from the typed fields of a
//! [`Message`]; the writers take a `Message`, so no other text can reach
//! the host.
//!
//! The module links only the standard library and `serde_json`, so the
//! contract tests compile it as it stands and compare the binary's output
//! with these entries.

use std::io::Write as _;

/// One catalogue entry, with the fields of a command-line catalogue
/// entry. `<name>` in `message` or `remediation` is a slot that the
/// [`Message`] variant of the entry fills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// The stable id the prose checker and the docs name.
    pub message_id: &'static str,
    /// What happened.
    pub message: &'static str,
    /// What the reader does about it; empty when nothing is to be done.
    pub remediation: &'static str,
}

/// The SessionStart line of a 0.7 tree.
pub const LEGACY_LAYOUT: Entry = Entry {
    message_id: "legacy_layout",
    message: "eawf: this repository uses the eawf 0.7 layout",
    remediation: "run eawf import",
};

/// The SessionStart line of a tree written in a newer store format.
pub const STORE_FORMAT_NEWER: Entry = Entry {
    message_id: "store_format_newer",
    message: "eawf: <code> is store format <found>; this eawf <version> reads up to format <max>",
    remediation: "update eawf",
};

/// The SessionStart line of a managed tree this machine has not
/// registered.
pub const NOT_REGISTERED: Entry = Entry {
    message_id: "repo_not_registered",
    message: "eawf: <code> is not registered on this machine",
    remediation: "ask me to register it",
};

/// The SessionStart line of a hook entry an eawf 0.7 plugin installed.
pub const PLUGIN_STALE: Entry = Entry {
    message_id: "plugin_stale",
    message: "eawf: plugin 0.7 installed",
    remediation: "update the eawf plugin",
};

/// The standard error line of an infrastructure error, written with its
/// health row.
pub const HOOK_FAILED: Entry = Entry {
    message_id: "hook_failed",
    message: "eawf: hook <event> passed after <code>",
    remediation: "run eawf doctor hooks",
};

/// The reason of a guard deny, the PreToolUse answer that refuses a tool
/// call; `<reason>` and `<remedy>` are the typed refusal's sentences.
pub const GUARD_DENIED: Entry = Entry {
    message_id: "guard_denied",
    message: "eawf: <rule_id> refused this call: <reason>",
    remediation: "<remedy>",
};

/// Every entry, for the checks that compare output with the catalogue.
#[cfg(test)]
pub const ENTRIES: [Entry; 6] = [
    LEGACY_LAYOUT,
    STORE_FORMAT_NEWER,
    NOT_REGISTERED,
    PLUGIN_STALE,
    HOOK_FAILED,
    GUARD_DENIED,
];

/// One message: an entry and the typed values of its slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Message<'a> {
    /// [`LEGACY_LAYOUT`].
    LegacyLayout,
    /// [`STORE_FORMAT_NEWER`].
    StoreFormatNewer {
        /// The project code from `.ea/config.toml`.
        code: &'a str,
        /// The format the tree declares.
        found: u32,
        /// This binary's version.
        version: &'static str,
        /// The highest format this binary reads.
        max: u32,
    },
    /// [`NOT_REGISTERED`].
    NotRegistered {
        /// The project code from `.ea/config.toml`.
        code: &'a str,
    },
    /// [`PLUGIN_STALE`].
    PluginStale,
    /// [`HOOK_FAILED`].
    HookFailed {
        /// The event name, or `unknown` for an event the hook does not
        /// serve.
        event: &'static str,
        /// The health row's code.
        code: &'static str,
    },
    /// [`GUARD_DENIED`].
    GuardDenied {
        /// The rule id of the guard pattern.
        rule_id: &'static str,
        /// What the call would do.
        reason: &'a str,
        /// What to do instead.
        remedy: &'a str,
    },
}

impl Message<'_> {
    /// Returns the entry this message renders.
    #[must_use]
    pub const fn entry(&self) -> &'static Entry {
        match self {
            Self::LegacyLayout => &LEGACY_LAYOUT,
            Self::StoreFormatNewer { .. } => &STORE_FORMAT_NEWER,
            Self::NotRegistered { .. } => &NOT_REGISTERED,
            Self::PluginStale => &PLUGIN_STALE,
            Self::HookFailed { .. } => &HOOK_FAILED,
            Self::GuardDenied { .. } => &GUARD_DENIED,
        }
    }

    /// Returns the value of the slot `name`, or `None` for a name the
    /// entry does not hold.
    fn slot(&self, name: &str) -> Option<String> {
        match (self, name) {
            (Self::StoreFormatNewer { code, .. } | Self::NotRegistered { code }, "code") => {
                Some((*code).to_owned())
            }
            (Self::StoreFormatNewer { found, .. }, "found") => Some(found.to_string()),
            (Self::StoreFormatNewer { version, .. }, "version") => Some((*version).to_owned()),
            (Self::StoreFormatNewer { max, .. }, "max") => Some(max.to_string()),
            (Self::HookFailed { event, .. }, "event") => Some((*event).to_owned()),
            (Self::HookFailed { code, .. }, "code") => Some((*code).to_owned()),
            (Self::GuardDenied { rule_id, .. }, "rule_id") => Some((*rule_id).to_owned()),
            (Self::GuardDenied { reason, .. }, "reason") => Some((*reason).to_owned()),
            (Self::GuardDenied { remedy, .. }, "remedy") => Some((*remedy).to_owned()),
            _ => None,
        }
    }

    /// Returns the text: the filled message, then `; ` and the filled
    /// remediation when it is not empty.
    #[must_use]
    pub fn render(&self) -> String {
        let entry = self.entry();
        compose(&self.fill(entry.message), &self.fill(entry.remediation))
    }

    /// Replaces each `<name>` slot of `template` in one pass, so a value
    /// that itself holds `<...>` stays as it is.
    fn fill(&self, template: &str) -> String {
        let mut text = String::new();
        let mut rest = template;
        while let Some(open) = rest.find('<') {
            text.push_str(&rest[..open]);
            let after = &rest[open + 1..];
            match after
                .find('>')
                .and_then(|close| Some((close, self.slot(&after[..close])?)))
            {
                Some((close, value)) => {
                    text.push_str(&value);
                    rest = &after[close + 1..];
                }
                None => {
                    text.push('<');
                    rest = after;
                }
            }
        }
        text.push_str(rest);
        text
    }
}

/// Joins a message and its remediation as one rendering.
fn compose(message: &str, remediation: &str) -> String {
    if remediation.is_empty() {
        message.to_owned()
    } else {
        format!("{message}; {remediation}")
    }
}

/// Writes `message` as the `additionalContext` of the answer to `event`:
/// one JSON document on standard output. A host that closed the pipe gets
/// nothing, and the hook still exits 0.
pub fn emit_context(event: &'static str, message: &Message<'_>) {
    let answer = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": event,
            "additionalContext": message.render(),
        }
    });
    let _ = writeln!(std::io::stdout().lock(), "{answer}");
}

/// Writes `message` as the reason of the PreToolUse answer that denies
/// the tool call: one JSON document on standard output, ignoring a closed
/// pipe as [`emit_context`] does.
pub fn emit_deny(message: &Message<'_>) {
    let answer = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": message.render(),
        }
    });
    let _ = writeln!(std::io::stdout().lock(), "{answer}");
}

/// Writes the status line `rows` on standard output as they are; the
/// renderer draws them from typed segments, so they carry no free text.
pub fn emit_status_line(rows: &str) {
    let _ = std::io::stdout().lock().write_all(rows.as_bytes());
}

/// Writes the count of acknowledged hook failures on standard output, the
/// one line `eawf hook health ack` reads.
pub fn emit_count(count: u32) {
    let _ = writeln!(std::io::stdout().lock(), "{count}");
}

/// Writes `message` as one line on standard error, ignoring a closed
/// pipe as [`emit_context`] does.
pub fn emit_line(message: &Message<'_>) {
    let _ = writeln!(std::io::stderr().lock(), "{}", message.render());
}

/// Whether `text` is a rendering of `entry` with some non-empty value in
/// each slot that holds no line break.
#[cfg(test)]
pub fn renders(entry: &Entry, text: &str) -> bool {
    matches_template(&compose(entry.message, entry.remediation), text)
}

#[cfg(test)]
fn matches_template(template: &str, text: &str) -> bool {
    let Some(open) = template.find('<') else {
        return template == text;
    };
    let Some(close) = template[open..].find('>').map(|close| open + close) else {
        return template == text;
    };
    let (literal, rest) = (&template[..open], &template[close + 1..]);
    let Some(after) = text.strip_prefix(literal) else {
        return false;
    };
    // The slot takes 1 to n characters; try each split.
    after
        .char_indices()
        .skip(1)
        .map(|(at, _)| at)
        .chain([after.len()])
        .take_while(|&at| !after[..at].contains('\n'))
        .any(|at| matches_template(rest, &after[at..]))
}

#[cfg(test)]
mod tests {
    use super::{ENTRIES, GUARD_DENIED, Message, renders};

    /// One message per entry, in the order of [`ENTRIES`].
    const SAMPLES: [Message<'static>; 6] = [
        Message::LegacyLayout,
        Message::StoreFormatNewer {
            code: "ABC",
            found: 3,
            version: "0.1.0",
            max: 2,
        },
        Message::NotRegistered { code: "ABC" },
        Message::PluginStale,
        Message::HookFailed {
            event: "PreToolUse",
            code: "hub_unreachable",
        },
        Message::GuardDenied {
            rule_id: "guard.hook_bypass",
            reason: "commit hooks are required",
            remedy: "fix the failure and commit again",
        },
    ];

    #[test]
    fn every_slot_of_every_entry_is_filled() {
        for (sample, entry) in SAMPLES.iter().zip(ENTRIES) {
            assert_eq!(sample.entry(), &entry);
            let text = sample.render();
            assert!(!text.contains('<'), "{text}");
            assert!(renders(&entry, &text), "{text}");
        }
    }

    #[test]
    fn rendering_joins_message_and_remediation_and_keeps_slot_like_values() {
        assert_eq!(
            Message::LegacyLayout.render(),
            "eawf: this repository uses the eawf 0.7 layout; run eawf import"
        );
        let odd = Message::NotRegistered { code: "<code>" };
        assert_eq!(
            odd.render(),
            "eawf: <code> is not registered on this machine; ask me to register it"
        );
    }

    #[test]
    fn guard_denied_keeps_slot_like_values_of_the_refusal() {
        let message = Message::GuardDenied {
            rule_id: "guard.hook_bypass",
            reason: "commit hooks are required",
            remedy: "use `eawf worktree create <TASK>`",
        };
        assert_eq!(message.entry(), &GUARD_DENIED);
        let text = message.render();
        assert_eq!(
            text,
            "eawf: guard.hook_bypass refused this call: commit hooks are required; \
             use `eawf worktree create <TASK>`"
        );
        assert!(renders(&GUARD_DENIED, &text));
        assert!(!renders(
            &GUARD_DENIED,
            "eawf: guard.x refused this call: y"
        ));
    }

    #[test]
    fn a_rendering_matches_only_its_own_entry() {
        for (sample, own) in SAMPLES.iter().zip(ENTRIES) {
            let text = sample.render();
            let matching: Vec<_> = ENTRIES
                .iter()
                .filter(|entry| renders(entry, &text))
                .collect();
            assert_eq!(matching, [&own], "{text}");
        }
        assert!(!renders(
            &ENTRIES[2],
            "eawf:  is not registered on this machine; ask me to register it"
        ));
        assert!(!renders(
            &ENTRIES[4],
            "eawf: hook A\nB passed after x; run eawf doctor hooks"
        ));
        assert!(!renders(
            &ENTRIES[0],
            "eawf: this repository uses the eawf 0.7 layout"
        ));
    }
}
