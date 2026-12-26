//! Whether the hub's window station can start a container, decided from
//! its reading.

use crate::{Backend, LaunchError};

/// The fix every session refusal names.
const FIX: &str = "start the hub from the operator's logged-in desktop session";

/// What the hub read of its own window station.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowStation {
    /// The station carries `WSF_VISIBLE`: a logged-in desktop session.
    Interactive,
    /// The station lacks `WSF_VISIBLE`, as a service, an OpenSSH session
    /// or a scheduled task without a desktop does.
    NotInteractive,
    /// The station's flags could not be read; the text is the operating
    /// system's error.
    Unread(String),
}

/// Decides whether a jailed Run may start a container from the hub's
/// `station`. ProcessContainer cannot start a program that loads
/// `user32.dll` from a session without a desktop, whatever the UI policy,
/// so only an interactive station admits the Run; an unread one refuses
/// it too.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`] naming the station and the fix,
/// starting the hub from the operator's logged-in desktop session, when
/// `station` is not [`WindowStation::Interactive`].
pub fn admit(station: &WindowStation) -> Result<(), LaunchError> {
    let found = match station {
        WindowStation::Interactive => return Ok(()),
        WindowStation::NotInteractive => "the hub's window station is not interactive".to_owned(),
        WindowStation::Unread(error) => {
            format!("the hub's window station could not be read ({error})")
        }
    };
    Err(LaunchError::JailUnavailable {
        backend: Backend::Mxc,
        reason: format!(
            "{found}, and an MXC container cannot start Windows programs outside a desktop session such as from a service, an OpenSSH session or a scheduled task; {FIX}"
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::{FIX, WindowStation, admit};
    use crate::{Backend, LaunchError};

    fn refusal(station: &WindowStation) -> Result<String, String> {
        match admit(station) {
            Err(LaunchError::JailUnavailable {
                backend: Backend::Mxc,
                reason,
            }) => Ok(reason),
            other => Err(format!("{station:?} gave {other:?}")),
        }
    }

    #[test]
    fn windows_session_refusal_refuses_a_non_interactive_station_naming_the_fix()
    -> Result<(), String> {
        let reason = refusal(&WindowStation::NotInteractive)?;
        assert!(
            reason.starts_with("the hub's window station is not interactive"),
            "{reason}"
        );
        assert!(reason.ends_with(FIX), "{reason}");
        let text = admit(&WindowStation::NotInteractive)
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(text.starts_with("jail_unavailable: "), "{text}");
        assert!(text.contains("logged-in desktop session"), "{text}");
        Ok(())
    }

    #[test]
    fn windows_session_refusal_refuses_an_unread_station_naming_the_error() -> Result<(), String> {
        let reason = refusal(&WindowStation::Unread("Access is denied.".to_owned()))?;
        assert!(reason.contains("(Access is denied.)"), "{reason}");
        assert!(reason.ends_with(FIX), "{reason}");
        let empty = refusal(&WindowStation::Unread(String::new()))?;
        assert!(empty.ends_with(FIX), "{empty}");
        Ok(())
    }

    #[test]
    fn windows_session_refusal_admits_an_interactive_station() {
        assert!(admit(&WindowStation::Interactive).is_ok());
    }
}
