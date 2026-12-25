//! The installed Agent SDK folder a Claude worker launches from, checked
//! against the bundled lockfile.
//!
//! `eawf setup` installs one SDK folder per SDK version, shared by every
//! instance, from the lockfile shipped beside the worker bundle. The hub
//! only reads: it finds the folder the bundled lockfile names and accepts
//! it when the folder's lockfile is the bundled one byte for byte. It
//! never installs or repairs a folder, so no package manager runs at Run
//! time.

use std::path::{Path, PathBuf};

/// The lockfile's name, in the worker bundle and in every SDK folder.
pub const LOCKFILE: &str = "package-lock.json";

/// The lockfile entry of the Agent SDK package, whose version names the
/// SDK folder.
const SDK_PACKAGE: &str = "node_modules/@anthropic-ai/claude-agent-sdk";

/// Why a Claude worker cannot launch from an installed SDK folder. Either
/// refuses the Claude route before any process starts, so the route falls
/// back.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SdkMissing {
    /// The worker bundle holds no lockfile naming an SDK version that can
    /// name a folder.
    #[error(
        "worker_sdk_missing: the Claude worker bundle {} holds no lockfile naming the Agent SDK version; reinstall eawf",
        .bundle.display()
    )]
    Bundle {
        /// The bundle folder.
        bundle: PathBuf,
    },
    /// The SDK folder of the bundle's version is absent, or its lockfile
    /// is not the bundled one.
    #[error("worker_sdk_missing: the Claude worker SDK {version} is not installed; run eawf setup")]
    Folder {
        /// The SDK version the bundled lockfile pins.
        version: String,
    },
}

/// An installed SDK folder whose lockfile is the bundled one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkFolder {
    /// The folder, `<sdk root>/<version>`.
    pub path: PathBuf,
    /// The SDK version the bundled lockfile pins.
    pub version: String,
}

/// Returns the SDK folder under `sdk_root` that the worker bundle in
/// `bundle` launches from: `<sdk_root>/<sdk version>`, where the version is
/// the one the bundle's lockfile pins.
///
/// # Errors
///
/// Returns [`SdkMissing::Bundle`] when the bundle's lockfile is unreadable,
/// is not JSON, pins no SDK version, or pins one that is not a plain
/// version token, and [`SdkMissing::Folder`] when the folder or its
/// lockfile is absent or the lockfile differs from the bundled one in any
/// byte.
pub fn find(bundle: &Path, sdk_root: &Path) -> Result<SdkFolder, SdkMissing> {
    let bundled = std::fs::read(bundle.join(LOCKFILE)).map_err(|_| SdkMissing::Bundle {
        bundle: bundle.to_path_buf(),
    })?;
    let version = sdk_version(&bundled).ok_or_else(|| SdkMissing::Bundle {
        bundle: bundle.to_path_buf(),
    })?;
    let path = sdk_root.join(&version);
    match std::fs::read(path.join(LOCKFILE)) {
        Ok(installed) if installed == bundled => Ok(SdkFolder { path, version }),
        Ok(_) | Err(_) => Err(SdkMissing::Folder { version }),
    }
}

