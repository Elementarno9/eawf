//! The hook's inputs: the event the manifest names on the command line
//! and the JSON payload the host writes on standard input.

use std::io::Read;
use std::path::PathBuf;

use serde_json::Value;

/// An event the plugin manifests register: the Claude Code names, of
/// which the Codex events are a subset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    SessionStart,
    UserPromptSubmit,
    PreToolUse,
    PostToolUse,
    PostToolUseFailure,
    PermissionRequest,
    SubagentStart,
    SubagentStop,
    Stop,
    PreCompact,
    SessionEnd,
}

impl Event {
    const ALL: [Self; 11] = [
        Self::SessionStart,
        Self::UserPromptSubmit,
        Self::PreToolUse,
        Self::PostToolUse,
        Self::PostToolUseFailure,
        Self::PermissionRequest,
        Self::SubagentStart,
        Self::SubagentStop,
        Self::Stop,
        Self::PreCompact,
        Self::SessionEnd,
    ];

    /// Returns the event's name as the manifests and the hosts spell it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SessionStart => "SessionStart",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::PostToolUseFailure => "PostToolUseFailure",
            Self::PermissionRequest => "PermissionRequest",
            Self::SubagentStart => "SubagentStart",
            Self::SubagentStop => "SubagentStop",
            Self::Stop => "Stop",
            Self::PreCompact => "PreCompact",
            Self::SessionEnd => "SessionEnd",
        }
    }

    /// Returns the event named exactly `name`, or `None`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|event| event.name() == name)
    }
}

/// The payload fields the probe, the guard and the health rows read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    /// `cwd`, when the host sent a string.
    pub cwd: Option<PathBuf>,
    /// `session_id`, when the host sent a string.
    pub session_id: Option<String>,
    /// `tool_name`, when the host sent a string.
    pub tool_name: Option<String>,
    /// `tool_input` as sent; `null` when absent.
    pub tool_input: Value,
}

impl Payload {
    /// Reads the whole of `input` as one JSON object.
    ///
    /// # Errors
    ///
    /// Returns the reason as text when the input cannot be read, is empty,
    /// is not JSON or is not an object; the text names no payload content.
    pub fn read(mut input: impl Read) -> Result<Self, String> {
        let mut bytes = Vec::new();
        input
            .read_to_end(&mut bytes)
            .map_err(|error| format!("cannot read the payload: {error}"))?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Err("the payload is empty".to_owned());
        }
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|error| format!("the payload is not JSON: {error}"))?;
        let Value::Object(fields) = value else {
            return Err("the payload is not a JSON object".to_owned());
        };
        let text = |name: &str| fields.get(name).and_then(Value::as_str).map(str::to_owned);
        Ok(Self {
            cwd: text("cwd").map(PathBuf::from),
            session_id: text("session_id"),
            tool_name: text("tool_name"),
            tool_input: fields.get("tool_input").cloned().unwrap_or(Value::Null),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::{Value, json};

    use super::{Event, Payload};

    #[test]
    fn parse_takes_exactly_the_manifest_names() {
        for event in Event::ALL {
            assert_eq!(Event::parse(event.name()), Some(event));
        }
        assert_eq!(Event::parse("pre_tool_use"), None);
        assert_eq!(Event::parse("sessionstart"), None);
        assert_eq!(Event::parse(""), None);
    }

    #[test]
    fn read_takes_cwd_and_session_and_ignores_other_fields() {
        let payload =
            Payload::read(&br#"{"cwd": "/w", "session_id": "s", "other": {}}"#[..]).unwrap();
        assert_eq!(payload.cwd, Some(PathBuf::from("/w")));
        assert_eq!(payload.session_id.as_deref(), Some("s"));
        let bare = Payload::read(&b"{}"[..]).unwrap();
        assert_eq!((bare.cwd, bare.session_id), (None, None));
        let typed = Payload::read(&br#"{"cwd": 7, "session_id": null}"#[..]).unwrap();
        assert_eq!((typed.cwd, typed.session_id), (None, None));
    }

    #[test]
    fn read_takes_the_tool_name_and_input_as_sent() {
        let payload =
            Payload::read(&br#"{"tool_name": "Bash", "tool_input": {"command": "ls"}}"#[..])
                .unwrap();
        assert_eq!(payload.tool_name.as_deref(), Some("Bash"));
        assert_eq!(payload.tool_input, json!({ "command": "ls" }));
        let bare = Payload::read(&b"{}"[..]).unwrap();
        assert_eq!((bare.tool_name, bare.tool_input), (None, Value::Null));
        let typed = Payload::read(&br#"{"tool_name": 1, "tool_input": "x"}"#[..]).unwrap();
        assert_eq!((typed.tool_name, typed.tool_input), (None, json!("x")));
    }

    #[test]
    fn read_refuses_empty_malformed_and_non_object_payloads() {
        for input in [
            &b""[..],
            b" \n",
            b"{\"cwd\": ",
            b"[1]",
            b"\"x\"",
            b"not json",
        ] {
            assert!(Payload::read(input).is_err(), "{input:?}");
        }
    }
}
