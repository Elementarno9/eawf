//! The MXC backend probe and the classification of the Windows rows setup
//! reads from it.
//!
//! The classifiers are plain code: the Windows caller reads the SDK, the
//! user-level variable names and the Smart App Control state, and hands
//! them in, so each verdict is tested on every platform.

use super::request::{UI_POLICY, UiPolicy};
use crate::{Backend, LaunchError};

/// The one container the backend probe starts: it proves a container
/// starts and exits with the Run's UI policy, which no reported flag or
/// build number does.
pub const PROBE_COMMAND: &str = "cmd.exe /d /c exit 0";

/// The fix of a failing `jail.backend` row: the builds whose
/// ProcessContainer runs the jail.
const BUILD_FIX: &str = "jailed Runs need MXC ProcessContainer, which Windows 11 24H2 build 26100.9278 or later, 25H2 build 26200.9278 or later and 26H2 build 26300.9550 or later provide; update Windows, then run eawf doctor again";

/// The secret-looking parts of a user-level variable name, matched
/// anywhere in the name, ignoring case.
const SECRET_PARTS: [&str; 10] = [
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "APIKEY",
    "API_KEY",
    "ACCESS_KEY",
    "PRIVATE_KEY",
    "CREDENTIAL",
    "AUTH",
];

/// The secret-looking endings of a user-level variable name, ignoring
/// case.
const SECRET_SUFFIXES: [&str; 2] = ["_KEY", "_PAT"];

/// The outcome of one Windows setup check of the jail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckStatus {
    /// The check passed.
    Ok,
    /// The check warns; it refuses no Run.
    Degraded {
        /// What was found.
        reason: String,
        /// The exact text that tells the operator what to do.
        fix: String,
    },
    /// The check failed; no jailed Run may start on this host.
    Missing {
        /// What failed.
        reason: String,
        /// The exact text that tells the operator how to repair it.
        fix: String,
    },
}

/// What the MXC SDK reports on this machine. The Windows caller answers
/// through the SDK; a test answers with a stub.
pub trait MxcProbe {
    /// Returns the Windows build number, for the failure text only.
    fn build(&self) -> String;

    /// Returns the SDK's `baseContainerApiPresent` flag.
    fn base_container_api_present(&self) -> bool;

    /// Starts one ProcessContainer running `command_line` under `ui` and
    /// waits for it.
    ///
    /// # Errors
    ///
    /// Returns the SDK's error text when no container starts.
    fn run_container(&self, command_line: &str, ui: &UiPolicy) -> Result<i32, String>;
}

/// Runs the `jail.backend` probe through `probe`: `baseContainerApiPresent`
/// is `true` and one container runs [`PROBE_COMMAND`] with [`UI_POLICY`]
/// to exit 0. The build number never passes it, because a numeric floor
/// accepts builds whose ProcessContainer cannot run the jail.
///
/// Returns [`CheckStatus::Ok`] when both steps pass, else
/// [`CheckStatus::Missing`] naming the failing step and the build, with
/// the build table as the fix. No container starts when the API is
/// absent.
#[must_use]
pub fn backend_status(probe: &impl MxcProbe) -> CheckStatus {
    let missing = |step: String| CheckStatus::Missing {
        reason: format!("{step} on Windows build {}", probe.build()),
        fix: BUILD_FIX.to_owned(),
    };
    if !probe.base_container_api_present() {
        return missing("the MXC probe step baseContainerApiPresent is false".to_owned());
    }
    match probe.run_container(PROBE_COMMAND, &UI_POLICY) {
        Ok(0) => CheckStatus::Ok,
        Ok(code) => missing(format!(
            "the MXC probe container {PROBE_COMMAND} exited {code}"
        )),
        Err(error) => missing(format!(
            "the MXC probe container {PROBE_COMMAND} did not start: {error}"
        )),
    }
}

/// Decides whether a jailed Run may start after a jail row read `status`:
/// a failing row refuses it, a warning refuses nothing.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`] with the row's reason and fix
/// when `status` is [`CheckStatus::Missing`].
pub fn admit(status: &CheckStatus) -> Result<(), LaunchError> {
    match status {
        CheckStatus::Ok | CheckStatus::Degraded { .. } => Ok(()),
        CheckStatus::Missing { reason, fix } => Err(LaunchError::JailUnavailable {
            backend: Backend::Mxc,
            reason: format!("{reason}; {fix}"),
        }),
    }
}

