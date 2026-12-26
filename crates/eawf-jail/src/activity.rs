//! A Run's activity, read from its typed Run contract, and the egress
//! classes each activity opens.

use eawf_model::kind::{DeclaredKind, TaskKind};
use serde::Serialize;

/// What a Run does: one of the closed activity set of model and effort
/// routing, or `none` for a helper Run bound to no Task and no job. The
/// hub reads it from the Run's typed contract, never from prose, and it
/// alone decides which egress classes the Run gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    /// A study whose output is a brief.
    Research,
    /// Planning a Milestone.
    Plan,
    /// Designing a change.
    Design,
    /// Editing the worktree: code, documentation or tooling.
    Implement,
    /// Designing, adding or running tests.
    Test,
    /// Reviewing work, also a reviewer Run deciding a boundary request.
    Review,
    /// Integrating a Batch.
    Integrate,
    /// Preparing a commit.
    Commit,
    /// Preparing a release.
    Release,
    /// Deploying a release.
    Deploy,
    /// Operating a deployment.
    Operate,
    /// A helper Run with no binding.
    None,
}

impl Activity {
    /// Returns the activity the dispatcher writes into the Run contract of
    /// a Task Run of `kind`. Every kind but `research` edits the worktree
    /// and may build, test or render documentation, which needs the
    /// package registries and not the open web, so it maps to `implement`;
    /// an imported legacy Task counts as a `feature`.
    #[must_use]
    pub const fn for_task(kind: DeclaredKind) -> Self {
        match kind {
            DeclaredKind::Kind(TaskKind::Research) => Self::Research,
            DeclaredKind::Kind(
                TaskKind::Feature | TaskKind::Fix | TaskKind::Docs | TaskKind::Chore,
            )
            | DeclaredKind::Legacy => Self::Implement,
        }
    }

    /// Returns the egress classes a Run of this activity opens, in the
    /// order of the activity table. No other input opens a class.
    #[must_use]
    pub const fn egress_classes(self) -> &'static [EgressClass] {
        use EgressClass::{Docs, Granted, Provider, Registry, Web};
        match self {
            Self::Research => &[Provider, Docs, Registry, Granted, Web],
            Self::Plan | Self::Design => &[Provider, Docs, Granted],
            Self::Implement | Self::Test => &[Provider, Registry, Granted],
            Self::Review | Self::None => &[Provider],
            Self::Integrate | Self::Commit | Self::Release | Self::Deploy | Self::Operate => {
                &[Provider, Granted]
            }
        }
    }
}

/// A class of hosts the egress proxy opens to a Run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressClass {
    /// The API and token refresh hosts of the Run's own provider.
    Provider,
    /// The Python, npm and Rust package registries.
    Registry,
    /// The shipped list of vendor documentation domains.
    Docs,
    /// The hosts the `network.allow.run` setting grants.
    Granted,
    /// Any other public host, under the profile's research rules.
    Web,
}

#[cfg(test)]
mod tests {
    use eawf_model::keys::TaskKey;
    use eawf_model::kind::{DeclaredKind, TaskKind, TaskOrigin};

    use super::Activity;

    #[test]
    fn task_kind_activity_research_is_research_and_every_other_kind_implements() {
        let expected = [
            (TaskKind::Feature, Activity::Implement),
            (TaskKind::Fix, Activity::Implement),
            (TaskKind::Research, Activity::Research),
            (TaskKind::Docs, Activity::Implement),
            (TaskKind::Chore, Activity::Implement),
        ];
        assert_eq!(expected.map(|(kind, _)| kind), TaskKind::ALL);
        for (kind, activity) in expected {
            assert_eq!(
                Activity::for_task(DeclaredKind::Kind(kind)),
                activity,
                "{kind:?}"
            );
        }
    }

    #[test]
    fn task_kind_activity_of_a_legacy_task_record_is_implement()
    -> Result<(), Box<dyn std::error::Error>> {
        let task: TaskKey = "EAWF-0001".parse()?;
        let legacy = DeclaredKind::resolve(&task, None, Some(TaskOrigin::Legacy))
            .map_err(|refusal| refusal.message)?;
        assert_eq!(Activity::for_task(legacy), Activity::Implement);
        Ok(())
    }

    #[test]
    fn task_kind_activity_of_a_task_record_with_no_kind_is_implement()
    -> Result<(), Box<dyn std::error::Error>> {
        let task: TaskKey = "EAWF-0001".parse()?;
        let unnamed =
            DeclaredKind::resolve(&task, None, None).map_err(|refusal| refusal.message)?;
        assert_eq!(Activity::for_task(unnamed), Activity::Implement);
        Ok(())
    }
}