/// Returns the SDK version the lockfile `lockfile` pins, when it is one
/// path component of version characters only, so it cannot name a folder
/// outside the SDK root.
fn sdk_version(lockfile: &[u8]) -> Option<String> {
    let lock: serde_json::Value = serde_json::from_slice(lockfile).ok()?;
    let version = lock
        .get("packages")?
        .get(SDK_PACKAGE)?
        .get("version")?
        .as_str()?;
    let plain = version.chars().any(|c| c.is_ascii_alphanumeric())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    plain.then(|| version.to_owned())
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};

    use serde_json::json;
    use tempfile::TempDir;

    use super::{LOCKFILE, SdkFolder, SdkMissing, find};

    const VERSION: &str = "0.3.354";

    /// A lockfile pinning the SDK at `version`.
    fn lockfile(version: &str) -> Vec<u8> {
        let lock = json!({
            "name": "worker-claude",
            "lockfileVersion": 3,
            "packages": {
                "": {"dependencies": {"@anthropic-ai/claude-agent-sdk": version}},
                "node_modules/@anthropic-ai/claude-agent-sdk": {"version": version},
            },
        });
        let mut bytes = serde_json::to_vec_pretty(&lock).unwrap_or_default();
        bytes.push(b'\n');
        bytes
    }

    /// A bundle folder holding `lock` and an SDK root, both under one
    /// temporary folder.
    struct Install {
        _dir: TempDir,
        bundle: PathBuf,
        sdk_root: PathBuf,
    }

    impl Install {
        fn new(lock: &[u8]) -> Result<Self, Box<dyn Error>> {
            let dir = tempfile::tempdir()?;
            let bundle = dir.path().join("worker-claude");
            let sdk_root = dir.path().join("sdk").join("claude");
            fs::create_dir_all(&bundle)?;
            fs::create_dir_all(&sdk_root)?;
            fs::write(bundle.join(LOCKFILE), lock)?;
            Ok(Self {
                _dir: dir,
                bundle,
                sdk_root,
            })
        }

        /// Installs the SDK folder `version` holding `lock`.
        fn install(&self, version: &str, lock: &[u8]) -> Result<PathBuf, Box<dyn Error>> {
            let folder = self.sdk_root.join(version);
            fs::create_dir_all(&folder)?;
            fs::write(folder.join(LOCKFILE), lock)?;
            Ok(folder)
        }

        fn find(&self) -> Result<PathBuf, SdkMissing> {
            find(&self.bundle, &self.sdk_root).map(|folder| folder.path)
        }
    }

    fn missing_folder() -> SdkMissing {
        SdkMissing::Folder {
            version: VERSION.to_owned(),
        }
    }

    #[test]
    fn sdk_folder_with_the_bundled_lockfile_is_the_launch_folder() -> Result<(), Box<dyn Error>> {
        let lock = lockfile(VERSION);
        let install = Install::new(&lock)?;
        let path = install.install(VERSION, &lock)?;

        assert_eq!(
            find(&install.bundle, &install.sdk_root),
            Ok(SdkFolder {
                path,
                version: VERSION.to_owned()
            })
        );
        Ok(())
    }

    #[test]
    fn sdk_folder_of_another_version_is_not_used() -> Result<(), Box<dyn Error>> {
        let lock = lockfile(VERSION);
        let install = Install::new(&lock)?;
        install.install("0.3.353", &lockfile("0.3.353"))?;

        assert_eq!(install.find(), Err(missing_folder()));
        Ok(())
    }

    #[test]
    fn sdk_folder_absent_refuses_with_worker_sdk_missing() -> Result<(), Box<dyn Error>> {
        let install = Install::new(&lockfile(VERSION))?;

        let error = install
            .find()
            .err()
            .ok_or("an absent folder was accepted")?;

        assert_eq!(error, missing_folder());
        assert_eq!(
            error.to_string(),
            "worker_sdk_missing: the Claude worker SDK 0.3.354 is not installed; run eawf setup"
        );
        Ok(())
    }

    #[test]
    fn sdk_folder_without_a_lockfile_refuses() -> Result<(), Box<dyn Error>> {
        let install = Install::new(&lockfile(VERSION))?;
        fs::create_dir_all(install.sdk_root.join(VERSION))?;

        assert_eq!(install.find(), Err(missing_folder()));
        Ok(())
    }

    #[test]
    fn sdk_folder_lockfile_differing_by_one_byte_refuses() -> Result<(), Box<dyn Error>> {
        let lock = lockfile(VERSION);
        let install = Install::new(&lock)?;
        for at in [0, lock.len() / 2, lock.len() - 1] {
            let mut changed = lock.clone();
            changed[at] ^= 0x01;
            install.install(VERSION, &changed)?;

            assert_eq!(install.find(), Err(missing_folder()), "byte {at}");
        }
        Ok(())
    }

    #[test]
    fn sdk_folder_lockfile_one_byte_longer_or_shorter_refuses() -> Result<(), Box<dyn Error>> {
        let lock = lockfile(VERSION);
        let install = Install::new(&lock)?;
        let mut longer = lock.clone();
        longer.push(b'\n');
        let shorter = &lock[..lock.len() - 1];
        for changed in [longer.as_slice(), shorter, b""] {
            install.install(VERSION, changed)?;

            assert_eq!(
                install.find(),
                Err(missing_folder()),
                "{} bytes",
                changed.len()
            );
        }
        Ok(())
    }

    #[test]
    fn sdk_folder_bundle_without_a_lockfile_refuses() -> Result<(), Box<dyn Error>> {
        let install = Install::new(&lockfile(VERSION))?;
        fs::remove_file(install.bundle.join(LOCKFILE))?;

        assert_eq!(
            install.find(),
            Err(SdkMissing::Bundle {
                bundle: install.bundle.clone()
            })
        );
        Ok(())
    }

    #[test]
    fn sdk_folder_bundle_lockfile_pinning_no_sdk_refuses() -> Result<(), Box<dyn Error>> {
        let no_sdk = serde_json::to_vec(&json!({"packages": {"": {}}}))?;
        let not_text = serde_json::to_vec(&json!({
            "packages": {"node_modules/@anthropic-ai/claude-agent-sdk": {"version": 3}},
        }))?;
        for lock in [b"not json".to_vec(), b"".to_vec(), no_sdk, not_text] {
            let install = Install::new(&lock)?;
            install.install(VERSION, &lock)?;

            assert!(
                matches!(install.find(), Err(SdkMissing::Bundle { .. })),
                "{}",
                String::from_utf8_lossy(&lock)
            );
        }
        Ok(())
    }

    #[test]
    fn sdk_folder_version_that_is_not_one_plain_component_refuses() -> Result<(), Box<dyn Error>> {
        for version in ["", ".", "..", "../outside", "0.3/354", "0.3\\354", "/abs"] {
            let lock = lockfile(version);
            let install = Install::new(&lock)?;
            // An install at the path the version would name must not
            // count: the version is refused before any folder is read.
            let target: &Path = &install.sdk_root.join(version);
            if fs::create_dir_all(target).is_ok() {
                let _ = fs::write(target.join(LOCKFILE), &lock);
            }

            assert!(
                matches!(install.find(), Err(SdkMissing::Bundle { .. })),
                "{version:?}"
            );
        }
        Ok(())
    }

    /// Dispatches through the hub: the route's refusal and fall-back.
    // The supervisor's fixture launches with the jail off, which runs on
    // Linux only.
    #[cfg(target_os = "linux")]
    mod dispatch {
        use std::error::Error;
        use std::ffi::OsString;
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::{Path, PathBuf};

        use eawf_config::model::Provider;
        use eawf_jail::env::HubEnv;
        use serde_json::Value;

        use crate::worker::claude_sdk::tests::FakeInstall;
        use crate::worker::supervise::Launcher;
        use crate::worker::supervise::tests::{Fixture, SUBSCRIPTION, codes};

        type TestResult = Result<(), Box<dyn Error>>;

        /// A folder holding an `npm` that leaves a marker file when run.
        struct FakeNpm {
            _dir: tempfile::TempDir,
            bin: PathBuf,
        }

        impl FakeNpm {
            fn new() -> Result<Self, Box<dyn Error>> {
                let dir = tempfile::tempdir()?;
                let bin = fs::canonicalize(dir.path())?.join("bin");
                fs::create_dir_all(&bin)?;
                let npm = bin.join("npm");
                fs::write(&npm, "#!/bin/sh\ntouch \"$0.ran\"\n")?;
                fs::set_permissions(&npm, fs::Permissions::from_mode(0o755))?;
                Ok(Self { _dir: dir, bin })
            }

            /// Puts a `codex` that exits at once beside the `npm`.
            fn with_codex(self) -> Result<Self, Box<dyn Error>> {
                let codex = self.bin.join("codex");
                fs::write(&codex, "#!/bin/sh\nexit 1\n")?;
                fs::set_permissions(&codex, fs::Permissions::from_mode(0o755))?;
                Ok(self)
            }

            fn ran(&self) -> bool {
                self.bin.join("npm.ran").exists()
            }

            /// A hub environment whose `PATH` starts at the fake.
            fn env(&self) -> HubEnv {
                let path = std::env::join_paths([self.bin.as_path(), Path::new("/usr/bin")])
                    .unwrap_or_default();
                [(OsString::from("PATH"), path)].into_iter().collect()
            }
        }

        /// A hub whose Claude worker is `fake`, with `npm` on its `PATH`,
        /// the providers `certified` and an operator signed in to Codex.
        async fn fixture(
            fake: &FakeInstall,
            npm: &FakeNpm,
            certified: Vec<Provider>,
        ) -> Result<Fixture, Box<dyn Error>> {
            let install = fake.install.clone();
            let env = npm.env();
            let mut signed_in = Ok(());
            let fixture = Fixture::with(Launcher::Drivers, SUBSCRIPTION, |workers| {
                workers.claude_sdk = install;
                workers.env = env;
                workers.certified = certified;
                let store = workers.operator_home.join(".codex");
                signed_in = fs::create_dir_all(&store)
                    .and_then(|()| fs::write(store.join("auth.json"), "{}"));
            })
            .await?;
            signed_in?;
            Ok(fixture)
        }

        fn opened_runs(fixture: &Fixture) -> Result<Vec<Value>, Box<dyn Error>> {
            Ok(fixture
                .records()?
                .into_iter()
                .filter(|record| record["kind"] == "run.launch")
                .map(|record| record["data"].clone())
                .collect())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn sdk_folder_missing_or_changed_refuses_the_claude_route_and_never_runs_npm()
        -> TestResult {
            let missing = FakeInstall::new(false)?;
            let changed = FakeInstall::new(true)?;
            let mut lock = changed.lock.clone();
            let last = lock.len() - 1;
            lock[last] ^= 0x01;
            changed.install_folder(&lock)?;
            for fake in [&missing, &changed] {
                let npm = FakeNpm::new()?;
                let fixture = fixture(fake, &npm, vec![Provider::Claude]).await?;

                let answer = fixture.dispatch("dispatch").await?;

                assert_eq!(codes(&answer), ["worker_sdk_missing"], "{answer}");
                assert_eq!(
                    answer["errors"][0]["message"],
                    "worker_sdk_missing: the Claude worker SDK 0.3.354 is not installed; run eawf setup",
                    "{answer}"
                );
                assert_eq!(opened_runs(&fixture)?, Vec::<Value>::new(), "no Run opened");
                assert!(!npm.ran(), "the hub ran npm");
            }
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn sdk_folder_missing_falls_back_past_the_claude_route() -> TestResult {
            let fake = FakeInstall::new(false)?;
            let npm = FakeNpm::new()?.with_codex()?;
            let fixture = fixture(&fake, &npm, vec![Provider::Claude, Provider::Codex]).await?;

            let run = fixture.run().await?;
            fixture.ended(&run).await?;

            let launch = fixture.of("run.launch", &run)?;
            assert!(!launch.is_empty(), "{run} has no launch");
            let opened = opened_runs(&fixture)?;
            assert!(
                opened.iter().all(|launch| launch["provider"] == "codex"),
                "{opened:?}"
            );
            assert!(!npm.ran(), "the hub ran npm");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn sdk_folder_matching_launches_the_worker() -> TestResult {
            let fake = FakeInstall::new(true)?;
            let npm = FakeNpm::new()?;
            let fixture = fixture(&fake, &npm, vec![Provider::Claude]).await?;

            let run = fixture.run().await?;

            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["exit_class"], "no_report", "{ended}");
            let spawned = fixture
                .of("run.phase", &run)?
                .into_iter()
                .any(|phase| phase["phase"] == "spawned");
            assert!(spawned, "the worker was not spawned");
            let tree = crate::worker::supervise::tests::repo_at(&fixture.main).worktree("abc-0001");
            assert!(tree.join("launch.json").is_file(), "the worker did not run");
            assert!(!npm.ran(), "the hub ran npm");
            Ok(())
        }
    }
}
