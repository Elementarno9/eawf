//! The typed refusal of a request to cross the jail boundary, naming its
//! row of the closed tier 1 rule table.

use eawf_hook::rules::{RuleId, Tier};
use serde::de::{Error as _, Unexpected};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A hub-side refusal, `{denied: true, rule_id, tier, reason, remedy}` on
/// the wire. Parsing fails on any other field, on `denied` other than
/// `true`, on a rule id outside the table and on a tier outside 1 to 3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refusal {
    denied: Denied,
    /// The row of the table that refused.
    #[serde(with = "rule_id")]
    pub rule_id: RuleId,
    /// The tier that decided.
    #[serde(with = "tier")]
    pub tier: Tier,
    /// One sentence naming the class and why it is closed.
    pub reason: String,
    /// One sentence naming the tool to call or the fact to act on.
    pub remedy: String,
}

/// The reason of the refusal that takes the place of an allow whose row
/// was not written.
pub const UNRECORDED_REASON: &str =
    "the decision that allows this could not be recorded, so it is refused";

/// The remedy of the refusal with [`UNRECORDED_REASON`].
pub const UNRECORDED_REMEDY: &str = "do the work without this call, then list it in your report";

/// Why no refusal can be built under a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RefusalError {
    /// The row names no remedy: it only allows, or it is a guard row,
    /// whose guard words the remedy of each call.
    #[error("rule {} names no remedy for a refusal", .rule.row().id)]
    NoRemedy {
        /// The row asked for.
        rule: RuleId,
    },
}

impl Refusal {
    /// Returns the refusal under `rule`, at the row's tier and with its
    /// remedy, for the one-sentence `reason`.
    ///
    /// # Errors
    ///
    /// Returns [`RefusalError::NoRemedy`] when the row names no remedy.
    pub fn new(rule: RuleId, reason: impl Into<String>) -> Result<Self, RefusalError> {
        let row = rule.row();
        let remedy = row.remedy.ok_or(RefusalError::NoRemedy { rule })?;
        Ok(Self {
            denied: Denied,
            rule_id: rule,
            tier: row.tier,
            reason: reason.into(),
            remedy: remedy.to_owned(),
        })
    }
}

/// The `denied` field, which is `true` in every refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Denied;

impl Serialize for Denied {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(true)
    }
}

impl<'de> Deserialize<'de> for Denied {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if bool::deserialize(deserializer)? {
            Ok(Self)
        } else {
            Err(D::Error::invalid_value(Unexpected::Bool(false), &"true"))
        }
    }
}

/// A rule id as its table spelling.
mod rule_id {
    use eawf_hook::rules::RuleId;
    use serde::de::{Error as _, Unexpected};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(rule: &RuleId, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(rule.row().id)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<RuleId, D::Error> {
        let id = String::deserialize(deserializer)?;
        RuleId::parse(&id).ok_or_else(|| {
            D::Error::invalid_value(Unexpected::Str(&id), &"a rule id of the tier 1 table")
        })
    }
}

/// A tier as its number.
mod tier {
    use eawf_hook::rules::Tier;
    use serde::de::{Error as _, Unexpected};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(tier: &Tier, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(tier.number())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Tier, D::Error> {
        let number = u8::deserialize(deserializer)?;
        Tier::from_number(number).ok_or_else(|| {
            D::Error::invalid_value(Unexpected::Unsigned(number.into()), &"1, 2 or 3")
        })
    }
}

#[cfg(test)]
mod rule_table_closed {
    use eawf_hook::rules::{RuleId, Subject, Tier};
    use serde_json::json;

    use super::{Refusal, RefusalError};

    /// The guard patterns of the hook, as the `guard:<pattern>` references
    /// of the built-in rule records spell them.
    const GUARD_REFERENCES: [&str; 9] = [
        "guard:canonical_store_edit",
        "guard:out_of_root_worktree",
        "guard:foreign_worktree_mutation",
        "guard:drifted_commit",
        "guard:hook_bypass",
        "guard:protected_push",
        "guard:helper_limit",
        "guard:eawf_config_edit",
        "guard:unjudged",
    ];

    /// The rule families of the table: one per boundary, plus the guard.
    const FAMILIES: [&str; 8] = [
        "egress", "fs", "git", "proc", "deps", "hub", "repeat", "guard",
    ];

    #[test]
    fn lists_every_id_once_under_a_known_family() {
        let mut ids: Vec<&str> = RuleId::ALL.iter().map(|rule| rule.row().id).collect();
        assert_eq!(ids.len(), 28);
        for id in &ids {
            let family = id.split_once('.').map(|(family, _)| family);
            assert!(
                family.is_some_and(|family| FAMILIES.contains(&family)),
                "{id}"
            );
        }
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), RuleId::ALL.len());
    }

    #[test]
    fn holds_unjudged_among_the_guard_rows_of_host_sessions() {
        let guards: Vec<RuleId> = RuleId::ALL
            .into_iter()
            .filter(|rule| rule.row().id.starts_with("guard."))
            .collect();
        assert_eq!(guards.len(), GUARD_REFERENCES.len());
        assert!(guards.contains(&RuleId::GuardUnjudged));
        assert_eq!(RuleId::GuardUnjudged.row().id, "guard.unjudged");
        for rule in guards {
            let row = rule.row();
            assert_eq!(row.tier, Tier::Rule, "{}", row.id);
            assert!(row.applies_to.contains(&Subject::HostSession), "{}", row.id);
            assert_eq!(row.remedy, None, "{}", row.id);
        }
    }

