//! Instance selection and the routing decision: every rule of the first
//! match, and every owner state with where the call then runs.

use std::cell::Cell;
use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use eawf_layout::{
    BUILD_INSTANCE, Class, Env, INSTANCE_FILE, Installed, Instance, Owner, ROUTED_VAR, Repo, Route,
    Selection, TEST_INSTANCE, read_owner, route, select,
};

type TestResult = Result<(), Box<dyn Error>>;

/// A temporary folder removed when the test ends, whatever its outcome.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> io::Result<Self> {
        let dir =
            std::env::temp_dir().join(format!("eawf-layout-route-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn env(pairs: &[(&str, &str)]) -> Env {
    pairs.iter().copied().collect()
}

fn instance(name: &str) -> Result<Instance, Box<dyn Error>> {
    Ok(Instance::parse(name)?)
}

fn claimed(name: &str, hub_home: &Path) -> Owner {
    Owner::Claimed {
        instance: name.to_owned(),
        hub_home: hub_home.to_path_buf(),
    }
}

/// An install record whose binary folder is `bin_dir`.
fn record(bin_dir: &Path) -> Option<Installed> {
    Some(Installed {
        bin_dir: bin_dir.to_path_buf(),
        version: "0.1.0-dev.9".to_owned(),
    })
}

/// The file name of the `eawf` binary on this system.
fn eawf_binary() -> String {
    format!("eawf{}", std::env::consts::EXE_SUFFIX)
}

#[test]
fn select_takes_the_first_match_of_flag_variable_program_home_and_build() {
    let all = env(&[("EAWF_INSTANCE", "var"), ("EAWF_HOME", "test-hub-home")]);
    assert_eq!(
        select(Some("flag"), Some("eawf-prog"), "eawf-", &all),
        Selection::Named("flag".to_owned())
    );
    assert_eq!(
        select(None, Some("eawf-prog"), "eawf-", &all),
        Selection::Named("var".to_owned())
    );
    let home_only = env(&[("EAWF_HOME", "test-hub-home")]);
    assert_eq!(
        select(None, Some("eawf-prog"), "eawf-", &home_only),
        Selection::Named("prog".to_owned())
    );
    assert_eq!(
        select(None, Some("eawf"), "eawf-", &home_only),
        Selection::Home(PathBuf::from("test-hub-home"))
    );
    assert_eq!(
        select(None, None, "eawf-", &Env::default()),
        Selection::Compiled
    );
}

#[test]
fn select_counts_an_empty_variable_as_unset_and_matches_only_its_own_prefix() {
    let empty = env(&[("EAWF_INSTANCE", ""), ("EAWF_HOME", "")]);
    assert_eq!(select(None, None, "eawf-", &empty), Selection::Compiled);
    assert_eq!(
        select(None, Some("eawfd-dev"), "eawf-hook-", &Env::default()),
        Selection::Compiled
    );
    assert_eq!(
        select(None, Some("eawf-hook-dev"), "eawf-hook-", &Env::default()),
        Selection::Named("dev".to_owned())
    );
}

#[test]
fn selection_name_reads_the_home_record_and_falls_back_to_test_and_build() {
    let home = Selection::Home(PathBuf::from("test-hub-home"));
    assert_eq!(
        home.clone().name(|path| {
            assert_eq!(path, Path::new("test-hub-home"));
            Some("recorded".to_owned())
        }),
        "recorded"
    );
    assert_eq!(home.name(|_| None), TEST_INSTANCE);
    assert_eq!(Selection::Compiled.name(|_| None), BUILD_INSTANCE);
    assert_eq!(
        Selection::Named("dev".to_owned()).name(|_| Some("other".to_owned())),
        "dev"
    );
}

#[test]
fn route_serves_here_without_an_owner_for_its_own_instance_and_when_routed() -> TestResult {
    let dev = instance("dev")?;
    let reads = Cell::new(0);
    let never = |_: &Path| -> Option<Installed> {
        reads.set(reads.get() + 1);
        None
    };
    assert_eq!(
        route(&dev, &Env::default(), Owner::Unclaimed, "eawf", never),
        Route::Here
    );
    assert_eq!(
        route(
            &dev,
            &Env::default(),
            claimed("dev", Path::new("/h")),
            "eawf",
            never
        ),
        Route::Here
    );
    let routed = env(&[(ROUTED_VAR, "default")]);
    for owner in [
        claimed("default", Path::new("/h")),
        Owner::Unreadable("x".to_owned()),
    ] {
        assert_eq!(route(&dev, &routed, owner, "eawf", never), Route::Here);
    }
    assert_eq!(reads.get(), 0, "no install record is read");
    Ok(())
}

#[test]
fn route_hands_over_to_the_owners_binary_of_the_clients_kind() -> TestResult {
    let scratch = Scratch::new("hop")?;
    fs::write(scratch.0.join(eawf_binary()), "")?;
    let dev = instance("dev")?;
    let hub_home = scratch.0.join("home");
    let found = route(
        &dev,
        &Env::default(),
        claimed("default", &hub_home),
        "eawf",
        |path| {
            assert_eq!(path, hub_home);
            record(&scratch.0)
        },
    );
    let Route::Owner(hop) = found else {
        return Err(format!("expected a hop, got {found:?}").into());
    };
    assert_eq!(hop.owner.as_str(), "default");
    assert_eq!(hop.binary, scratch.0.join(eawf_binary()));
    assert_eq!(hop.version, "0.1.0-dev.9");

    let command = hop.command(&dev, ["status", "--json"]);
    assert_eq!(command.get_program(), hop.binary.as_os_str());
    let args: Vec<&OsStr> = command.get_args().collect();
    assert_eq!(args, ["--instance", "default", "status", "--json"]);
    let routed = command
        .get_envs()
        .find(|(name, _)| *name == ROUTED_VAR)
        .and_then(|(_, value)| value);
    assert_eq!(routed, Some(OsStr::new("dev")));
    let selected = command
        .get_envs()
        .find(|(name, _)| *name == "EAWF_INSTANCE")
        .and_then(|(_, value)| value);
    assert_eq!(selected, Some(OsStr::new("default")));
    Ok(())
}

#[test]
fn route_reports_a_missing_owner_without_a_record_or_without_the_binary() -> TestResult {
    let scratch = Scratch::new("missing")?;
    fs::write(scratch.0.join("eawf-hook"), "")?;
    let dev = instance("dev")?;
    let owner = || claimed("default", Path::new("/h"));
    assert_eq!(
        route(&dev, &Env::default(), owner(), "eawf", |_| None),
        Route::Missing("default".to_owned())
    );
    assert_eq!(
        route(&dev, &Env::default(), owner(), "eawf", |_| record(
            &scratch.0
        )),
        Route::Missing("default".to_owned()),
        "a folder with another binary only"
    );
    Ok(())
}

#[test]
fn route_reports_an_unreadable_record_and_an_owner_name_that_is_no_instance() -> TestResult {
    let dev = instance("dev")?;
    assert_eq!(
        route(
            &dev,
            &Env::default(),
            Owner::Unreadable("EOF".to_owned()),
            "eawf",
            |_| None
        ),
        Route::Unreadable("EOF".to_owned())
    );
    let bad = route(
        &dev,
        &Env::default(),
        claimed("Bad Name", Path::new("/h")),
        "eawf",
        |_| None,
    );
    assert!(matches!(bad, Route::Unreadable(_)), "{bad:?}");
    Ok(())
}

#[test]
fn read_owner_creates_no_folder_and_reads_the_file_when_present() -> TestResult {
    let scratch = Scratch::new("owner")?;
    let repo = Repo {
        main_root: scratch.0.clone(),
        class: Class::Managed,
    };
    assert_eq!(read_owner(&repo)?, None);
    let runtime = scratch.0.join(Repo::RUNTIME_DIR_REL);
    assert!(!runtime.exists(), "a client creates no runtime folder");
    fs::create_dir_all(&runtime)?;
    assert_eq!(read_owner(&repo)?, None);
    fs::write(runtime.join("owner.json"), "{")?;
    assert_eq!(read_owner(&repo)?, Some(b"{".to_vec()));
    assert_eq!(INSTANCE_FILE, "instance.json");
    Ok(())
}
