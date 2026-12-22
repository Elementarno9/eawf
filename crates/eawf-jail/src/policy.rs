//! The `JailPolicy` a Run's jail is built from, compiled once per Run from
//! the profile, the activity and the binding, with its digest.

use eawf_model::keys::{Digest, JobKey, TaskKey};
use eawf_model::run::RunBinding;
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use crate::activity::{Activity, EgressClass};

/// The revision of the rules [`JailPolicy::compile`] applies. Any change
/// to what a policy holds or how it is compiled raises it, so two equal
/// digests always name the same rules.
pub const POLICY_REVISION: u32 = 1;

/// The `jail.profile` setting: how much a Run may do without a review.
/// No profile removes the jail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    /// Reviews first registry use, denies documentation and web hosts.
    Strict,
    /// The default: registries and documentation open, the web under the
    /// research quota.
    Standard,
    /// Opens registries, documentation and, for research, the web.
    Trusting,
}

/// What one Run's jail lets it reach. The hub compiles it once when the
/// Run starts, the back ends render it, and nothing else decides what a
/// worker can reach.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JailPolicy {
    /// The [`POLICY_REVISION`] the policy was compiled under.
    pub policy_revision: u32,
    /// The effective `jail.profile` setting.
    pub profile: Profile,
    /// The activity of the Run's typed contract.
    pub activity: Activity,
    /// The Task the Run works for; absent for a job or helper Run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskKey>,
    /// The skill job the Run is a round of, the scope key of a `job`
    /// grant; absent for a Task or helper Run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<JobKey>,
    /// What the Run reaches through the egress proxy.
    pub net: NetPolicy,
}

/// The network half of a [`JailPolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NetPolicy {
    /// The classes open to the Run, from its activity alone.
    pub egress_classes: &'static [EgressClass],
}

/// Why a [`JailPolicy`] digest did not form.
#[derive(Debug, thiserror::Error)]
#[error("jail policy digest did not form: {reason}")]
pub struct DigestError {
    /// The serialiser's or the digest parser's message.
    pub reason: String,
}

impl JailPolicy {
    /// Compiles the policy of one Run.
    ///
    /// `profile` is the effective `jail.profile` setting, `activity` the
    /// activity copied from the Run's typed contract, which alone opens
    /// egress classes, and `binding` what the Run works for.
    #[must_use]
    pub fn compile(profile: Profile, activity: Activity, binding: &RunBinding) -> Self {
        let (task, job) = match binding {
            RunBinding::Task(task) => (Some(task.clone()), None),
            RunBinding::Job(job) => (None, Some(job.clone())),
            RunBinding::Helper => (None, None),
        };
        Self {
            policy_revision: POLICY_REVISION,
            profile,
            activity,
            task,
            job,
            net: NetPolicy {
                egress_classes: activity.egress_classes(),
            },
        }
    }

