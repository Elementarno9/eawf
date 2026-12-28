//! Applying a folder's access control plan on Windows, and reading the
//! list a folder holds now.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSidToSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
    SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AddAccessAllowedAceEx, AddAccessDeniedAceEx,
    CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, GetAce, GetLengthSid,
    GetSecurityDescriptorControl, INHERITED_ACE, InitializeAcl, InitializeSecurityDescriptor,
    OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SetSecurityDescriptorControl,
    SetSecurityDescriptorDacl, UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
};

use crate::acl::{Dacl, Entry, FULL_CONTROL, INHERIT_BELOW, INHERITED, Kind, plan};
use crate::sid::{Local, current_user_sid, win32_error};

// The plan spells these as plain numbers so it builds on every platform;
// the build for Windows ties them to the Win32 values.
const _: () = assert!(FULL_CONTROL == FILE_ALL_ACCESS);
const _: () = assert!(INHERIT_BELOW as u32 == OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE);
const _: () = assert!(INHERITED as u32 == INHERITED_ACE);

/// The entry type of an access-allowed entry, fixed by the Win32 ABI.
const ALLOWED_TYPE: u8 = 0;
/// The entry type of an access-denied entry, fixed by the Win32 ABI.
const DENIED_TYPE: u8 = 1;

/// The one revision of a security descriptor, fixed by the Win32 ABI.
/// `windows-sys` declares it under a feature nothing else here needs.
const DESCRIPTOR_REVISION: u32 = 1;

/// The SID of `Everyone`.
const EVERYONE: &str = "S-1-1-0";

/// Reads the access list of the file or folder at `path`.
///
/// An object with no list at all, a null DACL, lets everyone in, so it
/// reads as the list it acts as: one full control entry for `Everyone`
/// (`S-1-1-0`).
///
/// # Errors
///
/// Returns the operating system error when the object's security cannot
/// be read, such as `NotFound` for a missing path, and `InvalidData` for
/// an entry that is neither access-allowed nor access-denied, such as a
/// conditional entry, which no eawf plan holds and this reader does not
/// decode.
#[allow(unsafe_code)]
pub fn read(path: &Path) -> io::Result<Dacl> {
    let name = wide(path);
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor = Local(ptr::null_mut());
    // SAFETY: `name` is NUL-terminated and outlives the call, which writes
    // a LocalAlloc'd descriptor and a list pointing into it into locals of
    // this frame; `descriptor` frees the allocation after the last use of
    // the list.
    let status = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut dacl,
            ptr::null_mut(),
            &raw mut descriptor.0,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(win32_error(status));
    }
    let mut control = 0_u16;
    let mut revision = 0_u32;
    // SAFETY: `descriptor` holds the valid descriptor the call above wrote;
    // the call writes two plain values into locals.
    if unsafe { GetSecurityDescriptorControl(descriptor.0, &raw mut control, &raw mut revision) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    let protected = control & SE_DACL_PROTECTED != 0;
    if dacl.is_null() {
        return Ok(Dacl {
            protected,
            entries: vec![Entry {
                kind: Kind::Allow,
                sid: EVERYONE.to_owned(),
                mask: FULL_CONTROL,
                flags: 0,
            }],
        });
    }
    // SAFETY: a non-null `dacl` points at a valid list inside `descriptor`.
    let count = unsafe { (*dacl).AceCount };
    let mut entries = Vec::with_capacity(count.into());
    for index in 0..u32::from(count) {
        let mut ace: *mut c_void = ptr::null_mut();
        // SAFETY: `index` is below the list's entry count; the call writes
        // a pointer to that entry, inside the list, into `ace`.
        if unsafe { GetAce(dacl, index, &raw mut ace) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: every entry starts with an ACE_HEADER, and entries are
        // aligned to 4 bytes inside the list.
        let header = unsafe { *ace.cast::<ACE_HEADER>() };
        let kind = match header.AceType {
            ALLOWED_TYPE => Kind::Allow,
            DENIED_TYPE => Kind::Deny,
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("access list entry of type {other} is neither allow nor deny"),
                ));
            }
        };
        let body = ace.cast::<ACCESS_ALLOWED_ACE>();
        // SAFETY: access-allowed and access-denied entries share the
        // ACCESS_ALLOWED_ACE layout; the mask lies inside the entry, and
        // the SID starts at `SidStart` and runs to the entry's end.
        let (mask, sid) = unsafe {
            (
                (*body).Mask,
                ace.cast::<u8>()
                    .add(offset_of!(ACCESS_ALLOWED_ACE, SidStart))
                    .cast::<c_void>(),
            )
        };
        entries.push(Entry {
            kind,
            sid: sid_string(sid)?,
            mask,
            flags: header.AceFlags,
        });
    }
    Ok(Dacl { protected, entries })
}

