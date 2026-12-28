//! Answering a worker's guard request with allow, deny or review from the
//! closed rule table the hook's guard judges by.

use eawf_hook::rules::{RuleId, Subject, Tier};
use eawf_jail::policy::Profile;
use eawf_jail::refusal::{UNRECORDED_REASON, UNRECORDED_REMEDY};
use eawf_model::worker::{Denied, GuardJudge, Judgement, Refusal, RefusalTier};

/// The remedy of a call the hub refuses with no remedy of the table: a
/// call it cannot judge and a guard row, whose guard words the remedy of
/// each call shape.
const DO_WITHOUT: &str = "do the work without this call, then list it in your report";

/// What the hub answers one `guard.judge` request with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The rule answered at once: the call runs or is refused.
    Ruled(Judgement),
    /// The rule sent the call to review at `tier`; the worker waits for a
    /// second answer under the same id.
    Review {
        /// The rule that sent the call to review.
        rule: RuleId,
        /// The tier that decides: the reviewer, or the operator where the
        /// profile lets no reviewer grant the call.
        tier: Tier,
    },
}

impl Answer {
    /// Returns the judgement the worker receives first.
    #[must_use]
    pub fn judgement(&self) -> Judgement {
        match self {
            Self::Ruled(judgement) => judgement.clone(),
            Self::Review { rule, .. } => Judgement::Review {
                rule_id: rule.row().id.to_owned(),
            },
        }
    }
}

/// Answers the `guard.judge` request `request` of a worker Run under the
/// effective `jail.profile` `profile`.
///
/// The request's `class` names the row of the table that decides it. A
/// row the table applies to worker Runs answers as the profile sets it; a
/// class that names no row, or a row only for host sessions or gates, is
/// refused under `guard.unjudged`, since a call the hub cannot judge never
/// runs.
#[must_use]
pub fn answer(request: &GuardJudge, profile: Profile) -> Answer {
    let rule = RuleId::parse(&request.class)
        .filter(|rule| rule.row().applies_to.contains(&Subject::WorkerRun));
    let Some(rule) = rule else {
        return deny(
            RuleId::GuardUnjudged,
            format!(
                "the hub cannot judge {} calls of class {}",
                request.tool, request.class
            ),
            DO_WITHOUT,
        );
    };
    let row = rule.row();
    let reason = format!(
        "{} calls of class {} are closed to worker Runs",
        request.tool, request.class
    );
    match (rule, profile) {
        (RuleId::DepsAdd, Profile::Strict) => review(rule, Tier::Reviewer),
        (RuleId::FsConfigWrite, Profile::Trusting) => allow(rule),
        (RuleId::FsConfigWrite | RuleId::FsReadPath, Profile::Strict) => {
            review(rule, Tier::Operator)
        }
        (RuleId::GuardHookBypass, _) => deny(rule, reason, DO_WITHOUT),
        _ => match (row.tier, row.remedy) {
            (Tier::Rule, None) => allow(rule),
            (Tier::Rule, Some(remedy)) => deny(rule, reason, remedy),
            (tier @ (Tier::Reviewer | Tier::Operator), _) => review(rule, tier),
        },
    }
}

/// Returns the wire tier of `tier`.
#[must_use]
pub const fn wire_tier(tier: Tier) -> RefusalTier {
    match tier {
        Tier::Rule => RefusalTier::Rule,
        Tier::Reviewer => RefusalTier::Reviewer,
        Tier::Operator => RefusalTier::Operator,
    }
}

/// Returns the wire form of the typed refusal `refusal` of the jail.
#[must_use]
pub fn wire_refusal(refusal: &eawf_jail::refusal::Refusal) -> Refusal {
    Refusal {
        denied: Denied,
        rule_id: refusal.rule_id.row().id.to_owned(),
        tier: wire_tier(refusal.tier),
        reason: refusal.reason.clone(),
        remedy: refusal.remedy.clone(),
    }
}

/// Returns the refusal a request gets in the place of its allow under the
/// rule `rule_id` when that allow could not be recorded. The hub itself
/// refuses it, so it is at the rule tier whoever allowed the request.
#[must_use]
pub fn unrecorded(rule_id: &str) -> Refusal {
    Refusal {
        denied: Denied,
        rule_id: rule_id.to_owned(),
        tier: RefusalTier::Rule,
        reason: UNRECORDED_REASON.to_owned(),
        remedy: UNRECORDED_REMEDY.to_owned(),
    }
}

fn allow(rule: RuleId) -> Answer {
    Answer::Ruled(Judgement::Allow {
        rule_id: rule.row().id.to_owned(),
    })
}

const fn review(rule: RuleId, tier: Tier) -> Answer {
    Answer::Review { rule, tier }
}

fn deny(rule: RuleId, reason: String, remedy: &str) -> Answer {
    Answer::Ruled(Judgement::Deny {
        refusal: Refusal {
            denied: Denied,
            rule_id: rule.row().id.to_owned(),
            tier: RefusalTier::Rule,
            reason,
            remedy: remedy.to_owned(),
        },
    })
}

