//! Health rows: one line in `runtime/hooks/health.jsonl` of the main
//! checkout per infrastructure error, written by the hook without the hub,
//! each with one standard error line from the catalogue.

use std::fs;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_layout::{Repo, RuntimeKind, private_file_options};
use serde_json::{Value, json};

use crate::catalogue::{self, Message};

/// The health log's file name in the hooks folder.
pub const HEALTH_FILE: &str = "health.jsonl";

/// The longest `error` or `detail` a row keeps, in characters.
const FIELD_MAX: usize = 500;

/// The cause a health row names in `code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    /// The command line names no event the hook serves.
    EventUnknown,
    /// The payload is empty, unreadable, not JSON or not an object.
    PayloadInvalid,
    /// `.ea/config.toml` is missing or lacks its project code or format.
    ConfigUnreadable,
    /// The user's roots or the instance cannot be resolved.
    InstanceUnresolved,
    /// The hub home's `registry.json` exists but cannot be read.
    RegistryUnreadable,
    /// Nothing listens on the hub endpoint and no supervisor starts it.
    HubUnsupervised,
    /// The hub did not answer within the deadline, or the connection broke.
    HubUnreachable,
    /// The hub answered in another protocol major or another shape.
    HubProtocolMismatch,
    /// The hub answered the ping with an error.
    HubRefused,
    /// The guard denied a call and no hub recorded the denial.
    DenialUnrecorded,
    /// An eawf 0.7 plugin called `eawf hook run`.
    StalePluginBundle,
    /// The repository's owner instance is not installed, its binary is
    /// missing, or `owner.json` fails its parse.
    OwnerInstanceMissing,
    /// The owner instance's hook, which took the call, failed: it exited
    /// with another status than 0, such as the 101 of a panic, or a signal
    /// ended it.
    OwnerHookFailed,
}

impl Code {
    /// Returns the code as a row and a catalogue slot spell it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EventUnknown => "event_unknown",
            Self::PayloadInvalid => "payload_invalid",
            Self::ConfigUnreadable => "config_unreadable",
            Self::InstanceUnresolved => "instance_unresolved",
            Self::RegistryUnreadable => "registry_unreadable",
            Self::HubUnsupervised => "hub_unsupervised",
            Self::HubUnreachable => "hub_unreachable",
            Self::HubProtocolMismatch => "hub_protocol_mismatch",
            Self::HubRefused => "hub_refused",
            Self::DenialUnrecorded => "denial_unrecorded",
            Self::StalePluginBundle => "stale_plugin_bundle",
            Self::OwnerInstanceMissing => "owner_instance_missing",
            Self::OwnerHookFailed => "owner_hook_failed",
        }
    }
}

/// One infrastructure error, as its row records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The step that failed: `event`, `payload`, `probe` or `hub`, or
    /// `legacy` for a call of an eawf 0.7 plugin.
    pub hook: &'static str,
    /// The cause.
    pub code: Code,
    /// A short name of the error.
    pub error: String,
    /// What went wrong, built from error kinds and parser messages only,
    /// so it carries no payload text, address or secret.
    pub detail: String,
}

/// The health log of one main checkout, for one hook call.
#[derive(Debug)]
pub struct Health<'a> {
    repo: &'a Repo,
    /// The event argument as given, for the row.
    event_arg: String,
    /// The event name for the catalogue line: the served name or
    /// `unknown`.
    event_name: &'static str,
    session_id: Option<String>,
}

impl<'a> Health<'a> {
    /// Returns the log of `repo` for a call of `event_arg`, recorded in
    /// lines as `event_name`, in the session `session_id`.
    #[must_use]
    pub fn new(
        repo: &'a Repo,
        event_arg: String,
        event_name: &'static str,
        session_id: Option<String>,
    ) -> Self {
        Self {
            repo,
            event_arg,
            event_name,
            session_id,
        }
    }

    /// Appends one row for `failure` and writes its standard error line.
    /// A row that cannot be written still gets its line.
    pub fn report(&self, failure: &Failure) {
        // The line is the operator's only signal when the row is lost too.
        let _ = self.append(failure);
        self.line(failure.code);
    }

    /// Appends one `denial_unrecorded` row holding `refusal`, the typed
    /// refusal of a guard deny, for the hub to record later. No standard
    /// error line goes with it: the deny itself tells the host.
    pub fn record_denial(&self, refusal: Value) {
        let code = Code::DenialUnrecorded;
        let failure = Failure {
            hook: "guard",
            code,
            error: code.as_str().to_owned(),
            detail: "the hub does not serve host.event".to_owned(),
        };
        let mut row = self.row(&failure);
        row["refusal"] = refusal;
        // A row that cannot be written has no other place to go.
        let _ = self.write_row(&row);
    }

    /// As [`Health::report`], unless the log already holds a row of the
    /// same code for this session. Two calls of one session at the same
    /// moment may both append.
    pub fn report_once(&self, failure: &Failure) {
        if !self.logged(failure.code) {
            self.report(failure);
        }
    }

