//! Items `jail` and `proxy`: whether this platform's jail starts and
//! holds, and whether a Run's egress proxy endpoint can be made and used.
//! Both only report: no answer of the operator's fixes either.

use std::fs;
use std::path::PathBuf;

use eawf_jail::proxy::server::{SelfTestError, self_test};
use eawf_model::setup::SetupStatus;

use super::{Check, Context, Item};

/// Returns the item `jail`.
pub(super) const fn item() -> Option<Item> {
    Some(Item {
        id: "jail",
        check,
        fix: None,
    })
}

/// Returns the item `proxy`.
pub(super) const fn proxy() -> Option<Item> {
    Some(Item {
        id: "proxy",
        check: proxy_check,
        fix: None,
    })
}

/// A row that found nothing wrong.
fn ok(detail: impl Into<String>) -> Check {
    Check {
        status: SetupStatus::Ok,
        detail: detail.into(),
        fix: None,
        question: None,
    }
}

/// A row that found the item missing, with its fix.
fn missing(detail: impl Into<String>, fix: impl Into<String>) -> Check {
    Check {
        status: SetupStatus::Missing,
        detail: detail.into(),
        fix: Some(fix.into()),
        question: None,
    }
}

/// Ok when `/usr/bin/bwrap` runs a no-op jail and the escape self-test
/// holds every row in a fixture under the temporary folder; missing with
/// the first failing check's reason and fix otherwise. The escape rows run
/// only once the backend starts.
#[cfg(target_os = "linux")]
fn check(_context: &Context) -> Check {
    use eawf_jail::env::HubEnv;
    use eawf_jail::linux::{BWRAP, CheckStatus, escape_self_test, probe_backend};

    let status = match probe_backend() {
        CheckStatus::Ok => {
            let hub: HubEnv = std::env::vars_os().collect();
            escape_self_test(&std::env::temp_dir(), &hub)
        }
        failed @ CheckStatus::Missing { .. } => failed,
    };
    match status {
        CheckStatus::Ok => ok(format!(
            "{BWRAP} runs a jail and the escape self-test holds every row"
        )),
        CheckStatus::Missing { reason, fix } => missing(reason, fix),
    }
}

/// Ok when `/usr/bin/sandbox-exec`, which starts every worker Run on macOS,
/// runs a no-op program under a profile that allows everything; missing
/// with how it failed otherwise.
#[cfg(target_os = "macos")]
fn check(_context: &Context) -> Check {
    use std::process::Stdio;

    use eawf_jail::macos::SANDBOX_EXEC;

    let ran = eawf_layout::process::command(SANDBOX_EXEC)
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match ran {
        Ok(status) if status.success() => ok(format!("{SANDBOX_EXEC} runs a no-op profile")),
        // macOS applies no profile inside another one, so a sandboxed
        // terminal or agent makes sandbox-exec fail.
        Ok(status) => missing(
            format!("{SANDBOX_EXEC} ended a no-op profile with {status}"),
            "run eawf setup again from a terminal that is not itself in a sandbox",
        ),
        Err(error) => missing(
            format!("{SANDBOX_EXEC} did not start: {error}"),
            format!("repair macOS, which ships {SANDBOX_EXEC}, then run eawf setup again"),
        ),
    }
}

/// Runs the backend probe a dispatch runs, with the `eawfd` beside this
/// binary, on the folders of the working directory's repository, if any, and
/// on the hub home: ok when MXC containers start it and resolve them;
/// missing with the failing step and its fix otherwise.
#[cfg(windows)]
fn check(context: &Context) -> Check {
    use eawf_jail::windows::probe::{CheckStatus, backend_status};
    use eawf_jail::windows::request::PolicyPath;
    use eawf_jail::windows::spawn::Mxc;

    let eawfd = context.bin_dir.join("eawfd.exe");
    let found = fs::canonicalize(&eawfd)
        .map_err(|error| error.to_string())
        .and_then(|file| PolicyPath::from_host(&file).map_err(|error| error.to_string()));
    let program = match found {
        Ok(program) => program,
        Err(error) => {
            return missing(
                format!(
                    "the jail probe cannot run {}, the program of its container: {error}",
                    eawfd.display()
                ),
                "install Eä again on a local drive, so that eawfd.exe lies beside eawf.exe",
            );
        }
    };
    let (folders, unchecked) = match work_folders(context) {
        Ok(found) => found,
        Err(error) => {
            return missing(
                format!("no jailed Run can work in the folders of this repository: {error}"),
                "move the repository and eawf's data folder into folders on a local drive, not onto the drive itself, then run eawf setup again",
            );
        }
    };
    match backend_status(&Mxc, &program, &folders) {
        CheckStatus::Ok => ok(resolved_detail(&folders, unchecked)),
        CheckStatus::Degraded { reason, fix } | CheckStatus::Missing { reason, fix } => {
            missing(reason, fix)
        }
    }
}

/// Returns a folder for each drive a Run of the working directory's
/// repository works on, and the drive of the hub home when no folder there
/// can be checked yet.
///
/// # Errors
///
/// Returns the error of a folder that is on no local drive.
#[cfg(windows)]
fn work_folders(
    context: &Context,
) -> Result<
    (Vec<eawf_jail::windows::probe::WorkFolder>, Option<char>),
    eawf_jail::windows::request::RequestError,
