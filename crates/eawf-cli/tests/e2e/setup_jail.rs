//! `eawf setup` items `jail` and `proxy`: the jail row missing with the
//! exact fix when the backend is absent and ok when it holds, and the
//! proxy row after its allowed and its refused `CONNECT`.

use std::error::Error;
use std::process::{Command, Output, Stdio};

use eawf_layout::process::command;
use eawf_model::setup::{SetupEnvelope, SetupRow, SetupStatus};
use serde_json::Value;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Runs `eawf setup --plan --json` with a fresh home and hub home, started
/// by `launcher`, a command whose last argument is followed by the eawf
/// binary; `None` starts eawf itself.
fn setup(launcher: Option<Command>) -> TestResult<Output> {
    let home = TempDir::new()?;
    let hub = TempDir::new()?;
    let eawf = env!("CARGO_BIN_EXE_eawf");
    let mut setup = match launcher {
        Some(mut launcher) => {
            launcher.arg(eawf);
            launcher
        }
        None => command(eawf),
    };
    Ok(setup
        .args(["setup", "--plan", "--json"])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("EAWF_HOME", hub.path())
        .env_remove("EAWF_INSTANCE")
        .env_remove("EAWF_ROOT")
        .stdin(Stdio::null())
        .output()?)
}

/// The row `item` of a `--plan --json` run.
fn row(output: &Output, item: &str) -> TestResult<SetupRow> {
    let document: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(document["operation"], "setup", "{document}");
    let envelope: SetupEnvelope = serde_json::from_value(document["result"].clone())?;
    Ok(envelope
        .rows
        .into_iter()
        .find(|row| row.item == item)
        .ok_or_else(|| format!("no {item} row: {output:?}"))?)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use eawf_layout::process::command;
    use eawf_model::setup::SetupStatus;

    use super::{TestResult, row, setup};

    const BWRAP: &str = "/usr/bin/bwrap";

    /// Whether this host's bubblewrap starts a jail, which the stub needs.
    fn bwrap_runs() -> bool {
        command(BWRAP)
            .args(["--dev-bind", "/", "/", "--", "/usr/bin/true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// The install fix the row names on this host's distribution.
    fn install_fix() -> String {
        let os_release = fs::read_to_string("/etc/os-release").unwrap_or_default();
        let id = os_release
            .lines()
            .find_map(|line| line.strip_prefix("ID="))
            .map(|id| id.trim_matches('"'))
            .unwrap_or_default();
        match id {
            "ubuntu" | "debian" => "install bubblewrap: sudo apt install bubblewrap".to_owned(),
            "fedora" => "install bubblewrap: sudo dnf install bubblewrap".to_owned(),
            _ => format!("install your distribution's bubblewrap package, which provides {BWRAP}"),
        }
    }

    /// A launcher that hides `/usr/bin` behind an empty folder, git kept,
    /// so `/usr/bin/bwrap` is absent for the eawf it starts.
    fn without_bwrap() -> Command {
        let mut launcher = command(BWRAP);
        launcher.args([
            "--dev-bind",
            "/",
            "/",
            "--tmpfs",
            "/usr/bin",
            "--ro-bind",
            "/usr/bin/git",
            "/usr/bin/git",
            "--",
        ]);
        launcher
    }

    /// The stub needs a bubblewrap that starts a jail. A host whose
    /// bubblewrap is installed but starts none has no backend either, and
    /// its row names the namespace fix instead.
    #[test]
    fn setup_jail_row_missing_with_the_install_fix_when_bwrap_is_absent() -> TestResult {
        let installed = Path::new(BWRAP).exists();
        let runs = bwrap_runs();
        let output = if runs {
            setup(Some(without_bwrap()))?
        } else {
            setup(None)?
        };
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let jail = row(&output, "jail")?;
        assert_eq!(jail.status, SetupStatus::Missing, "{jail:?}");
        if installed && !runs {
            let fix = jail.fix.ok_or("no fix")?;
            assert!(fix.contains(" namespaces"), "{fix}");
        } else {
            assert_eq!(jail.detail, format!("{BWRAP} is not installed"));
            assert_eq!(jail.fix, Some(install_fix()));
        }
        Ok(())
    }

    #[test]
    #[ignore = "needs a working bwrap; run by the Linux jail lane"]
    fn setup_jail_row_ok_when_bwrap_runs_the_probe_and_the_escape_rows() -> TestResult {
        let jail = row(&setup(None)?, "jail")?;
        assert_eq!(jail.status, SetupStatus::Ok, "{jail:?}");
        assert_eq!(
            jail.detail,
            format!("{BWRAP} runs a jail and the escape self-test holds every row")
        );
        assert_eq!(jail.fix, None);
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use eawf_model::setup::SetupStatus;

    use super::{TestResult, row, setup};

    #[test]
    fn setup_jail_row_ok_when_sandbox_exec_runs_a_no_op_profile() -> TestResult {
        let output = setup(None)?;
        let jail = row(&output, "jail")?;
        assert_eq!(jail.status, SetupStatus::Ok, "{jail:?}");
        assert_eq!(jail.detail, "/usr/bin/sandbox-exec runs a no-op profile");
        assert_eq!(jail.fix, None);
        assert_eq!(jail.question, None);
        Ok(())
    }
}

#[cfg(windows)]
mod windows {
    use std::fs;
    use std::path::Path;

    use eawf_model::setup::SetupStatus;

    use super::{TestResult, row, setup};

    /// A Windows without ProcessContainer, such as Windows Server 2025, has
    /// no backend, and its row names that step of the probe instead. A host
    /// that has the interface must start the container.
    #[test]
    fn setup_jail_row_ok_when_the_mxc_probe_starts_a_container() -> TestResult {
        // The probe's container runs the eawfd beside the eawf under test.
        let eawfd = eawf_testkit::binary::eawfd()?;
        let jail = row(&setup(None)?, "jail")?;
        eprintln!("the jail row: {jail:?}");
        assert_eq!(jail.question, None);
        if jail
            .detail
            .starts_with("the MXC probe step baseContainerApiPresent is false on Windows build ")
        {
            assert_eq!(jail.status, SetupStatus::Missing, "{jail:?}");
            let fix = jail.fix.ok_or("no fix")?;
            assert!(fix.contains("MXC ProcessContainer"), "{fix}");
            return Ok(());
        }
        // The hub home of the fixture is in the temporary folder; where the
        // eawfd under test lies decides nothing.
        let drive = |path: &Path| -> TestResult<char> {
            let path = fs::canonicalize(path)?;
            let path = path.to_string_lossy();
            let plain = path.trim_start_matches(r"\\?\");
            Ok(plain.chars().next().ok_or("no drive")?.to_ascii_uppercase())
        };
        let home = drive(&std::env::temp_dir())?;
        eprintln!(
            "the fixture is on {home}:, eawfd on {}:",
            drive(eawfd.parent().ok_or("eawfd has no folder")?)?
        );
        let system = std::env::var("SYSTEMROOT")?.to_uppercase();
        if !system.starts_with(home) && jail.status == SetupStatus::Missing {
            let hidden = format!("this Windows version hides drive {home}: from jailed programs");
            assert!(jail.detail.contains(&hidden), "{jail:?}");
            return Ok(());
        }
        assert_eq!(jail.status, SetupStatus::Ok, "{jail:?}");
        assert_eq!(
            jail.detail,
            format!("an MXC container runs eawfd and resolves folders on {home}:")
        );
        assert_eq!(jail.fix, None);
        Ok(())
    }
}

#[test]
fn setup_proxy_row_ok_after_one_allowed_and_one_refused_connect() -> TestResult {
    let proxy = row(&setup(None)?, "proxy")?;
    assert_eq!(proxy.status, SetupStatus::Ok, "{proxy:?}");
    assert_eq!(
        proxy.detail,
        "an allowed CONNECT tunnelled and a refused CONNECT got 403 with its denial header"
    );
    assert_eq!(proxy.fix, None);
    assert_eq!(proxy.question, None);
    Ok(())
}