/// Replaces the access list of the file or folder at `path` with `dacl`,
/// protected from the parent's entries when `dacl` says so. Files and
/// folders below that take entries from `path` take the new inheritable
/// ones.
///
/// # Errors
///
/// Returns the operating system error of an entry SID that does not parse
/// (`ERROR_INVALID_SID`), of a list that cannot be built, and of a list
/// that cannot be set, such as `NotFound` for a missing path or
/// `PermissionDenied` when the user may not change the object's list.
#[allow(unsafe_code)]
pub fn apply(path: &Path, dacl: &Dacl) -> io::Result<()> {
    let mut buffer = list(dacl)?;
    let acl = buffer.as_mut_ptr().cast::<ACL>();
    let protection = if dacl.protected {
        PROTECTED_DACL_SECURITY_INFORMATION
    } else {
        UNPROTECTED_DACL_SECURITY_INFORMATION
    };
    let name = wide(path);
    // SAFETY: `name` is NUL-terminated and `acl` is a valid list, both
    // outliving the call; null owner, group and audit list pointers leave
    // those parts of the descriptor unchanged.
    let status = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | protection,
            ptr::null_mut(),
            ptr::null_mut(),
            acl,
            ptr::null(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(win32_error(status));
    }
    Ok(())
}

/// Lays `dacl` out as a Win32 access list, in cells of four bytes because
/// `InitializeAcl` wants that alignment.
///
/// # Errors
///
/// As [`apply`] for an entry SID that does not parse and a list that
/// cannot be built.
#[allow(unsafe_code)]
fn list(dacl: &Dacl) -> io::Result<Vec<u32>> {
    let sids = dacl
        .entries
        .iter()
        .map(|entry| binary_sid(&entry.sid))
        .collect::<io::Result<Vec<Local>>>()?;
    let mut size = size_of::<ACL>();
    for sid in &sids {
        // SAFETY: each SID is a valid one ConvertStringSidToSidW wrote.
        let len = unsafe { GetLengthSid(sid.0) };
        // The SID replaces the entry's `SidStart` placeholder.
        size += size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>() + len as usize;
    }
    let len = u32::try_from(size).map_err(io::Error::other)?;
    let mut buffer = vec![0_u32; size.div_ceil(4)];
    let acl = buffer.as_mut_ptr().cast::<ACL>();
    // SAFETY: `buffer` holds at least `len` writable bytes aligned to 4.
    if unsafe { InitializeAcl(acl, len, ACL_REVISION) } == 0 {
        return Err(io::Error::last_os_error());
    }
    for (entry, sid) in dacl.entries.iter().zip(&sids) {
        let flags = u32::from(entry.flags);
        // SAFETY: `acl` is an initialized list sized for every entry, and
        // `sid` is a valid SID that outlives the call.
        let added = unsafe {
            match entry.kind {
                Kind::Allow => AddAccessAllowedAceEx(acl, ACL_REVISION, flags, entry.mask, sid.0),
                Kind::Deny => AddAccessDeniedAceEx(acl, ACL_REVISION, flags, entry.mask, sid.0),
            }
        };
        if added == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(buffer)
}

/// Creates the file `path`, which must not exist, a link included, with
/// the owner-only list of the user this process runs as, the plan of
/// [`crate::acl::plan`].
///
/// # Errors
///
/// Returns the operating system error when the user's SID cannot be read
/// or the file exists or cannot be created.
#[allow(unsafe_code)]
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    let mut list = list(&plan(&current_user_sid()?))?;
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let own: PSECURITY_DESCRIPTOR = (&raw mut descriptor).cast();
    // SAFETY: `own` points at a descriptor this frame owns, which the first
    // call fills in, and the list it then refers to outlives it.
    let described = unsafe {
        InitializeSecurityDescriptor(own, DESCRIPTOR_REVISION) != 0
            && SetSecurityDescriptorDacl(own, 1, list.as_mut_ptr().cast::<ACL>(), 0) != 0
            && SetSecurityDescriptorControl(own, SE_DACL_PROTECTED, SE_DACL_PROTECTED) != 0
    };
    if !described {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).map_err(io::Error::other)?,
        lpSecurityDescriptor: own,
        bInheritHandle: 0,
    };
    let name = wide(path);
    // SAFETY: `name` is NUL-terminated; it, the attributes and what they
    // refer to outlive the call, and no template file is given.
    let created = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            0,
            &raw const attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if created == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call returned this handle just now, so nothing else owns
    // it.
    Ok(File::from(unsafe { OwnedHandle::from_raw_handle(created) }))
}

/// Gives the folder at `path` the owner-only list of the user this process
/// runs as, the plan of [`crate::acl::plan`].
///
/// # Errors
///
/// Returns the operating system error when the user's SID cannot be read
/// or the list cannot be set, as [`apply`] does.
pub fn make_private(path: &Path) -> io::Result<()> {
    apply(path, &plan(&current_user_sid()?))
}

