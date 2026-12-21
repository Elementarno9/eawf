//! The registry task, the only writer of `registry.json`.
//!
//! Every registry change of the hub runs through [`RegistryTask::update`],
//! one at a time: it reads the file, applies the change and writes the
//! file whole by temporary file and rename, so two operations never
//! interleave and a crash leaves the old file or the new one. The file is
//! read again for each operation, so a registry the operator restored or
//! moved away is seen at once. A file that fails its closed model is never
//! rewritten: every operation that needs it is refused naming the parse
//! position.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_layout::Instance;
use eawf_model::error::{DomainError, ErrorCode, RefusedStatus};
use eawf_model::format::FORMAT_WRITE;
use eawf_model::repo_ops::RepoEntry;
use eawf_model::seal::UtcTimestamp;
use eawf_store::registry::{Registry, RegistryError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::jsonrpc::RpcError;
use crate::ops::repo::entry_answer;
use crate::ops::result;
use crate::ownership::OwnerRecord;
use crate::server::Hub;

/// The registry's file name in the hub home.
pub const REGISTRY_FILE: &str = "registry.json";

/// The seconds of one day.
const DAY: u64 = 86_400;

/// The instance a hub serves, as it names itself in `owner.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The instance this hub belongs to.
    pub instance: Instance,
    /// The hub home of the instance.
    pub hub_home: PathBuf,
    /// The version of the running binary.
    pub version: String,
    /// The store format the running binary writes.
    pub store_format: u32,
}

impl Identity {
    /// Returns the identity of the running binary for `instance`, whose hub
    /// home is `hub_home`.
    #[must_use]
    pub fn running(instance: Instance, hub_home: PathBuf) -> Self {
        Self {
            instance,
            hub_home,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            store_format: FORMAT_WRITE,
        }
    }

    /// Returns the `owner.json` record that claims a repository for this
    /// instance now.
    ///
    /// # Errors
    ///
    /// Returns the refusal of [`now`].
    pub fn owner_record(&self) -> Result<OwnerRecord, Refusal> {
        Ok(OwnerRecord {
            instance: self.instance.as_str().to_owned(),
            hub_home: self.hub_home.clone(),
            version: self.version.clone(),
            store_format: self.store_format,
            claimed_at: now()?,
        })
    }
}

/// Why an operation did not go through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The request is refused by a domain rule; answered as a result with
    /// `status: "refused"`, nothing written.
    Domain(DomainError),
    /// A file or a program the operation needs failed; answered as the
    /// JSON-RPC internal error, which the command line exits 5 with.
    Internal(String),
}

impl Refusal {
    /// Builds a domain refusal with `code`, the one-sentence `message` and
    /// the next step `remediation`, empty when there is none.
    #[must_use]
    pub fn new(
        code: ErrorCode,
        message: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self::Domain(DomainError {
            code,
            message: message.into(),
            entity_ref: None,
            guard: None,
            remediation: remediation.into(),
        })
    }

    /// Builds the internal failure of `what` on `path`.
    #[must_use]
    pub fn internal(what: &str, path: &Path, error: impl std::fmt::Display) -> Self {
        Self::Internal(format!("{what} {}: {error}", path.display()))
    }
}

/// The answer of a refused operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refused {
    /// Always `refused`.
    pub status: RefusedStatus,
    /// The operation name, such as `repo.add`.
    pub operation: String,
    /// The refusals; one for every registry operation.
    pub errors: Vec<DomainError>,
}

/// The registry task of one hub: the path of its `registry.json`, the
/// identity it claims repositories under, and the lock that runs its
/// changes one at a time.
#[derive(Debug)]
pub struct RegistryTask {
    identity: Identity,
    path: PathBuf,
    writing: Mutex<()>,
}

impl RegistryTask {
    /// Builds the task of the hub `identity` names and reads its registry
    /// once, logging what it holds. A missing file is an empty registry;
    /// one that fails its parse is logged once here and refused on each
    /// later use, as the hub must still bind and answer.
    #[must_use]
    pub fn load(identity: Identity) -> Self {
        let path = identity.hub_home.join(REGISTRY_FILE);
        match Registry::read(&path) {
            Ok(registry) => tracing::info!(
                repos = registry.repos.len(),
                workspaces = registry.workspaces.len(),
                "registry read"
            ),
            Err(error) => tracing::warn!(%error, "registry unreadable; serving no repository"),
        }
        Self {
            identity,
            path,
            writing: Mutex::new(()),
        }
    }