    /// Returns the sha256 digest of the policy's canonical form, which the
    /// Run's first log row and each of its sandbox decision rows carry.
    /// The canonical form is the policy's compact JSON: fields in
    /// declaration order, no map, an absent binding left out, so equal
    /// policies give equal bytes.
    ///
    /// # Errors
    ///
    /// Returns a [`DigestError`] when the policy does not serialise or the
    /// digest does not parse, which a policy of names and keys never
    /// causes.
    pub fn digest(&self) -> Result<Digest, DigestError> {
        let canonical = serde_json::to_vec(self).map_err(|error| DigestError {
            reason: error.to_string(),
        })?;
        let hex: String = Sha256::digest(&canonical)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Digest::try_from(format!("sha256:{hex}")).map_err(|error| DigestError {
            reason: error.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use eawf_model::keys::{Digest, JobKey, TaskKey};
    use eawf_model::run::RunBinding;

    use super::{DigestError, JailPolicy, Profile};
    use crate::activity::Activity;
    use crate::activity::EgressClass::{Docs, Granted, Provider, Registry, Web};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn task(key: &str) -> Result<RunBinding, Box<dyn std::error::Error>> {
        Ok(RunBinding::Task(key.parse::<TaskKey>()?))
    }

    fn job(key: &str) -> Result<RunBinding, Box<dyn std::error::Error>> {
        Ok(RunBinding::Job(key.parse::<JobKey>()?))
    }

    #[test]
    fn jail_policy_activity_classes_follow_the_activity_table() {
        let table = [
            (
                Activity::Research,
                &[Provider, Docs, Registry, Granted, Web][..],
            ),
            (Activity::Plan, &[Provider, Docs, Granted]),
            (Activity::Design, &[Provider, Docs, Granted]),
            (Activity::Implement, &[Provider, Registry, Granted]),
            (Activity::Test, &[Provider, Registry, Granted]),
            (Activity::Review, &[Provider]),
            (Activity::Integrate, &[Provider, Granted]),
            (Activity::Commit, &[Provider, Granted]),
            (Activity::Release, &[Provider, Granted]),
            (Activity::Deploy, &[Provider, Granted]),
            (Activity::Operate, &[Provider, Granted]),
        ];
        for (activity, classes) in table {
            let policy = JailPolicy::compile(Profile::Standard, activity, &RunBinding::Helper);
            assert_eq!(policy.net.egress_classes, classes, "{activity:?}");
        }
    }

    #[test]
    fn jail_policy_activity_classes_of_activity_none_are_provider_only() {
        for profile in [Profile::Strict, Profile::Standard, Profile::Trusting] {
            let policy = JailPolicy::compile(profile, Activity::None, &RunBinding::Helper);
            assert_eq!(policy.net.egress_classes, [Provider], "{profile:?}");
        }
    }

    #[test]
    fn jail_policy_activity_classes_ignore_the_binding() -> TestResult {
        for binding in [task("EAWF-0001")?, job("JOB-0001")?, RunBinding::Helper] {
            let policy = JailPolicy::compile(Profile::Standard, Activity::Review, &binding);
            assert_eq!(policy.net.egress_classes, [Provider], "{binding:?}");
        }
        Ok(())
    }

    #[test]
    fn jail_policy_carries_the_key_of_its_binding_only() -> TestResult {
        let bound =
            JailPolicy::compile(Profile::Standard, Activity::Implement, &task("EAWF-0001")?);
        assert_eq!(bound.task, Some("EAWF-0001".parse()?));
        assert_eq!(bound.job, None);
        let round = JailPolicy::compile(Profile::Standard, Activity::Research, &job("JOB-0001")?);
        assert_eq!(round.task, None);
        assert_eq!(round.job, Some("JOB-0001".parse()?));
        let helper = JailPolicy::compile(Profile::Standard, Activity::None, &RunBinding::Helper);
        assert_eq!((helper.task, helper.job), (None, None));
        Ok(())
    }

    #[test]
    fn policy_digest_stable_for_equal_inputs() -> Result<(), DigestError> {
        let binding = RunBinding::Helper;
        let first = JailPolicy::compile(Profile::Standard, Activity::Implement, &binding);
        let second = JailPolicy::compile(Profile::Standard, Activity::Implement, &binding);
        assert_eq!(first.digest()?, second.digest()?);
        Ok(())
    }

    #[test]
    fn policy_digest_stable_is_a_sha256_digest_of_the_canonical_json() -> TestResult {
        let policy = JailPolicy::compile(Profile::Standard, Activity::None, &RunBinding::Helper);
        assert_eq!(
            serde_json::to_string(&policy)?,
            r#"{"policy_revision":1,"profile":"standard","activity":"none","net":{"egress_classes":["provider"]}}"#
        );
        let digest: Digest = policy.digest()?;
        assert!(digest.as_str().starts_with("sha256:"), "{digest}");
        Ok(())
    }

    #[test]
    fn policy_digest_stable_changes_with_each_input() -> TestResult {
        let base = || task("EAWF-0001");
        let reference =
            JailPolicy::compile(Profile::Standard, Activity::Implement, &base()?).digest()?;
        let changed = [
            JailPolicy::compile(Profile::Strict, Activity::Implement, &base()?),
            JailPolicy::compile(Profile::Trusting, Activity::Implement, &base()?),
            // Implement and test open the same classes; the activity
            // still counts on its own.
            JailPolicy::compile(Profile::Standard, Activity::Test, &base()?),
            JailPolicy::compile(Profile::Standard, Activity::Implement, &task("EAWF-0002")?),
            JailPolicy::compile(Profile::Standard, Activity::Implement, &job("JOB-0001")?),
            JailPolicy::compile(Profile::Standard, Activity::Implement, &RunBinding::Helper),
        ];
        for policy in changed {
            assert_ne!(policy.digest()?, reference, "{policy:?}");
        }
        Ok(())
    }
}
