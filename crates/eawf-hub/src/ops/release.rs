//! The release reads: `release.show` answers a release from the release
//! cache, one `<version>.json` per release in the repository's local
//! release folder, which only the hub writes.

use std::cmp::Ordering;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use eawf_layout::{Class, LocalKind, Repo};
use eawf_model::entity_read::EntityGroup;
use eawf_model::error::ErrorCode;
use eawf_model::release::{ReleaseCacheFile, ReleaseShowParams, ReleaseView};
use eawf_model::seal::Version;

use super::read::collection;
use super::{Call, Method, Reply, params};
use crate::registry::Refusal;
use crate::routes::aggregate::answer_read;

/// The methods this module serves.
pub const METHODS: &[Method] = &[Method {
    name: "release.show",
    handler: show,
}];

/// The extension of a release cache file.
const CACHE_EXTENSION: &str = "json";

/// Answers the release of the named version, or the newest release when
/// none is named.
fn show(call: Call) -> Reply {
    Box::pin(async move {
        let request: ReleaseShowParams = params(call.params)?;
        answer_read(
            &call.hub,
            "release.show",
            &request.cwd,
            move |state, root| {
                let repo = Repo {
                    main_root: root.to_path_buf(),
                    class: Class::Managed,
                };
                let folder = repo
                    .local(LocalKind::Release)
                    .map_err(|error| Refusal::internal("cannot open", root, error))?;
                let legacy: Vec<String> = state.read(|index| {
                    index
                        .entities(collection(EntityGroup::Release))
                        .map(|(version, _)| version.to_owned())
                        .collect()
                });
                read_release(&folder, request.version.as_ref())
                    .map_err(|refusal| kept_as_legacy(refusal, request.version.as_ref(), &legacy))
            },
        )
        .await
    })
}

/// Reads the release `version` from the cache `folder`, or the newest
/// cached release when `version` is `None`.
///
/// # Errors
///
/// Refuses with `identity_not_found` when the cache holds no such
/// release, or no release at all; answers [`Refusal::Internal`] when a
/// cache file cannot be read or fails its closed model.
fn read_release(folder: &Path, version: Option<&Version>) -> Result<ReleaseView, Refusal> {
    let name = match version {
        Some(version) => version.as_str().to_owned(),
        None => newest(folder)?.ok_or_else(|| {
            Refusal::new(
                ErrorCode::IdentityNotFound,
                "no release is recorded in this repository",
                "",
            )
        })?,
    };
    let path = folder.join(format!("{name}.{CACHE_EXTENSION}"));
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(Refusal::Domain(eawf_model::error::DomainError {
                code: ErrorCode::IdentityNotFound,
                message: format!("release {name} is not recorded in this repository"),
                entity_ref: Some(name),
                guard: None,
                remediation: "run eawf release list to see the recorded releases".to_owned(),
            }));
        }
        Err(error) => return Err(Refusal::internal("cannot read", &path, error)),
    };
    let file: ReleaseCacheFile = serde_json::from_str(&text)
        .map_err(|error| Refusal::internal("cannot parse", &path, error))?;
    Ok(file.into())
}

/// Returns `refusal`, a release the cache does not hold, as the refusal of
/// a release the import kept as a legacy record: `version`, or the newest
/// of `legacy` when none is named. A legacy record states no gate run,
/// approval or targets, so it is no release cache and answers no view.
fn kept_as_legacy(refusal: Refusal, version: Option<&Version>, legacy: &[String]) -> Refusal {
    let named = match version {
        Some(version) => legacy.iter().find(|kept| *kept == version.as_str()),
        None => legacy.iter().max_by(|left, right| precedence(left, right)),
    };
    match (&refusal, named) {
        (Refusal::Domain(error), Some(kept)) if error.code == ErrorCode::IdentityNotFound => {
            Refusal::Domain(eawf_model::error::DomainError {
                code: ErrorCode::IdentityNotFound,
                message: format!(
                    "release {kept} is a 0.7.4 release the import kept as a legacy record; it has no release cache"
                ),
                entity_ref: Some(kept.clone()),
                guard: None,
                remediation: "run eawf release list to read the legacy record".to_owned(),
            })
        }
        _ => refusal,
    }
}

/// Returns the version of the newest cache file in `folder` by version
/// precedence; `None` when it holds none.
fn newest(folder: &Path) -> Result<Option<String>, Refusal> {
    let entries =
        fs::read_dir(folder).map_err(|error| Refusal::internal("cannot list", folder, error))?;
    let mut best: Option<String> = None;
    for entry in entries {
        let path = entry
            .map_err(|error| Refusal::internal("cannot list", folder, error))?
            .path();
        let Some(version) = cache_version(&path) else {
            continue;
        };
        if best
            .as_deref()
            .is_none_or(|best| precedence(&version, best) == Ordering::Greater)
        {
            best = Some(version);
        }
    }
    Ok(best)
}

/// Returns the version a release cache file at `path` records, from its
/// name `<version>.json`; `None` for a file of another name, which is not
/// a release cache file.
pub(crate) fn cache_version(path: &Path) -> Option<String> {
    if path
        .extension()
        .is_none_or(|extension| extension != CACHE_EXTENSION)
    {
        return None;
    }
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| stem.parse::<Version>().is_ok())
        .map(str::to_owned)
}

/// Orders two versions by semantic version precedence: the numeric core
/// first, then a release above any of its pre-releases, then the
/// pre-release identifiers left to right, numeric ones below text ones.
fn precedence(left: &str, right: &str) -> Ordering {
    let (left_core, left_pre) = split(left);
    let (right_core, right_pre) = split(right);
    left_core
        .cmp(&right_core)
        .then_with(|| match (left_pre, right_pre) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(left), Some(right)) => {
                let mut left = left.split('.');
                let mut right = right.split('.');
                loop {
                    match (left.next(), right.next()) {
                        (None, None) => return Ordering::Equal,
                        (None, Some(_)) => return Ordering::Less,
                        (Some(_), None) => return Ordering::Greater,
                        (Some(a), Some(b)) => {
                            let order = match (a.parse::<u64>(), b.parse::<u64>()) {
                                (Ok(a), Ok(b)) => a.cmp(&b),
                                (Ok(_), Err(_)) => Ordering::Less,
                                (Err(_), Ok(_)) => Ordering::Greater,
                                (Err(_), Err(_)) => a.cmp(b),
                            };
                            if order != Ordering::Equal {
                                return order;
                            }
                        }
                    }
                }
            }
        })
}

/// Splits a version into its numeric core and its pre-release part. The
/// version was validated on entry, so each core part is a number.
fn split(version: &str) -> ([u64; 3], Option<&str>) {
    let (core, pre) = version
        .split_once('-')
        .map_or((version, None), |(core, pre)| (core, Some(pre)));
    let mut parts = core.split('.').map(|part| part.parse::<u64>().unwrap_or(0));
    let core = [
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    ];
    (core, pre)
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::precedence;

    #[test]
    fn precedence_orders_core_then_release_above_pre_release_then_identifiers() {
        assert_eq!(precedence("0.10.0", "0.9.9"), Ordering::Greater);
        assert_eq!(precedence("0.1.0", "0.1.0-dev.3"), Ordering::Greater);
        assert_eq!(precedence("0.1.0-dev.10", "0.1.0-dev.9"), Ordering::Greater);
        assert_eq!(precedence("0.1.0-dev.1", "0.1.0-dev"), Ordering::Greater);
        assert_eq!(precedence("0.1.0-1", "0.1.0-dev"), Ordering::Less);
        assert_eq!(precedence("1.2.3", "1.2.3"), Ordering::Equal);
    }
}
