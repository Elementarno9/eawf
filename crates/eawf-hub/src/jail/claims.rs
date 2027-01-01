//! Comparing what a Run changed with its report and its Task's write claims.
//!
//! The hub commits what the worktree holds, so the report has to name every
//! changed path and no other, and each of them has to lie below a write
//! claim. Paths are compared by their exact bytes and whole segments: `src/a`
//! covers `src/a/b.rs` and not `src/ab.rs`.

use std::collections::BTreeSet;

use eawf_model::keys::TaskKey;
use eawf_model::rows::RepoPath;

/// The most paths one list of an error names.
const NAMED_MAX: usize = 20;

/// What the next Run is to do about the unchanged paths of a report. git can
/// print one as changed when the worker took it out of its index alone.
const LEAVE_OUT: &str = "(leave an unchanged path out of the report)";

/// Why the changes of a Run are not committed. Each list of paths names at
/// most [`NAMED_MAX`] of them.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClaimsError {
    /// The Run changed paths no write claim of its Task covers.
    #[error("write_claim_violation: {task} changed paths outside its write claims: {paths}")]
    Unclaimed {
        /// The Task.
        task: TaskKey,
        /// The paths.
        paths: String,
    },
    /// The report does not list exactly the changed paths.
    #[error("changed_paths_mismatch: {task} {differences}")]
    Mismatch {
        /// The Task.
        task: TaskKey,
        /// The changed paths the report does not list, after `unlisted: `,
        /// and the listed ones that did not change, after `unchanged: ` and
        /// with what to do about them. A side with no path is left out.
        differences: String,
    },
}