    #[test]
    fn resolves_every_guard_pattern_reference_to_a_row() {
        for reference in GUARD_REFERENCES {
            let id = reference.replacen("guard:", "guard.", 1);
            assert!(RuleId::parse(&id).is_some(), "{reference}");
        }
        assert_eq!(RuleId::parse("guard:protected_push"), None);
        assert_eq!(RuleId::parse(""), None);
        assert_eq!(RuleId::parse("guard."), None);
    }

    #[test]
    fn parses_an_id_back_to_its_row() {
        for rule in RuleId::ALL {
            assert_eq!(RuleId::parse(rule.row().id), Some(rule));
        }
    }

    #[test]
    fn builds_a_refusal_only_from_a_row_with_a_remedy() {
        for rule in RuleId::ALL {
            let row = rule.row();
            let built = Refusal::new(rule, "refused");
            if let Some(remedy) = row.remedy {
                let refusal = built.unwrap();
                assert_eq!(refusal.rule_id, rule);
                assert_eq!(refusal.tier, row.tier);
                assert_eq!(refusal.remedy, remedy);
            } else {
                assert!(
                    matches!(built, Err(RefusalError::NoRemedy { rule: refused }) if refused == rule),
                    "{}: {built:?}",
                    row.id
                );
            }
        }
    }

    #[test]
    fn refuses_to_parse_an_id_outside_the_table() {
        let mut value = json!({
            "denied": true,
            "rule_id": "egress.default_deny",
            "tier": 1,
            "reason": "the host is in no class open for this Run",
            "remedy": "use a host in an open class, or name the host and its purpose in your report",
        });
        assert!(serde_json::from_value::<Refusal>(value.clone()).is_ok());
        for id in [
            "egress.unknown",
            "guard:protected_push",
            "",
            "EGRESS.DEFAULT_DENY",
        ] {
            value["rule_id"] = json!(id);
            let parsed = serde_json::from_value::<Refusal>(value.clone());
            assert!(parsed.is_err_and(|error| error.is_data()), "{id}");
        }
    }

    #[test]
    fn parses_a_guard_refusal_the_hook_recorded() {
        let value = json!({
            "denied": true,
            "rule_id": "guard.protected_push",
            "tier": 1,
            "reason": "a force push is refused",
            "remedy": "only the hub pushes the integration and stable branches, as the effect \
                       of a sealed answer",
        });
        let refusal: Refusal = serde_json::from_value(value).unwrap();
        assert_eq!(refusal.rule_id, RuleId::GuardProtectedPush);
        assert_eq!(refusal.tier, Tier::Rule);
    }
}

#[cfg(test)]
mod typed_refusal_fields {
    use eawf_hook::rules::{RuleId, Tier};
    use serde_json::{Value, json};

    use super::Refusal;

    fn git_write() -> Refusal {
        Refusal::new(RuleId::GitWrite, "a git ref write is refused").unwrap()
    }

    #[test]
    fn serialise_as_exactly_denied_rule_id_tier_reason_and_remedy() {
        let value = serde_json::to_value(git_write()).unwrap();
        assert_eq!(
            value,
            json!({
                "denied": true,
                "rule_id": "git.write",
                "tier": 1,
                "reason": "a git ref write is refused",
                "remedy": "the hub records your changes; list them in your report",
            })
        );
    }

    #[test]
    fn serialise_each_tier_as_its_number() {
        let mut refusal = Refusal::new(RuleId::FsReadPath, "refused").unwrap();
        for (tier, number) in [(Tier::Rule, 1), (Tier::Reviewer, 2), (Tier::Operator, 3)] {
            refusal.tier = tier;
            assert_eq!(serde_json::to_value(&refusal).unwrap()["tier"], number);
        }
    }

    #[test]
    fn round_trip_through_json() {
        let refusal = git_write();
        let text = serde_json::to_string(&refusal).unwrap();
        assert_eq!(serde_json::from_str::<Refusal>(&text).unwrap(), refusal);
    }

    #[test]
    fn refuse_to_parse_an_extra_field() {
        let mut value = serde_json::to_value(git_write()).unwrap();
        value["hint"] = json!("retry");
        assert!(serde_json::from_value::<Refusal>(value).is_err_and(|error| error.is_data()));
    }

    #[test]
    fn refuse_to_parse_a_missing_field() {
        for field in ["denied", "rule_id", "tier", "reason", "remedy"] {
            let mut value = serde_json::to_value(git_write()).unwrap();
            value.as_object_mut().unwrap().remove(field);
            let parsed = serde_json::from_value::<Refusal>(value);
            assert!(parsed.is_err_and(|error| error.is_data()), "{field}");
        }
    }

    #[test]
    fn refuse_to_parse_denied_other_than_true() {
        for denied in [json!(false), json!("true"), json!(1), Value::Null] {
            let mut value = serde_json::to_value(git_write()).unwrap();
            value["denied"] = denied.clone();
            let parsed = serde_json::from_value::<Refusal>(value);
            assert!(parsed.is_err_and(|error| error.is_data()), "{denied}");
        }
    }

    #[test]
    fn refuse_to_parse_a_tier_outside_one_to_three() {
        for tier in [json!(0), json!(4), json!(-1), json!(1.5), json!("1")] {
            let mut value = serde_json::to_value(git_write()).unwrap();
            value["tier"] = tier.clone();
            let parsed = serde_json::from_value::<Refusal>(value);
            assert!(parsed.is_err_and(|error| error.is_data()), "{tier}");
        }
    }
}