    /// Returns the identity repositories are claimed under.
    #[must_use]
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// Reads the registry as it is on disk.
    ///
    /// # Errors
    ///
    /// Returns a `repo_not_registered` refusal naming the parse position
    /// when the file fails its closed model, and [`Refusal::Internal`] when
    /// it exists but cannot be read.
    pub fn read(&self) -> Result<Registry, Refusal> {
        Registry::read(&self.path).map_err(|error| match error {
            RegistryError::Parse {
                line,
                column,
                reason,
                ..
            } => Refusal::new(
                ErrorCode::RepoNotRegistered,
                format!("registry.json does not parse: {reason} at {line}:{column}"),
                "restore it or move it away, then run eawf import --registry or eawf repo add",
            ),
            RegistryError::Io { reason, .. } => {
                Refusal::internal("cannot read", &self.path, reason)
            }
        })
    }

    /// Lists every registration, in project code order, as the hub
    /// answers it.
    ///
    /// # Errors
    ///
    /// Returns the refusals of [`RegistryTask::read`]: a registry that
    /// fails its parse refuses the list with `repo_not_registered` naming
    /// the parse position.
    pub fn list(&self) -> Result<Vec<RepoEntry>, Refusal> {
        Ok(self.read()?.repos.values().map(entry_answer).collect())
    }

    /// Runs `change` on the registry as it is on disk, alone, and writes the
    /// registry back when `change` altered it. A refusal from `change`
    /// writes nothing, so `change` validates before it acts.
    ///
    /// Returns what `change` returned, once the registry is written.
    ///
    /// # Errors
    ///
    /// Returns the refusals of [`RegistryTask::read`], the refusal of
    /// `change`, and [`Refusal::Internal`] when the registry cannot be
    /// written; the old file then stays.
    pub fn update<T>(
        &self,
        change: impl FnOnce(&mut Registry) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        let _alone = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let before = self.read()?;
        let mut registry = before.clone();
        let answer = change(&mut registry)?;
        if registry != before {
            registry
                .write(&self.path)
                .map_err(|error| Refusal::internal("cannot write", &self.path, error))?;
        }
        Ok(answer)
    }
}

/// Runs `work` with the registry task of `hub` on the blocking pool, as it reads and writes files and runs git, and answers
/// its outcome: the typed result, or a result with `status: "refused"` for
/// a domain refusal.
///
/// # Errors
///
/// Returns [`RpcError::Internal`] for [`Refusal::Internal`], and when the
/// work panicked.
pub async fn answer<T, W>(hub: Arc<Hub>, operation: &str, work: W) -> Result<Value, RpcError>
where
    T: Serialize + Send + 'static,
    W: FnOnce(&RegistryTask) -> Result<T, Refusal> + Send + 'static,
{
    let outcome = tokio::task::spawn_blocking(move || work(&hub.registry))
        .await
        .map_err(|error| RpcError::Internal(error.to_string()))?;
    match outcome {
        Ok(answer) => result(&answer),
        Err(Refusal::Domain(error)) => result(&Refused {
            status: RefusedStatus::Refused,
            operation: operation.to_owned(),
            errors: vec![error],
        }),
        Err(Refusal::Internal(message)) => Err(RpcError::Internal(message)),
    }
}

/// Returns the current time, RFC 3339 in UTC to the second.
///
/// # Errors
///
/// Returns [`Refusal::Internal`] when the system clock reads before 1970
/// or past year 9999, which no form of the timestamp can hold.
pub fn now() -> Result<UtcTimestamp, Refusal> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Refusal::Internal(format!("system clock: {error}")))?
        .as_secs();
    let (year, month, day) = civil_from_days(seconds / DAY);
    let time = seconds % DAY;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3_600,
        time % 3_600 / 60,
        time % 60
    )
    .parse()
    .map_err(|error| Refusal::Internal(format!("system clock: {error}")))
}

/// Returns the proleptic Gregorian date of the day `days` after
/// 1970-01-01, by Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = z % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::civil_from_days;

    #[test]
    fn civil_from_days_maps_epoch_leap_day_and_year_end() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(20_818), (2026, 12, 31));
    }
}