/// Returns `path` as a NUL-terminated UTF-16 string.
fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// Converts the string form of a SID to a LocalAlloc'd binary SID.
#[allow(unsafe_code)]
fn binary_sid(text: &str) -> io::Result<Local> {
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let mut sid: PSID = ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated and outlives the call, which writes
    // a LocalAlloc'd SID into `sid`.
    if unsafe { ConvertStringSidToSidW(wide.as_ptr(), &raw mut sid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Local(sid))
}

/// Converts a binary SID to its string form.
#[allow(unsafe_code)]
fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = ptr::null_mut();
    // SAFETY: `sid` points at a valid SID inside a list the caller holds;
    // the call writes a LocalAlloc'd, NUL-terminated string into `text`.
    if unsafe { ConvertSidToStringSidW(sid, &raw mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _free = Local(text.cast());
    let mut len = 0;
    // SAFETY: `text` is NUL-terminated, so every unit read up to and
    // including the NUL lies inside the allocation.
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: the `len` units before the NUL were just read.
    let units = unsafe { std::slice::from_raw_parts(text, len) };
    Ok(String::from_utf16_lossy(units))
}

#[cfg(test)]
mod acl_windows {
    use std::fs;
    use std::path::PathBuf;

    use windows_sys::Win32::Foundation::ERROR_INVALID_SID;

    use super::*;
    use crate::acl::{Finding, Folder, classify, fix_plan};

    /// A fresh folder under the temporary folder, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("eawf-acl-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn applied_plan_reads_back_as_the_plan() {
        let folder = Scratch::new("plan");
        let owner = current_user_sid().unwrap();
        apply(&folder.0, &plan(&owner)).unwrap();
        let read = read(&folder.0).unwrap();
        assert!(read.protected);
        assert_eq!(read.entries.len(), 2);
        assert!(classify(&read, &owner, Folder::Private).is_empty());
    }

    #[test]
    fn everyone_entry_is_found_and_the_fix_removes_it() {
        let folder = Scratch::new("everyone");
        let owner = current_user_sid().unwrap();
        let everyone = Entry {
            kind: Kind::Allow,
            sid: EVERYONE.to_owned(),
            mask: FULL_CONTROL,
            flags: INHERIT_BELOW,
        };
        let mut wide_list = plan(&owner);
        wide_list.entries.push(everyone.clone());
        apply(&folder.0, &wide_list).unwrap();
        let before = read(&folder.0).unwrap();
        assert!(classify(&before, &owner, Folder::Private).contains(&Finding::Extra(everyone)));
        apply(&folder.0, &fix_plan(&before, &owner, Folder::Private)).unwrap();
        let after = read(&folder.0).unwrap();
        assert!(classify(&after, &owner, Folder::Private).is_empty());
    }

    #[test]
    fn a_child_folder_inherits_the_plan_and_passes_as_a_folder_below() {
        let folder = Scratch::new("child");
        let owner = current_user_sid().unwrap();
        apply(&folder.0, &plan(&owner)).unwrap();
        let child = folder.0.join("child");
        fs::create_dir(&child).unwrap();
        let read = read(&child).unwrap();
        assert!(classify(&read, &owner, Folder::Below).is_empty());
        assert_eq!(
            classify(&read, &owner, Folder::Private),
            [Finding::NotProtected]
        );
    }

    #[test]
    fn the_fix_of_a_child_folder_with_an_everyone_entry_inherits_again() {
        let folder = Scratch::new("child-everyone");
        let owner = current_user_sid().unwrap();
        apply(&folder.0, &plan(&owner)).unwrap();
        let child = folder.0.join("child");
        fs::create_dir(&child).unwrap();
        let everyone = Entry {
            kind: Kind::Allow,
            sid: EVERYONE.to_owned(),
            mask: FULL_CONTROL,
            flags: 0,
        };
        let widened = Dacl {
            protected: false,
            entries: vec![everyone.clone()],
        };
        apply(&child, &widened).unwrap();
        let before = read(&child).unwrap();
        assert_eq!(
            classify(&before, &owner, Folder::Below),
            [Finding::Extra(everyone)]
        );
        apply(&child, &fix_plan(&before, &owner, Folder::Below)).unwrap();
        assert!(classify(&read(&child).unwrap(), &owner, Folder::Below).is_empty());
    }

    #[test]
    fn make_private_gives_a_folder_the_owner_only_plan() {
        let folder = Scratch::new("private");
        make_private(&folder.0).unwrap();
        let owner = current_user_sid().unwrap();
        assert!(classify(&read(&folder.0).unwrap(), &owner, Folder::Private).is_empty());
    }

    #[test]
    fn make_private_of_a_missing_folder_is_not_found() {
        let folder = Scratch::new("private-missing");
        let error = make_private(&folder.0.join("absent")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn read_of_a_missing_folder_is_not_found() {
        let folder = Scratch::new("missing");
        let error = read(&folder.0.join("absent")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn apply_refuses_an_entry_sid_that_does_not_parse() {
        let folder = Scratch::new("bad-sid");
        let mut list = plan(&current_user_sid().unwrap());
        list.entries[0].sid = "not-a-sid".to_owned();
        let error = apply(&folder.0, &list).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(ERROR_INVALID_SID as i32));
    }
}