/// Classifies the `jail.user_env` row from the value names under
/// `HKCU\Environment`, which a jailed process can read. Only names are
/// given; a value never reaches this check.
///
/// Returns [`CheckStatus::Degraded`] naming, in the order given, every
/// name that holds a secret-looking part or ends in `_KEY` or `_PAT`,
/// ignoring case; [`CheckStatus::Ok`] when none does.
#[must_use]
pub fn user_env_status<'a>(names: impl IntoIterator<Item = &'a str>) -> CheckStatus {
    let flagged: Vec<&str> = names
        .into_iter()
        .filter(|name| looks_secret(name))
        .collect();
    if flagged.is_empty() {
        return CheckStatus::Ok;
    }
    CheckStatus::Degraded {
        reason: format!(
            "user-level variables {} are readable inside a Windows jail",
            flagged.join(", ")
        ),
        fix: r"move them out of HKCU\Environment or accept the disclosed limit".to_owned(),
    }
}

fn looks_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_PARTS.iter().any(|part| upper.contains(part))
        || SECRET_SUFFIXES.iter().any(|suffix| upper.ends_with(suffix))
}

/// The Smart App Control state, from the registry value
/// `VerifiedAndReputablePolicyState` under
/// `HKLM\SYSTEM\CurrentControlSet\Control\CI\Policy`: 0 off, 1 on,
/// 2 evaluation, and no value on a Windows release without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmartAppControl {
    /// Unsigned programs run.
    Off,
    /// Windows blocks unsigned programs, eawf's among them.
    On,
    /// Windows may turn it on later.
    Evaluation,
    /// The state could not be read.
    Unknown,
}

