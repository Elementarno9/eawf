//! The hub pipe's security descriptor and the owner check a client runs
//! before its first request. Both are string work, so they run on every
//! host; the pipe itself is proven by the hub's Windows transport tests.

use eawf_platform::pipe::{ForeignOwner, check_owner, security_descriptor};

const OWNER: &str = "S-1-5-21-1004336348-1177238915-682003330-1001";
const STRANGER: &str = "S-1-5-21-1004336348-1177238915-682003330-1002";
const NAME: &str = r"\\.\pipe\eawf-hub-S-1-5-21-1004336348-1177238915-682003330-1001";

/// The SDDL trustees and SID prefixes that would let another user or a
/// jailed worker in: Everyone, anonymous, authenticated users, the Users
/// and Guests groups, interactive users, `ALL APPLICATION PACKAGES`, `ALL
/// RESTRICTED APPLICATION PACKAGES` and any AppContainer SID.
const FORBIDDEN: [&str; 9] = [
    ";WD)",
    ";AN)",
    ";AU)",
    ";BU)",
    ";BG)",
    ";IU)",
    ";AC)",
    "S-1-15-",
    ";S-1-1-0)",
];

/// Splits an SDDL string into its owner and its DACL flags and entries.
fn parts(sddl: &str) -> (&str, &str, Vec<&str>) {
    let (owner, dacl) = sddl
        .strip_prefix("O:")
        .and_then(|rest| rest.split_once("D:"))
        .unwrap_or_default();
    let (flags, entries) = dacl.split_once('(').unwrap_or((dacl, ""));
    let entries = entries
        .split('(')
        .map(|entry| entry.trim_end_matches(')'))
        .collect();
    (owner, flags, entries)
}

#[test]
fn pipe_security_descriptor_grants_the_owner_only() {
    let sddl = security_descriptor(OWNER);
    let (owner, flags, entries) = parts(&sddl);
    assert_eq!(owner, OWNER, "the pipe's owner is the hub's user: {sddl}");
    assert_eq!(flags, "P", "the DACL is protected from inheritance: {sddl}");
    assert_eq!(entries, [format!("A;;GA;;;{OWNER}")], "{sddl}");
}

#[test]
fn pipe_security_descriptor_names_no_everyone_users_or_appcontainer_entry() {
    let sddl = security_descriptor(OWNER);
    for trustee in FORBIDDEN {
        assert!(!sddl.contains(trustee), "{sddl} names {trustee}");
    }
}

#[test]
fn pipe_security_descriptor_follows_the_owner_it_is_built_for() {
    let sddl = security_descriptor(STRANGER);
    let (owner, _, entries) = parts(&sddl);
    assert_eq!(owner, STRANGER);
    assert_eq!(entries, [format!("A;;GA;;;{STRANGER}")]);
}

#[test]
fn pipe_security_descriptor_client_accepts_a_pipe_its_user_owns() {
    assert_eq!(check_owner(NAME, OWNER, OWNER), Ok(()));
}

#[test]
fn pipe_security_descriptor_client_refuses_a_pipe_of_another_user() {
    let refusal = check_owner(NAME, STRANGER, OWNER);
    assert_eq!(
        refusal,
        Err(ForeignOwner {
            name: NAME.to_owned(),
            owner: STRANGER.to_owned(),
        })
    );
    let message = refusal.err().map(|error| error.to_string());
    assert_eq!(
        message.as_deref(),
        Some(
            format!("hub pipe {NAME} is owned by another user ({STRANGER}); not connecting")
                .as_str()
        )
    );
}

#[test]
fn pipe_security_descriptor_client_refuses_an_owner_sharing_its_sid_as_a_prefix() {
    let longer = format!("{OWNER}0");
    assert!(check_owner(NAME, &longer, OWNER).is_err());
    assert!(check_owner(NAME, OWNER, &longer).is_err());
    assert!(check_owner(NAME, "", OWNER).is_err());
}
