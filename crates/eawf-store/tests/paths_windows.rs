//! The Windows canonical form a `repo_id` is computed over, checked on
//! every host as a pure string mapping: every spelling of one folder gives
//! one canonical form and one `repo_id`, and a reserved device name is
//! refused.

use std::error::Error;

use eawf_store::registry::{PathError, canonical_windows_path, windows_repo_id};

type TestResult = Result<(), Box<dyn Error>>;

#[test]
fn paths_windows_spellings_of_one_folder_give_one_canonical_form_and_repo_id() -> TestResult {
    let spellings = [
        r"C:\Repo",
        "c:/repo/",
        r"\\?\C:\Repo",
        r"C:\\Repo\",
        r"\\?\c:\REPO\",
    ];
    let id = windows_repo_id(spellings[0])?;
    for spelling in spellings {
        assert_eq!(canonical_windows_path(spelling)?, r"C:\REPO", "{spelling}");
        assert_eq!(windows_repo_id(spelling)?, id, "{spelling}");
    }
    assert_eq!(id.as_str().len(), 16);
    assert_ne!(windows_repo_id(r"C:\Repo2")?, id);
    Ok(())
}

#[test]
fn paths_windows_unc_spellings_give_one_canonical_form() -> TestResult {
    for spelling in [
        r"\\?\UNC\server\share\Repo",
        r"\\server\share\repo\",
        "//Server/Share/Repo",
    ] {
        assert_eq!(
            canonical_windows_path(spelling)?,
            r"\\SERVER\SHARE\REPO",
            "{spelling}"
        );
    }
    Ok(())
}

#[test]
fn paths_windows_upper_cases_by_single_characters() -> TestResult {
    // The ordinal mapping is one character to one character, so a letter
    // whose full upper case is two characters keeps its own spelling.
    assert_eq!(
        canonical_windows_path("c:/d\u{e9}p\u{f4}t/stra\u{df}e")?,
        "C:\\D\u{c9}P\u{d4}T\\STRA\u{df}E"
    );
    Ok(())
}

#[test]
fn paths_windows_refuses_a_reserved_device_name_in_any_component() {
    for (spelling, component) in [
        (r"C:\work\CON\repo", "CON"),
        (r"C:\work\con", "con"),
        (r"C:\work\nul.txt\repo", "nul.txt"),
        (r"C:\work\Aux ", "Aux "),
        (r"C:\COM1", "COM1"),
        (r"C:\work\com0", "com0"),
        ("C:\\work\\LPT\u{b3}", "LPT\u{b3}"),
        (r"\\?\C:\lpt9.log", "lpt9.log"),
        ("c:/prn/", "prn"),
    ] {
        assert_eq!(
            canonical_windows_path(spelling),
            Err(PathError::ReservedName {
                path: spelling.to_owned(),
                component: component.to_owned(),
            }),
            "{spelling}"
        );
        assert!(windows_repo_id(spelling).is_err(), "{spelling}");
    }
}

#[test]
fn paths_windows_accepts_names_that_only_resemble_a_device() -> TestResult {
    for spelling in [
        r"C:\CONSOLE",
        r"C:\work\COM10",
        r"C:\work\LPT",
        r"C:\work\xcon",
        r"C:\work\nul-repo",
    ] {
        canonical_windows_path(spelling)?;
    }
    Ok(())
}