/// Classifies the `windows.smart_app_control` row from `state`.
///
/// Returns [`CheckStatus::Missing`] when it is on, because the unsigned
/// eawf binaries cannot run then; [`CheckStatus::Degraded`] in evaluation
/// mode or when the state cannot be read; [`CheckStatus::Ok`] when off.
#[must_use]
pub fn smart_app_control_status(state: SmartAppControl) -> CheckStatus {
    let install = "see docs/install.md#windows".to_owned();
    match state {
        SmartAppControl::Off => CheckStatus::Ok,
        SmartAppControl::On => CheckStatus::Missing {
            reason: "Smart App Control is on. It blocks unsigned programs such as eawf.exe and allows no exception for one program. Eä binaries are unsigned in 0.1.0.".to_owned(),
            fix: install,
        },
        SmartAppControl::Evaluation => CheckStatus::Degraded {
            reason: "Smart App Control is in evaluation mode; if Windows turns it on, eawf.exe stops starting.".to_owned(),
            fix: install,
        },
        SmartAppControl::Unknown => CheckStatus::Degraded {
            reason: "Smart App Control state not checked".to_owned(),
            fix: "if Windows blocks eawf.exe, see docs/install.md#windows".to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::{
        CheckStatus, MxcProbe, PROBE_COMMAND, SmartAppControl, admit, backend_status,
        smart_app_control_status, user_env_status,
    };
    use crate::windows::request::{UI_POLICY, UiPolicy};
    use crate::{Backend, LaunchError};

    /// A probe answering from fixed values and recording each container
    /// it was asked to start.
    struct Stub {
        build: &'static str,
        api: bool,
        container: Result<i32, String>,
        started: RefCell<Vec<(String, UiPolicy)>>,
    }

    impl Stub {
        fn new(build: &'static str, api: bool, container: Result<i32, String>) -> Self {
            Self {
                build,
                api,
                container,
                started: RefCell::new(Vec::new()),
            }
        }
    }

    impl MxcProbe for Stub {
        fn build(&self) -> String {
            self.build.to_owned()
        }

        fn base_container_api_present(&self) -> bool {
            self.api
        }

        fn run_container(&self, command_line: &str, ui: &UiPolicy) -> Result<i32, String> {
            self.started
                .borrow_mut()
                .push((command_line.to_owned(), *ui));
            self.container.clone()
        }
    }

    /// A build above every floor of the build table.
    const HIGH_BUILD: &str = "10.0.29999.9999";

    fn reason(status: &CheckStatus) -> &str {
        match status {
            CheckStatus::Ok => "",
            CheckStatus::Degraded { reason, .. } | CheckStatus::Missing { reason, .. } => reason,
        }
    }

    #[test]
    fn windows_backend_probe_fails_without_the_container_api_on_a_high_build() {
        let probe = Stub::new(HIGH_BUILD, false, Ok(0));
        let status = backend_status(&probe);
        assert!(matches!(status, CheckStatus::Missing { .. }), "{status:?}");
        assert!(
            reason(&status).contains("baseContainerApiPresent"),
            "{status:?}"
        );
        assert!(reason(&status).contains(HIGH_BUILD), "{status:?}");
        assert!(probe.started.borrow().is_empty());
        let refused = admit(&status);
        assert!(
            matches!(
                refused,
                Err(LaunchError::JailUnavailable {
                    backend: Backend::Mxc,
                    ..
                })
            ),
            "{refused:?}"
        );
    }

    #[test]
    fn windows_backend_probe_refusal_names_the_step_and_the_build_table() -> Result<(), String> {
        let status = backend_status(&Stub::new(HIGH_BUILD, false, Ok(0)));
        let Err(refused) = admit(&status) else {
            return Err("a failing backend row admitted a Run".to_owned());
        };
        let text = refused.to_string();
        assert!(text.starts_with("jail_unavailable: "), "{text}");
        assert!(text.contains("baseContainerApiPresent"), "{text}");
        assert!(text.contains("26100.9278"), "{text}");
        assert!(text.contains("26300.9550"), "{text}");
        Ok(())
    }

    #[test]
    fn windows_backend_probe_never_passes_on_the_build_number_alone() {
        for container in [Ok(1), Err("UnsupportedContainment".to_owned())] {
            let status = backend_status(&Stub::new(HIGH_BUILD, true, container));
            assert!(matches!(status, CheckStatus::Missing { .. }), "{status:?}");
            assert!(reason(&status).contains(PROBE_COMMAND), "{status:?}");
            assert!(admit(&status).is_err());
        }
    }

    #[test]
    fn windows_backend_probe_passes_when_one_container_exits_zero_with_the_run_ui_policy() {
        let probe = Stub::new("10.0.26100.9278", true, Ok(0));
        let status = backend_status(&probe);
        assert_eq!(status, CheckStatus::Ok);
        assert!(admit(&status).is_ok());
        assert_eq!(
            *probe.started.borrow(),
            [(PROBE_COMMAND.to_owned(), UI_POLICY)]
        );
    }

    #[test]
    fn windows_backend_probe_admits_a_run_past_a_warning_row() {
        let warning = CheckStatus::Degraded {
            reason: "r".to_owned(),
            fix: "f".to_owned(),
        };
        assert!(admit(&warning).is_ok());
    }

    #[test]
    fn windows_user_env_probe_flags_secret_looking_names_with_the_fix() {
        let status = user_env_status([
            "Path",
            "GH_TOKEN",
            "my_secret",
            "OneDrive",
            "DB_Password",
            "SMTP_PASSWD",
            "OPENAI_APIKEY",
            "STRIPE_API_KEY",
            "AWS_ACCESS_KEY_ID",
            "SSH_PRIVATE_KEY_FILE",
            "AZURE_CREDENTIALS",
            "OAUTH_CLIENT",
            "SIGNING_KEY",
            "GITHUB_PAT",
            "TEMP",
        ]);
        assert_eq!(
            status,
            CheckStatus::Degraded {
                reason: "user-level variables GH_TOKEN, my_secret, DB_Password, SMTP_PASSWD, \
                         OPENAI_APIKEY, STRIPE_API_KEY, AWS_ACCESS_KEY_ID, SSH_PRIVATE_KEY_FILE, \
                         AZURE_CREDENTIALS, OAUTH_CLIENT, SIGNING_KEY, GITHUB_PAT are readable \
                         inside a Windows jail"
                    .to_owned(),
                fix: r"move them out of HKCU\Environment or accept the disclosed limit".to_owned(),
            }
        );
    }

    #[test]
    fn windows_user_env_probe_reads_a_clean_fixture_as_ok() {
        let clean = [
            "Path",
            "TEMP",
            "TMP",
            "OneDrive",
            "KEYBOARD_LAYOUT",
            "PAT_HOME",
            "MY_KEYS",
            "EAWF_HOME",
        ];
        assert_eq!(user_env_status(clean), CheckStatus::Ok);
        assert_eq!(user_env_status([]), CheckStatus::Ok);
    }

    #[test]
    fn windows_user_env_probe_matches_a_bare_suffix_and_one_name() {
        assert!(matches!(
            user_env_status(["_key"]),
            CheckStatus::Degraded { .. }
        ));
        assert!(matches!(
            user_env_status(["token"]),
            CheckStatus::Degraded { .. }
        ));
        assert!(admit(&user_env_status(["GH_TOKEN"])).is_ok());
    }

    #[test]
    fn windows_user_env_probe_reads_smart_app_control_on_as_missing() {
        let on = smart_app_control_status(SmartAppControl::On);
        assert_eq!(
            on,
            CheckStatus::Missing {
                reason: "Smart App Control is on. It blocks unsigned programs such as eawf.exe \
                         and allows no exception for one program. Eä binaries are unsigned in \
                         0.1.0."
                    .to_owned(),
                fix: "see docs/install.md#windows".to_owned(),
            }
        );
        assert!(admit(&on).is_err());
    }

    #[test]
    fn windows_user_env_probe_reads_smart_app_control_off_ok_and_the_rest_degraded() {
        assert_eq!(
            smart_app_control_status(SmartAppControl::Off),
            CheckStatus::Ok
        );
        for state in [SmartAppControl::Evaluation, SmartAppControl::Unknown] {
            let status = smart_app_control_status(state);
            assert!(matches!(status, CheckStatus::Degraded { .. }), "{state:?}");
        }
    }
}
