//! The access control plan of each folder eawf creates and the classifier
//! of a folder's current entries, plain code on every platform.
//!
//! On Windows each folder eawf creates for one user holds a protected
//! access list, so nothing is inherited from its parent, with exactly two
//! entries that every file and folder below inherits: full control for the
//! owning user and full control for `SYSTEM`, which services of the user
//! profile such as backup and search run as. The jail grants a live Run's
//! AppContainer entries of its own on that Run's folder.

use std::fmt;

/// The SID of the local `SYSTEM` account.
pub const SYSTEM: &str = "S-1-5-18";

/// The SID prefix of an AppContainer, the identity a jailed Run runs as.
const APP_CONTAINER: &str = "S-1-15-2-";

/// Every access right to a file or folder, the Win32 `FILE_ALL_ACCESS`.
pub const FULL_CONTROL: u32 = 0x001F_01FF;

/// The entry flags by which every file (object inherit, `0x01`) and every
/// folder (container inherit, `0x02`) below a folder inherits an entry.
pub const INHERIT_BELOW: u8 = 0x01 | 0x02;

/// The entry flag the system sets on an entry a folder took from its
/// parent rather than holds itself, the Win32 `INHERITED_ACE`.
pub const INHERITED: u8 = 0x10;

/// Whether an entry grants or refuses its rights.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An access-allowed entry.
    Allow,
    /// An access-denied entry.
    Deny,
}

/// One entry of an access list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Whether the entry grants or refuses `mask`.
    pub kind: Kind,
    /// The SID the entry names, in its string form `S-1-...`.
    pub sid: String,
    /// The access rights the entry grants or refuses.
    pub mask: u32,
    /// The entry's inheritance flags, such as [`INHERIT_BELOW`] and
    /// [`INHERITED`].
    pub flags: u8,
}

impl Entry {
    /// Returns whether `self` grants what `planned` grants, whether the
    /// folder holds the entry itself or took it from its parent.
    fn matches(&self, planned: &Self) -> bool {
        self.kind == planned.kind
            && self.sid == planned.sid
            && self.mask == planned.mask
            && self.flags & !INHERITED == planned.flags
    }

    fn app_container(&self) -> bool {
        self.sid.starts_with(APP_CONTAINER)
    }
}

/// A folder's access list (its DACL) and whether it is protected from
/// inheriting its parent's entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dacl {
    /// Whether the list takes no entry from the parent folder.
    pub protected: bool,
    /// The entries in list order.
    pub entries: Vec<Entry>,
}

/// What a folder holds, which decides the entries its list may carry
/// beyond the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Folder {
    /// A folder that holds one user's data, such as a root eawf creates:
    /// the plan's two entries only, protected from the parent's.
    Private,
    /// A folder below a [`Folder::Private`] one, which may take the plan
    /// from its parent rather than hold it: the plan's two entries only,
    /// protected or not.
    Below,
    /// The folder of a Run that is not terminal, on which the jail adds
    /// and removes the AppContainer entries of the Run.
    LiveRun,
}

/// One way a folder's list differs from its plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// The list takes entries from the parent folder.
    NotProtected,
    /// The list holds an entry the plan does not, such as one for
    /// `Everyone`.
    Extra(Entry),
    /// The list lacks an entry of the plan.
    Missing(Entry),
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotProtected => f.write_str("inherits entries from its parent folder"),
            Self::Extra(entry) => {
                let kind = match entry.kind {
                    Kind::Allow => "allow",
                    Kind::Deny => "deny",
                };
                write!(
                    f,
                    "holds an extra {kind} entry for {} with rights {:#x}",
                    entry.sid, entry.mask
                )
            }
            Self::Missing(entry) => write!(f, "lacks the full control entry for {}", entry.sid),
        }
    }
}

/// Returns the access list of a folder eawf creates for the user `owner`:
/// protected, with full control for `owner` and for [`SYSTEM`], each
/// inherited by every file and folder below.
///
/// `owner` is the user's SID in its string form.
#[must_use]
pub fn plan(owner: &str) -> Dacl {
    let full = |sid: &str| Entry {
        kind: Kind::Allow,
        sid: sid.to_owned(),
        mask: FULL_CONTROL,
        flags: INHERIT_BELOW,
    };
    Dacl {
        protected: true,
        entries: vec![full(owner), full(SYSTEM)],
    }
}