> {
    use eawf_jail::windows::probe::{FolderKind, one_per_drive, repo_folders};
    use eawf_layout::{Env, Repo};

    let resolved = |path: PathBuf| fs::canonicalize(&path).unwrap_or(path);
    let mut found = std::env::current_dir()
        .ok()
        .and_then(|cwd| Repo::discover(&cwd, &Env::from_process()).ok())
        .map(|repo| repo_folders(&repo))
        .unwrap_or_default();
    let home = &context.roots.hub_home;
    let home_drive = one_per_drive([(FolderKind::DataFolder, resolved(home.clone()))])?
        .first()
        .map(eawf_jail::windows::probe::WorkFolder::drive);
    if home.is_dir() {
        found.push((FolderKind::DataFolder, home.clone()));
    } else {
        let beside = resolved(context.bin_dir.clone());
        let drive = one_per_drive([(FolderKind::StandIn, beside.clone())])?
            .first()
            .map(eawf_jail::windows::probe::WorkFolder::drive);
        if drive == home_drive {
            found.push((FolderKind::StandIn, beside));
        }
    }
    let folders = one_per_drive(found.into_iter().map(|(kind, path)| (kind, resolved(path))))?;
    let unchecked =
        home_drive.filter(|drive| folders.iter().all(|folder| folder.drive() != *drive));
    Ok((folders, unchecked))
}

/// The detail of a passed probe of `folders`, which names the drives; with
/// `unchecked`, the drive of a hub home that does not exist yet.
#[cfg(any(windows, test))]
fn resolved_detail(
    folders: &[eawf_jail::windows::probe::WorkFolder],
    unchecked: Option<char>,
) -> String {
    let drives: Vec<String> = folders
        .iter()
        .map(|folder| format!("{}:", folder.drive()))
        .collect();
    let mut detail = "an MXC container runs eawfd".to_owned();
    if !drives.is_empty() {
        detail.push_str(" and resolves folders on ");
        detail.push_str(&drives.join(" and "));
    }
    if let Some(drive) = unchecked {
        detail.push_str("; eawf's data folder does not exist yet, so its drive ");
        detail.push(drive);
        detail.push_str(": is checked at the first dispatch");
    }
    detail
}

/// Runs the proxy self-test, one allowed and one refused `CONNECT`, in a
/// folder of this process under the temporary folder, removed after.
fn proxy_check(_context: &Context) -> Check {
    let scratch = scratch();
    let tested = fs::create_dir_all(&scratch)
        .map_err(SelfTestError::Setup)
        .and_then(|()| self_test(&scratch));
    // A folder left behind holds only the endpoint's socket, which the
    // next run of this process id replaces.
    let _ = fs::remove_dir_all(&scratch);
    proxy_row(tested)
}

/// The folder the proxy self-test binds its endpoint in.
fn scratch() -> PathBuf {
    std::env::temp_dir().join(format!("eawf-setup-proxy-{}", std::process::id()))
}

/// The row of a proxy self-test that returned `tested`: missing with the
/// failing direction, or with what kept the test from starting.
fn proxy_row(tested: Result<(), SelfTestError>) -> Check {
    let Err(error) = tested else {
        return ok(
            "an allowed CONNECT tunnelled and a refused CONNECT got 403 with its denial header",
        );
    };
    let fix = match &error {
        SelfTestError::Setup(_) => format!(
            "make {} writable for this user and allow listening on 127.0.0.1, then run eawf setup again",
            std::env::temp_dir().display()
        ),
        SelfTestError::Allowed(_) => "allow eawf to connect to 127.0.0.1, which a firewall or security tool on this machine blocks, then run eawf setup again".to_owned(),
        SelfTestError::Refused(_) => "run no jailed worker with this eawf build, whose proxy lets a refused host through; install a released build".to_owned(),
    };
    missing(error.to_string(), fix)
}

#[cfg(test)]
mod tests {
    use std::io;

    use eawf_jail::proxy::server::SelfTestError;
    use eawf_model::setup::SetupStatus;

    use super::{proxy_row, resolved_detail};

    #[test]
    fn proxy_row_names_the_failing_direction() {
        let cases = [
            (
                SelfTestError::Allowed("reply \"HTTP/1.1 403 \"".to_owned()),
                "the allowed CONNECT did not tunnel: reply \"HTTP/1.1 403 \"",
            ),
            (
                SelfTestError::Refused("reply \"HTTP/1.1 200 \"".to_owned()),
                "the refused CONNECT was not refused: reply \"HTTP/1.1 200 \"",
            ),
            (
                SelfTestError::Setup(io::Error::from(io::ErrorKind::PermissionDenied)),
                "the proxy self-test could not start: permission denied",
            ),
        ];
        for (error, detail) in cases {
            let row = proxy_row(Err(error));
            assert_eq!(row.status, SetupStatus::Missing, "{row:?}");
            assert_eq!(row.detail, detail);
            assert!(row.fix.is_some_and(|fix| !fix.is_empty()));
        }
    }

    #[test]
    fn proxy_row_is_ok_when_both_directions_hold() {
        let row = proxy_row(Ok(()));
        assert_eq!(row.status, SetupStatus::Ok, "{row:?}");
        assert_eq!(row.fix, None);
    }

    #[test]
    fn the_jail_row_names_each_checked_drive_and_the_one_left_out()
    -> Result<(), eawf_jail::windows::request::RequestError> {
        use eawf_jail::windows::probe::{FolderKind, one_per_drive};

        let one = |path: &str| (FolderKind::Repository, path.into());
        let both = one_per_drive([one(r"D:\ABC\.ea"), one(r"C:\hub")])?;
        assert_eq!(
            resolved_detail(&both, None),
            "an MXC container runs eawfd and resolves folders on C: and D:"
        );
        assert_eq!(
            resolved_detail(&[], Some('E')),
            "an MXC container runs eawfd; eawf's data folder does not exist yet, so its drive E: is checked at the first dispatch"
        );
        Ok(())
    }
}