#[cfg(test)]
mod tests {
    use eawf_hook::rules::{RuleId, Subject, Tier};
    use eawf_jail::policy::Profile;
    use eawf_model::worker::{Denied, GuardJudge, Judgement, Refusal, RefusalTier};

    use super::{Answer, answer};

    const PROFILES: [Profile; 3] = [Profile::Strict, Profile::Standard, Profile::Trusting];

    fn request(class: &str) -> GuardJudge {
        GuardJudge {
            id: 7,
            run: "RUN-00000001".parse().unwrap(),
            tool: "Bash".to_owned(),
            class: class.to_owned(),
            target_class: "git_local".to_owned(),
            input_digest: format!("sha256:{}", "0".repeat(64)).try_into().unwrap(),
        }
    }

    fn rule_of(answer: &Answer) -> String {
        match answer.judgement() {
            Judgement::Allow { rule_id } | Judgement::Review { rule_id } => rule_id,
            Judgement::Deny { refusal } => refusal.rule_id,
        }
    }

    #[test]
    fn answer_refuses_a_git_write_with_the_typed_refusal_of_its_row() {
        assert_eq!(
            answer(&request("git.write"), Profile::Standard),
            Answer::Ruled(Judgement::Deny {
                refusal: Refusal {
                    denied: Denied,
                    rule_id: "git.write".to_owned(),
                    tier: RefusalTier::Rule,
                    reason: "Bash calls of class git.write are closed to worker Runs".to_owned(),
                    remedy: "the hub records your changes; list them in your report".to_owned(),
                },
            })
        );
    }

    #[test]
    fn answer_refuses_a_hook_bypass_of_a_worker_run_under_its_guard_row() {
        for profile in PROFILES {
            let judged = answer(&request("guard.hook_bypass"), profile);
            assert!(
                matches!(
                    &judged,
                    Answer::Ruled(Judgement::Deny { refusal })
                        if refusal.rule_id == "guard.hook_bypass"
                            && refusal.tier == RefusalTier::Rule
                            && !refusal.remedy.is_empty()
                ),
                "{profile:?}: {judged:?}"
            );
        }
    }

    #[test]
    fn answer_refuses_an_unknown_class_and_a_host_only_row_under_guard_unjudged() {
        for class in [
            "",
            "egress.web",
            "tool.unlisted",
            "GIT.WRITE",
            "guard:hook_bypass",
            "guard.protected_push",
            "guard.unjudged",
        ] {
            let judged = answer(&request(class), Profile::Standard);
            assert!(
                matches!(
                    &judged,
                    Answer::Ruled(Judgement::Deny { refusal })
                        if refusal.rule_id == "guard.unjudged" && refusal.tier == RefusalTier::Rule
                ),
                "{class:?}: {judged:?}"
            );
        }
    }

    #[test]
    fn answer_names_the_requested_row_for_every_row_of_worker_runs() {
        for rule in RuleId::ALL {
            let row = rule.row();
            if !row.applies_to.contains(&Subject::WorkerRun) {
                continue;
            }
            for profile in PROFILES {
                assert_eq!(
                    rule_of(&answer(&request(row.id), profile)),
                    row.id,
                    "{profile:?}"
                );
            }
        }
    }

    #[test]
    fn answer_follows_the_profile_for_the_rows_it_moves() {
        let table = [
            ("deps.add", Profile::Strict, Some(Tier::Reviewer)),
            ("deps.add", Profile::Standard, None),
            ("deps.add", Profile::Trusting, None),
            ("fs.config_write", Profile::Strict, Some(Tier::Operator)),
            ("fs.config_write", Profile::Standard, Some(Tier::Reviewer)),
            ("fs.config_write", Profile::Trusting, None),
            ("fs.read_path", Profile::Strict, Some(Tier::Operator)),
            ("fs.read_path", Profile::Standard, Some(Tier::Reviewer)),
            ("fs.read_path", Profile::Trusting, Some(Tier::Reviewer)),
            ("repeat.denied", Profile::Standard, Some(Tier::Reviewer)),
        ];
        for (class, profile, reviewed) in table {
            let judged = answer(&request(class), profile);
            match reviewed {
                Some(tier) => assert!(
                    matches!(judged, Answer::Review { tier: found, .. } if found == tier),
                    "{class} under {profile:?}: {judged:?}"
                ),
                None => assert!(
                    matches!(judged, Answer::Ruled(Judgement::Allow { .. })),
                    "{class} under {profile:?}: {judged:?}"
                ),
            }
        }
    }

    #[test]
    fn answer_sends_review_first_for_a_reviewed_row() {
        assert_eq!(
            answer(&request("repeat.denied"), Profile::Standard).judgement(),
            Judgement::Review {
                rule_id: "repeat.denied".to_owned()
            }
        );
    }

    #[test]
    fn answer_allows_a_hub_read_tool() {
        assert_eq!(
            answer(&request("hub.read_tool"), Profile::Strict),
            Answer::Ruled(Judgement::Allow {
                rule_id: "hub.read_tool".to_owned()
            })
        );
    }
}