/// Compares the list `current` of a `folder` with the plan of `owner` and
/// returns each difference: a list that is not protected, except on a
/// [`Folder::Below`], each entry the plan does not hold, and each planned
/// entry it lacks. An empty result means the list is the plan.
///
/// An entry the folder took from its parent counts as the planned entry it
/// copies. On a [`Folder::LiveRun`] the AppContainer entries, whose SID
/// starts with `S-1-15-2-`, are the jail's and are not findings.
#[must_use]
pub fn classify(current: &Dacl, owner: &str, folder: Folder) -> Vec<Finding> {
    let mut findings = Vec::new();
    if !current.protected && folder != Folder::Below {
        findings.push(Finding::NotProtected);
    }
    let mut unmatched = plan(owner).entries;
    for entry in &current.entries {
        if let Some(at) = unmatched.iter().position(|planned| entry.matches(planned)) {
            unmatched.remove(at);
        } else if !(folder == Folder::LiveRun && entry.app_container()) {
            findings.push(Finding::Extra(entry.clone()));
        }
    }
    findings.extend(unmatched.into_iter().map(Finding::Missing));
    findings
}

/// Returns the list that repairs `current` on a `folder`: the plan of
/// `owner`, and on a [`Folder::LiveRun`] also the AppContainer entries of
/// `current`, so a repair leaves the live Run its grants. Kept entries
/// become the folder's own, and deny entries come first, the order the
/// system evaluates. A [`Folder::Below`] is repaired to an empty list
/// that is not protected, so it takes the plan from its repaired parent.
#[must_use]
pub fn fix_plan(current: &Dacl, owner: &str, folder: Folder) -> Dacl {
    let kept: Vec<Entry> = match folder {
        Folder::Below => {
            return Dacl {
                protected: false,
                entries: Vec::new(),
            };
        }
        Folder::Private => Vec::new(),
        Folder::LiveRun => current
            .entries
            .iter()
            .filter(|entry| entry.app_container())
            .map(|entry| Entry {
                flags: entry.flags & !INHERITED,
                ..entry.clone()
            })
            .collect(),
    };
    let (denied, allowed): (Vec<Entry>, Vec<Entry>) =
        kept.into_iter().partition(|entry| entry.kind == Kind::Deny);
    let mut fixed = plan(owner);
    fixed.entries.splice(0..0, denied);
    fixed.entries.extend(allowed);
    fixed
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "S-1-5-21-1000-2000-3000-1001";
    const EVERYONE: &str = "S-1-1-0";
    const CONTAINER: &str = "S-1-15-2-1-2-3-4-5-6-7";

    fn entry(kind: Kind, sid: &str, mask: u32, flags: u8) -> Entry {
        Entry {
            kind,
            sid: sid.to_owned(),
            mask,
            flags,
        }
    }

    fn with(entries: Vec<Entry>, protected: bool) -> Dacl {
        let mut dacl = plan(OWNER);
        dacl.protected = protected;
        dacl.entries.extend(entries);
        dacl
    }

    #[test]
    fn plan_is_protected_with_owner_and_system_full_control_inherited_below() {
        let dacl = plan(OWNER);
        assert!(dacl.protected);
        assert_eq!(
            dacl.entries,
            [
                entry(Kind::Allow, OWNER, FULL_CONTROL, INHERIT_BELOW),
                entry(Kind::Allow, SYSTEM, FULL_CONTROL, INHERIT_BELOW),
            ]
        );
    }

    #[test]
    fn classify_finds_nothing_in_the_plan_on_either_folder() {
        assert!(classify(&plan(OWNER), OWNER, Folder::Private).is_empty());
        assert!(classify(&plan(OWNER), OWNER, Folder::LiveRun).is_empty());
    }

    #[test]
    fn classify_takes_inherited_copies_of_the_planned_entries_as_planned() {
        let mut dacl = plan(OWNER);
        for planned in &mut dacl.entries {
            planned.flags |= INHERITED;
        }
        assert!(classify(&dacl, OWNER, Folder::Private).is_empty());
    }

    #[test]
    fn classify_warns_on_an_everyone_entry() {
        let everyone = entry(Kind::Allow, EVERYONE, 0x0012_00A9, INHERIT_BELOW);
        assert_eq!(
            classify(&with(vec![everyone.clone()], true), OWNER, Folder::Private),
            [Finding::Extra(everyone)]
        );
    }

    #[test]
    fn classify_warns_on_a_list_that_is_not_protected() {
        assert_eq!(
            classify(&with(vec![], false), OWNER, Folder::Private),
            [Finding::NotProtected]
        );
    }

    #[test]
    fn classify_ignores_app_container_entries_on_a_live_run_folder() {
        let grants = [
            entry(Kind::Allow, CONTAINER, FULL_CONTROL, INHERIT_BELOW),
            entry(Kind::Deny, CONTAINER, 0x0001_0000, 0),
        ];
        assert!(classify(&with(grants.to_vec(), true), OWNER, Folder::LiveRun).is_empty());
    }

    #[test]
    fn classify_warns_on_app_container_entries_on_a_private_folder() {
        let grant = entry(Kind::Allow, CONTAINER, FULL_CONTROL, INHERIT_BELOW);
        assert_eq!(
            classify(&with(vec![grant.clone()], true), OWNER, Folder::Private),
            [Finding::Extra(grant)]
        );
    }

    #[test]
    fn classify_still_warns_on_everyone_on_a_live_run_folder() {
        let everyone = entry(Kind::Allow, EVERYONE, FULL_CONTROL, INHERIT_BELOW);
        assert_eq!(
            classify(&with(vec![everyone.clone()], true), OWNER, Folder::LiveRun),
            [Finding::Extra(everyone)]
        );
    }

    #[test]
    fn classify_names_each_planned_entry_an_empty_list_lacks() {
        let empty = Dacl {
            protected: true,
            entries: Vec::new(),
        };
        let [owner, system] = plan(OWNER).entries.try_into().unwrap();
        assert_eq!(
            classify(&empty, OWNER, Folder::Private),
            [Finding::Missing(owner), Finding::Missing(system)]
        );
    }

    #[test]
    fn classify_warns_on_a_second_copy_of_a_planned_entry() {
        let copy = plan(OWNER).entries[0].clone();
        assert_eq!(
            classify(&with(vec![copy.clone()], true), OWNER, Folder::Private),
            [Finding::Extra(copy)]
        );
    }

    #[test]
    fn classify_takes_a_narrower_owner_entry_as_extra_and_the_planned_one_as_missing() {
        let narrow = entry(Kind::Allow, OWNER, FULL_CONTROL - 1, INHERIT_BELOW);
        let [owner, system] = plan(OWNER).entries.try_into().unwrap();
        let dacl = Dacl {
            protected: true,
            entries: vec![narrow.clone(), system],
        };
        assert_eq!(
            classify(&dacl, OWNER, Folder::Private),
            [Finding::Extra(narrow), Finding::Missing(owner)]
        );
    }

    #[test]
    fn classify_takes_an_owner_entry_not_inherited_below_as_extra() {
        let here_only = entry(Kind::Allow, OWNER, FULL_CONTROL, 0);
        let [owner, system] = plan(OWNER).entries.try_into().unwrap();
        let dacl = Dacl {
            protected: true,
            entries: vec![here_only.clone(), system],
        };
        assert_eq!(
            classify(&dacl, OWNER, Folder::Private),
            [Finding::Extra(here_only), Finding::Missing(owner)]
        );
    }

    #[test]
    fn classify_warns_on_a_deny_entry_for_the_owner() {
        let deny = entry(Kind::Deny, OWNER, FULL_CONTROL, INHERIT_BELOW);
        assert_eq!(
            classify(&with(vec![deny.clone()], true), OWNER, Folder::Private),
            [Finding::Extra(deny)]
        );
    }

    #[test]
    fn fix_plan_yields_the_two_entry_list() {
        let everyone = entry(
            Kind::Allow,
            EVERYONE,
            FULL_CONTROL,
            INHERIT_BELOW | INHERITED,
        );
        let users = entry(Kind::Allow, "S-1-5-32-545", 0x0012_00A9, INHERITED);
        let wide = with(vec![everyone, users], false);
        let fixed = fix_plan(&wide, OWNER, Folder::Private);
        assert_eq!(fixed, plan(OWNER));
        assert!(classify(&fixed, OWNER, Folder::Private).is_empty());
    }

    #[test]
    fn fix_plan_of_an_empty_list_is_the_plan() {
        let empty = Dacl {
            protected: false,
            entries: Vec::new(),
        };
        assert_eq!(fix_plan(&empty, OWNER, Folder::LiveRun), plan(OWNER));
    }

    #[test]
    fn fix_plan_drops_app_container_entries_on_a_private_folder() {
        let grant = entry(Kind::Allow, CONTAINER, FULL_CONTROL, INHERIT_BELOW);
        assert_eq!(
            fix_plan(&with(vec![grant], true), OWNER, Folder::Private),
            plan(OWNER)
        );
    }

    #[test]
    fn fix_plan_keeps_a_live_runs_grants_as_its_own_with_denies_first() {
        let allow = entry(
            Kind::Allow,
            CONTAINER,
            FULL_CONTROL,
            INHERIT_BELOW | INHERITED,
        );
        let deny = entry(Kind::Deny, CONTAINER, 0x0001_0000, 0);
        let everyone = entry(Kind::Allow, EVERYONE, FULL_CONTROL, 0);
        let current = with(vec![allow, everyone, deny.clone()], false);
        let fixed = fix_plan(&current, OWNER, Folder::LiveRun);
        let mut expected = plan(OWNER);
        expected.entries.insert(0, deny);
        expected
            .entries
            .push(entry(Kind::Allow, CONTAINER, FULL_CONTROL, INHERIT_BELOW));
        assert_eq!(fixed, expected);
        assert!(classify(&fixed, OWNER, Folder::LiveRun).is_empty());
    }

    /// A folder below a protected root, as the system creates it: no
    /// entry of its own and the root's two entries inherited.
    fn inherited_child() -> Dacl {
        let mut dacl = plan(OWNER);
        dacl.protected = false;
        for planned in &mut dacl.entries {
            planned.flags |= INHERITED;
        }
        dacl
    }

    #[test]
    fn classify_passes_a_folder_below_that_inherits_the_plan() {
        assert!(classify(&inherited_child(), OWNER, Folder::Below).is_empty());
    }

    #[test]
    fn classify_passes_a_folder_below_that_holds_the_plan() {
        assert!(classify(&plan(OWNER), OWNER, Folder::Below).is_empty());
    }

    #[test]
    fn classify_warns_on_a_root_that_inherits_the_plan() {
        assert_eq!(
            classify(&inherited_child(), OWNER, Folder::Private),
            [Finding::NotProtected]
        );
    }

    #[test]
    fn classify_warns_on_an_extra_entry_of_a_folder_below() {
        let everyone = entry(Kind::Allow, EVERYONE, FULL_CONTROL, 0);
        let mut child = inherited_child();
        child.entries.push(everyone.clone());
        assert_eq!(
            classify(&child, OWNER, Folder::Below),
            [Finding::Extra(everyone)]
        );
    }

    #[test]
    fn classify_names_the_planned_entries_a_folder_below_lacks() {
        let empty = Dacl {
            protected: false,
            entries: Vec::new(),
        };
        let [owner, system] = plan(OWNER).entries.try_into().unwrap();
        assert_eq!(
            classify(&empty, OWNER, Folder::Below),
            [Finding::Missing(owner), Finding::Missing(system)]
        );
    }

    #[test]
    fn fix_plan_lets_a_folder_below_inherit_from_its_root() {
        let mut child = inherited_child();
        child
            .entries
            .push(entry(Kind::Allow, EVERYONE, FULL_CONTROL, 0));
        let fixed = fix_plan(&child, OWNER, Folder::Below);
        assert_eq!(
            fixed,
            Dacl {
                protected: false,
                entries: Vec::new(),
            }
        );
    }

    #[test]
    fn finding_names_the_entry_it_reports() {
        let everyone = entry(Kind::Allow, EVERYONE, FULL_CONTROL, INHERIT_BELOW);
        assert_eq!(
            Finding::Extra(everyone).to_string(),
            "holds an extra allow entry for S-1-1-0 with rights 0x1f01ff"
        );
        assert_eq!(
            Finding::Missing(plan(OWNER).entries[1].clone()).to_string(),
            "lacks the full control entry for S-1-5-18"
        );
    }
}