/// Checks that `changed`, the paths the Run of `task` changed, each named
/// once, are exactly those its report lists in `listed`, and that each equals
/// a path of `claims` or lies below one. No claim covers no path. A changed
/// path that ends with `/`, as git names a repository inside the worktree,
/// may be listed without it.
///
/// # Errors
///
/// Returns [`ClaimsError::Unclaimed`] for a path outside the claims, also
/// when the report differs too, and [`ClaimsError::Mismatch`] when only the
/// report does.
pub fn check(
    task: &TaskKey,
    changed: &[Vec<u8>],
    listed: &[RepoPath],
    claims: &[RepoPath],
) -> Result<(), ClaimsError> {
    let covered = |path: &[u8]| {
        claims.iter().any(|claim| {
            let claim = claim.as_str().trim_end_matches('/').as_bytes();
            path.strip_prefix(claim)
                .is_some_and(|rest| matches!(rest.first(), None | Some(b'/')))
        })
    };
    let changed: BTreeSet<&[u8]> = changed.iter().map(Vec::as_slice).collect();
    let unclaimed = named(changed.iter().copied().filter(|path| !covered(path)));
    if let Some(paths) = unclaimed {
        return Err(ClaimsError::Unclaimed {
            task: task.clone(),
            paths,
        });
    }
    let listed: BTreeSet<&[u8]> = listed
        .iter()
        .map(|path| {
            let path = path.as_str().as_bytes();
            let folder = [path, b"/"].concat();
            let named = changed.get(path).or_else(|| changed.get(folder.as_slice()));
            named.copied().unwrap_or(path)
        })
        .collect();
    let unlisted = named(changed.difference(&listed).copied());
    let unchanged = named(listed.difference(&changed).copied());
    let differences: Vec<String> = [
        unlisted.map(|paths| format!("unlisted: {paths}")),
        unchanged.map(|paths| format!("unchanged: {paths} {LEAVE_OUT}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if differences.is_empty() {
        return Ok(());
    }
    Err(ClaimsError::Mismatch {
        task: task.clone(),
        differences: differences.join("; "),
    })
}

/// Returns the first [`NAMED_MAX`] of `paths` with commas between them and how
/// many more there are; `None` for no path. A control character is written as
/// its escape, so a file name adds no line to an error.
pub(super) fn named<'a>(paths: impl Iterator<Item = &'a [u8]>) -> Option<String> {
    let mut names: Vec<String> = Vec::new();
    let mut more = 0_usize;
    for path in paths {
        if names.len() == NAMED_MAX {
            more += 1;
            continue;
        }
        let mut name = String::new();
        for letter in String::from_utf8_lossy(path).chars() {
            if letter.is_control() {
                name.extend(letter.escape_default());
            } else {
                name.push(letter);
            }
        }
        names.push(name);
    }
    if names.is_empty() {
        return None;
    }
    let mut text = names.join(", ");
    if more > 0 {
        text.push_str(&format!(" and {more} more"));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use eawf_model::rows::RepoPath;

    use super::check;

    type TestResult = Result<(), Box<dyn Error>>;

    fn paths(names: &[&str]) -> Result<Vec<RepoPath>, Box<dyn Error>> {
        Ok(names
            .iter()
            .map(|name| name.parse())
            .collect::<Result<_, _>>()?)
    }

    /// The message of a check of ABC-0001 that refuses, empty for one that
    /// passes.
    fn refusal(
        changed: &[&str],
        listed: &[&str],
        claims: &[&str],
    ) -> Result<String, Box<dyn Error>> {
        let changed: Vec<Vec<u8>> = changed
            .iter()
            .map(|path| path.as_bytes().to_vec())
            .collect();
        let checked = check(
            &"ABC-0001".parse()?,
            &changed,
            &paths(listed)?,
            &paths(claims)?,
        );
        Ok(checked.map_or_else(|error| error.to_string(), |()| String::new()))
    }

    #[test]
    fn claims_check_takes_whole_segments_and_exact_bytes() -> TestResult {
        for (path, claim, passes) in [
            ("src/a", "src/a", true),
            ("src/a", "src/a/", true),
            ("src/a/b.rs", "src/a", true),
            ("src/a/b.rs", "src/a/", true),
            ("src/ab", "src/a", false),
            ("src/a.rs", "src/a", false),
            ("src", "src/a", false),
            ("src/A", "src/a", false),
            ("src/e\u{301}", "src/\u{e9}", false),
        ] {
            let message = refusal(&[path], &[path], &[claim])?;
            assert_eq!(message.is_empty(), passes, "{path} in {claim}: {message}");
        }
        assert_eq!(
            refusal(&["a"], &["a"], &[])?,
            "write_claim_violation: ABC-0001 changed paths outside its write claims: a"
        );
        assert_eq!(refusal(&[], &[], &[])?, "", "no change needs no claim");
        Ok(())
    }

    #[test]
    fn claims_check_names_each_side_that_differs() -> TestResult {
        let claims = ["src"];
        for (changed, listed, message) in [
            (&["src/a"][..], &[][..], "unlisted: src/a"),
            (
                &[],
                &["src/a"],
                "unchanged: src/a (leave an unchanged path out of the report)",
            ),
            (&["src/a/"], &["src/a"], ""),
            (&["src/a/"], &["src/a/"], ""),
            (&["src/a/"], &[], "unlisted: src/a/"),
            // A file that became a repository is gone, and the folder is new.
            (&["src/a", "src/a/"], &["src/a"], "unlisted: src/a/"),
            (
                &["src/a", "src/b", "src/c"],
                &["src/d", "src/b", "src/b"],
                "unlisted: src/a, src/c; unchanged: src/d (leave an unchanged path out of the report)",
            ),
            (&["src/a\nb"], &[], "unlisted: src/a\\nb"),
        ] {
            let expected = if message.is_empty() {
                String::new()
            } else {
                format!("changed_paths_mismatch: ABC-0001 {message}")
            };
            assert_eq!(refusal(changed, listed, &claims)?, expected);
        }
        // The claim goes first when both are broken.
        assert_eq!(
            refusal(&["docs/a", "src/a"], &["src/b"], &claims)?,
            "write_claim_violation: ABC-0001 changed paths outside its write claims: docs/a"
        );
        Ok(())
    }

    #[test]
    fn claims_check_names_twenty_paths_and_counts_the_rest() -> TestResult {
        let names: Vec<String> = (0..22).map(|number| format!("f{number:02}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        for (count, end) in [
            (20, "f18, f19"),
            (21, "f19 and 1 more"),
            (22, "f19 and 2 more"),
        ] {
            let message = refusal(&names[..count], &[], &["docs"])?;
            assert!(message.ends_with(end), "{message}");
        }
        Ok(())
    }

    #[test]
    fn claims_check_never_takes_a_name_that_is_no_text_for_a_listed_one() -> TestResult {
        let refused = check(
            &"ABC-0001".parse()?,
            &[b"a\xff".to_vec()],
            &paths(&["a\u{fffd}"])?,
            &paths(&["a\u{fffd}", "b"])?,
        );
        assert!(refused.is_err());
        Ok(())
    }
}