    /// Appends one row for `failure` without a standard error line,
    /// unless the log already holds a row of the same code for this
    /// session. A row that cannot be written is dropped.
    pub fn record_once(&self, failure: &Failure) {
        if !self.logged(failure.code) {
            // Nothing reads the outcome: the caller passes either way.
            let _ = self.append(failure);
        }
    }

    fn line(&self, code: Code) {
        catalogue::emit_line(&Message::HookFailed {
            event: self.event_name,
            code: code.as_str(),
        });
    }

    fn path(&self) -> io::Result<PathBuf> {
        Ok(self.repo.runtime(RuntimeKind::Hooks)?.join(HEALTH_FILE))
    }

    /// Appends the row in one write, which an append-mode file keeps whole
    /// beside the rows of concurrent hooks.
    fn append(&self, failure: &Failure) -> io::Result<()> {
        self.write_row(&self.row(failure))
    }

    /// The row of `failure`.
    fn row(&self, failure: &Failure) -> Value {
        json!({
            "event": bounded(&self.event_arg),
            "hook": failure.hook,
            "code": failure.code.as_str(),
            "error": bounded(&failure.error),
            "detail": bounded(&failure.detail),
            "session_id": self.session_id,
            "at": now_rfc3339(),
        })
    }

    /// Appends `row` as one line in one write.
    fn write_row(&self, row: &Value) -> io::Result<()> {
        let mut line = row.to_string();
        line.push('\n');
        private_file_options()
            .create(true)
            .append(true)
            .open(self.path()?)?
            .write_all(line.as_bytes())
    }

    /// Whether a row of the log has `code` and this session. The whole log
    /// is read, newest row first, so no number of later rows hides the
    /// match; a line that does not name the code is not parsed. An
    /// unreadable log counts as holding none.
    fn logged(&self, code: Code) -> bool {
        let Ok(bytes) = self.path().and_then(fs::read) else {
            return false;
        };
        String::from_utf8_lossy(&bytes)
            .lines()
            .rev()
            .filter(|line| line.contains(code.as_str()))
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|row| {
                row["code"] == code.as_str()
                    && row["session_id"].as_str() == self.session_id.as_deref()
            })
    }
}

/// Cuts `text` to [`FIELD_MAX`] characters.
fn bounded(text: &str) -> String {
    text.chars().take(FIELD_MAX).collect()
}

/// Returns the current time as RFC 3339 in UTC with milliseconds.
pub fn now_rfc3339() -> String {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    eawf_layout::civil::rfc3339_millis(since.as_secs(), since.subsec_millis())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::sync::atomic::{AtomicU32, Ordering};

    use eawf_layout::{Class, Repo, RuntimeKind};
    use serde_json::{Value, json};

    use super::{Code, Failure, HEALTH_FILE, Health, bounded};

    #[test]
    fn bounded_keeps_at_most_500_characters() {
        assert_eq!(bounded(""), "");
        assert_eq!(bounded(&"é".repeat(500)).chars().count(), 500);
        assert_eq!(bounded(&"x".repeat(501)).chars().count(), 500);
    }

    /// A managed repository in a new temporary folder, removed on drop.
    struct TempRepo(Repo);

    impl TempRepo {
        fn new() -> io::Result<Self> {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "eawf-hook-health-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir)?;
            Ok(Self(Repo {
                main_root: dir,
                class: Class::Managed,
            }))
        }

        fn health(&self, session: Option<&str>) -> Health<'_> {
            Health::new(
                &self.0,
                "PreToolUse".to_owned(),
                "PreToolUse",
                session.map(str::to_owned),
            )
        }

        /// The rows of the log with `code`.
        fn rows(&self, code: Code) -> io::Result<usize> {
            let path = self.0.runtime(RuntimeKind::Hooks)?.join(HEALTH_FILE);
            Ok(fs::read_to_string(path)?
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|row| row["code"] == code.as_str())
                .count())
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.main_root);
        }
    }

    #[test]
    fn once_per_session_finds_its_row_behind_more_than_one_hundred_rows() -> io::Result<()> {
        let temp = TempRepo::new()?;
        let unsupervised = Failure {
            hook: "hub",
            code: Code::HubUnsupervised,
            error: Code::HubUnsupervised.as_str().to_owned(),
            detail: "no supervisor".to_owned(),
        };
        let session = temp.health(Some("s1"));
        session.record_once(&unsupervised);
        for _ in 0..150 {
            session.record_denial(json!({ "denied": true }));
        }
        session.report_once(&unsupervised);
        session.record_once(&unsupervised);
        assert_eq!(temp.rows(Code::HubUnsupervised)?, 1);
        assert_eq!(temp.rows(Code::DenialUnrecorded)?, 150);
        temp.health(Some("s2")).record_once(&unsupervised);
        temp.health(None).record_once(&unsupervised);
        temp.health(None).record_once(&unsupervised);
        assert_eq!(temp.rows(Code::HubUnsupervised)?, 3);
        Ok(())
    }
}
