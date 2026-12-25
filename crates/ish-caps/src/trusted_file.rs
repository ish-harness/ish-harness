//! Whether a file that can start programs (the user's settings) can be changed by someone other
//! than its user. Where that cannot be told, the answer is that it can.

use std::fs::File;

/// Why `file` is not taken for a file only this user (and the system's administrator) can change.
pub fn others_can_change(file: &File) -> Result<Option<&'static str>, std::io::Error> {
    #[cfg(unix)]
    return unix::others_can_change(file);
    #[cfg(windows)]
    return windows::others_can_change(file);
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok(Some(
            "cannot be checked for who can write it on this system",
        ))
    }
}

#[cfg(unix)]
mod unix {
    use std::ffi::CStr;
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    const OTHER_USER: &str = "belongs to another user";
    const EVERYONE: &str = "can be written by every user of this machine";
    const GROUP: &str = "can be written by others through its group (run `chmod g-w` on it)";
    const ACL: &str = "can be written by others through its access control list";

    /// Who a user is, and who else is in one group.
    #[derive(Debug, Default)]
    pub(super) struct Group {
        pub user: String,
        pub primary: u32,
        /// Every entry of the group database with the group's id: its name and members.
        pub entries: Vec<(String, Vec<String>)>,
        /// The users whose primary group it is.
        pub primary_of: Vec<String>,
    }

    /// Whether `gid` is the user's private group: the one named after the user, the user's primary
    /// group, with nobody else in it. Only such a group may write. A group of another name is
    /// refused even when it seems empty: a directory service need not list who is in it.
    pub(super) fn private(gid: u32, group: &Group) -> bool {
        let only_the_user = |name: &String| *name == group.user;
        gid == group.primary
            && !group.entries.is_empty()
            && group
                .entries
                .iter()
                .all(|(name, members)| *name == group.user && members.iter().all(only_the_user))
            && group.primary_of.iter().all(only_the_user)
    }

    /// Why a file of `owner` with `mode` is not one only the user `own` can change.
    /// `private_group` is asked only for a file its group can write.
    pub(super) fn verdict(
        owner: u32,
        mode: u32,
        own: u32,
        private_group: impl FnOnce() -> bool,
    ) -> Option<&'static str> {
        if owner != own && owner != 0 {
            return Some(OTHER_USER);
        }
        if mode & 0o002 != 0 {
            return Some(EVERYONE);
        }
        (mode & 0o020 != 0 && !private_group()).then_some(GROUP)
    }

    pub(super) fn others_can_change(file: &File) -> std::io::Result<Option<&'static str>> {
        let metadata = file.metadata()?;
        // SAFETY: no preconditions; it cannot fail.
        let own = unsafe { libc::geteuid() };
        let gid = metadata.gid();
        let why = verdict(metadata.uid(), metadata.mode(), own, || {
            look_up(own, gid).is_some_and(|group| private(gid, &group))
        });
        if why.is_some() {
            return Ok(why);
        }
        acl(file.as_raw_fd(), metadata.mode(), own)
    }

    /// A POSIX access list that lets a named user or group write shows as the group's write bit
    /// (the list's mask): the private group then says nothing about who can.
    #[cfg(target_os = "linux")]
    fn acl(fd: i32, mode: u32, _own: u32) -> std::io::Result<Option<&'static str>> {
        if mode & 0o020 == 0 {
            return Ok(None);
        }
        // SAFETY: a NUL-terminated name; a size of 0 asks for the length only.
        let length = unsafe {
            libc::fgetxattr(
                fd,
                c"system.posix_acl_access".as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        if length >= 0 {
            return Ok(Some(ACL));
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENODATA | libc::ENOTSUP) => Ok(None),
            _ => Err(error),
        }
    }

    /// The access list of macOS grants beside the mode bits.
    #[cfg(target_os = "macos")]
    fn acl(fd: i32, _mode: u32, own: u32) -> std::io::Result<Option<&'static str>> {
        extern "C" {
            fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut libc::c_void;
            fn acl_to_text(acl: *mut libc::c_void, length: *mut libc::ssize_t)
                -> *mut libc::c_char;
            fn acl_free(object: *mut libc::c_void) -> libc::c_int;
        }
        const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
        // SAFETY: what the calls allocate is freed; the text is NUL-terminated.
        unsafe {
            let list = acl_get_fd_np(fd, ACL_TYPE_EXTENDED);
            if list.is_null() {
                let error = std::io::Error::last_os_error();
                return match error.raw_os_error() {
                    // no list, or a file system without them
                    Some(libc::ENOENT | libc::ENOTSUP) => Ok(None),
                    _ => Err(error),
                };
            }
            let text = acl_to_text(list, std::ptr::null_mut());
            acl_free(list);
            if text.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let grants = grants_others(&CStr::from_ptr(text).to_string_lossy(), own);
            acl_free(text.cast());
            Ok(grants.then_some(ACL))
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn acl(_fd: i32, _mode: u32, _own: u32) -> std::io::Result<Option<&'static str>> {
        Ok(None)
    }

    /// Whether a list in the text macOS writes (`kind:uuid:name:id:allow|deny:right,...`) lets
    /// someone besides the user `own` and root change the file.
    #[cfg(any(target_os = "macos", test))]
    pub(super) fn grants_others(text: &str, own: u32) -> bool {
        const CHANGES: [&str; 7] = [
            "write",
            "append",
            "delete",
            "writeattr",
            "writeextattr",
            "writesecurity",
            "chown",
        ];
        text.lines()
            .filter(|line| !line.starts_with("!#"))
            .any(|line| {
                let fields: Vec<&str> = line.split(':').collect();
                let [kind, _, _, id, verdict, rights] = fields[..] else {
                    return !line.is_empty();
                };
                let own_entry =
                    kind == "user" && id.parse().is_ok_and(|id: u32| id == own || id == 0);
                verdict.starts_with("allow")
                    && !own_entry
                    && rights.split(',').any(|right| CHANGES.contains(&right))
            })
    }

    /// `None` when the databases cannot be read.
    fn look_up(own: u32, gid: u32) -> Option<Group> {
        // getpwent and getgrent keep their place in the process.
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = ONE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: each entry is read before the next call of its kind; its strings are
        // NUL-terminated and its member list ends in a null pointer.
        unsafe {
            let text = |pointer: *const libc::c_char| {
                CStr::from_ptr(pointer).to_string_lossy().into_owned()
            };
            let me = libc::getpwuid(own);
            if me.is_null() {
                return None;
            }
            let mut group = Group {
                user: text((*me).pw_name),
                primary: (*me).pw_gid,
                ..Group::default()
            };
            // The entry by id first: a directory service may list none when asked for all.
            let entry = |found: *mut libc::group| {
                let mut members = Vec::new();
                let mut at = (*found).gr_mem;
                while !(*at).is_null() {
                    members.push(text(*at));
                    at = at.add(1);
                }
                (text((*found).gr_name), members)
            };
            let found = libc::getgrgid(gid);
            if found.is_null() {
                return None;
            }
            group.entries.push(entry(found));
            libc::setgrent();
            loop {
                let found = libc::getgrent();
                if found.is_null() {
                    break;
                }
                if (*found).gr_gid == gid {
                    group.entries.push(entry(found));
                }
            }
            libc::endgrent();
            libc::setpwent();
            loop {
                let found = libc::getpwent();
                if found.is_null() {
                    break;
                }
                if (*found).pw_gid == gid {
                    group.primary_of.push(text((*found).pw_name));
                }
            }
            libc::endpwent();
            Some(group)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn group(name: &str, members: &[&str], primary_of: &[&str]) -> Group {
            let owned = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
            Group {
                user: "ann".into(),
                primary: 1000,
                entries: vec![(name.into(), owned(members))],
                primary_of: owned(primary_of),
            }
        }

        #[test]
        fn only_the_users_private_group_may_write() {
            assert!(private(1000, &group("ann", &[], &["ann"])));
            assert!(private(1000, &group("ann", &["ann"], &[])));
            // someone else is in it, by either way of being in a group
            assert!(!private(1000, &group("ann", &["bob"], &["ann"])));
            assert!(!private(1000, &group("ann", &[], &["ann", "bob"])));
            // a shared group, also as the primary one (`users`, macOS's `staff`)
            assert!(!private(1000, &group("users", &[], &["ann"])));
            // a second entry of the same id with another member
            let mut twice = group("ann", &[], &["ann"]);
            twice.entries.push(("ann".into(), vec!["bob".into()]));
            assert!(!private(1000, &twice));
            // not the primary group, and one the database does not know
            assert!(!private(1001, &group("ann", &[], &[])));
            assert!(!private(1000, &Group::default()));
        }

        #[test]
        fn a_file_is_the_users_or_roots_and_nobody_elses_to_write() {
            let no = || false;
            assert_eq!(verdict(1000, 0o100644, 1000, no), None);
            assert_eq!(verdict(0, 0o100644, 1000, no), None);
            assert_eq!(verdict(1001, 0o100600, 1000, no), Some(OTHER_USER));
            assert_eq!(verdict(1000, 0o100646, 1000, || true), Some(EVERYONE));
            assert_eq!(verdict(1000, 0o100664, 1000, || true), None);
            assert_eq!(verdict(1000, 0o100664, 1000, no), Some(GROUP));
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn an_access_list_set_on_a_file_is_read() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            std::fs::write(&path, "{}").unwrap();
            let why = || others_can_change(&File::open(&path).unwrap()).unwrap();
            assert_eq!(why(), None);
            for (entry, found) in [
                ("everyone allow read", None),
                ("everyone allow write", Some(ACL)),
            ] {
                let status = std::process::Command::new("chmod")
                    .args(["+a", entry])
                    .arg(&path)
                    .status()
                    .unwrap();
                assert!(status.success());
                assert_eq!(why(), found, "{entry}");
            }
        }

        #[test]
        fn an_access_list_of_macos_that_lets_others_write_is_seen() {
            let list = |entry: &str| format!("!#acl 1\n{entry}\n");
            let ann = 501;
            for entry in [
                "group:ABCDEFAB-CDEF:everyone:12:allow:write",
                "user:FFFFEEEE:bob:502:allow:read,append",
                "group:ABCD:staff:20:allow,file_inherit:writesecurity",
                "not an entry",
            ] {
                assert!(grants_others(&list(entry), ann), "{entry}");
            }
            for entry in [
                "group:ABCDEFAB-CDEF:everyone:12:deny:delete",
                "group:ABCDEFAB-CDEF:everyone:12:allow:read,execute",
                "user:FFFFEEEE:ann:501:allow:write",
            ] {
                assert!(!grants_others(&list(entry), ann), "{entry}");
            }
        }
    }
}

/// The rule for a Windows access list, apart from the calls that read one.
#[cfg(any(windows, test))]
mod acl_rule {
    /// The accounts that may change any file of the machine: the system and its administrators.
    const SYSTEM: &str = "S-1-5-18";
    const ADMINISTRATORS: &str = "S-1-5-32-544";
    /// Stands for the owner, who is checked itself.
    const OWNER_RIGHTS: &str = "S-1-3-4";

    /// FILE_WRITE_DATA, FILE_APPEND_DATA, DELETE, WRITE_DAC, WRITE_OWNER, GENERIC_ALL and
    /// GENERIC_WRITE.
    const CHANGES: u32 = 0x2 | 0x4 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x1000_0000 | 0x4000_0000;

    const INHERIT_ONLY: u8 = 0x8;

    /// One entry of an access list.
    pub(super) struct Entry {
        pub kind: u8,
        pub flags: u8,
        pub mask: u32,
        /// Who it is for; empty for an entry of a kind not read.
        pub sid: String,
    }

    /// Why a file of `owner` with the entries of its access list (`None`: it has no list, which
    /// gives everyone everything) is not one only the user `me` can change.
    pub(super) fn verdict(
        owner: &str,
        entries: Option<&[Entry]>,
        me: &str,
    ) -> Option<&'static str> {
        let trusted = |sid: &str| [me, SYSTEM, ADMINISTRATORS].contains(&sid);
        if !trusted(owner) {
            return Some("belongs to another user");
        }
        let Some(entries) = entries else {
            return Some("has no access list, so every user can write it");
        };
        let grants = entries.iter().any(|entry| {
            if entry.flags & INHERIT_ONLY != 0 {
                return false;
            }
            match entry.kind {
                // deny entries take rights away
                1 | 6 | 10 | 12 => false,
                // allow, also with a condition
                0 | 9 => {
                    entry.mask & CHANGES != 0 && !trusted(&entry.sid) && entry.sid != OWNER_RIGHTS
                }
                // a kind not read
                _ => true,
            }
        });
        grants.then_some("can be written by other users (see the security tab of its properties)")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const ME: &str = "S-1-5-21-1-2-3-1001";

        fn entry(kind: u8, flags: u8, mask: u32, sid: &str) -> Entry {
            Entry {
                kind,
                flags,
                mask,
                sid: sid.into(),
            }
        }

        #[test]
        fn only_the_user_and_the_machines_own_accounts_may_change_the_file() {
            let users = "S-1-5-32-545";
            let full = 0x1f_01ff;
            let read = 0x12_0089;
            let fine = [
                entry(0, 0, full, ME),
                entry(0, 0x10, full, SYSTEM),
                entry(0, 0x10, full, ADMINISTRATORS),
                entry(0, 0, full, OWNER_RIGHTS),
                entry(0, 0, read, users),
                entry(1, 0, full, users),
                entry(0, INHERIT_ONLY, full, users),
            ];
            assert_eq!(verdict(ME, Some(&fine), ME), None);
            assert_eq!(verdict(ADMINISTRATORS, Some(&fine), ME), None);
            assert!(verdict(users, Some(&fine), ME).is_some());
            assert!(verdict(ME, None, ME).is_some());
            for bad in [
                entry(0, 0, 0x2, users),
                entry(0, 0x10, 0x4_0000, "S-1-1-0"),
                entry(0, 0, 0x4000_0000, "S-1-5-11"),
                entry(9, 0, full, users),
                entry(5, 0, read, ""),
            ] {
                assert!(verdict(ME, Some(&[bad]), ME).is_some());
            }
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::acl_rule::{verdict, Entry};
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

    const FILE_OBJECT: i32 = 1;
    const OWNER_AND_DACL: u32 = 0x1 | 0x4;
    const TOKEN_QUERY: u32 = 0x8;
    const TOKEN_USER: i32 = 1;

    /// The head of an `ACL`.
    #[repr(C)]
    struct Acl {
        revision: u8,
        reserved: u8,
        size: u16,
        count: u16,
        reserved_too: u16,
    }

    /// An `ACCESS_ALLOWED_ACE`: the SID starts at `sid`.
    #[repr(C)]
    struct Ace {
        kind: u8,
        flags: u8,
        size: u16,
        mask: u32,
        sid: u32,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn GetSecurityInfo(
            handle: RawHandle,
            kind: i32,
            information: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut Acl,
            sacl: *mut *mut Acl,
            descriptor: *mut *mut c_void,
        ) -> u32;
        fn GetAce(acl: *const Acl, index: u32, ace: *mut *mut Ace) -> i32;
        fn ConvertSidToStringSidW(sid: *const c_void, text: *mut *mut u16) -> i32;
        fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
        fn GetTokenInformation(
            token: RawHandle,
            class: i32,
            information: *mut c_void,
            length: u32,
            needed: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> RawHandle;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    /// # Safety
    /// `sid` points to a SID.
    unsafe fn sid_text(sid: *const c_void) -> io::Result<String> {
        let mut text = std::ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut length = 0;
        while *text.add(length) != 0 {
            length += 1;
        }
        let owned = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        Ok(owned)
    }

    /// The SID of the user this process acts as.
    fn me() -> io::Result<String> {
        // SAFETY: the token is owned from here on; the buffer is aligned for the `TOKEN_USER` at
        // its start, whose first member points to the SID.
        unsafe {
            let mut token = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = OwnedHandle::from_raw_handle(token);
            let mut buffer = [0u64; 64];
            let mut needed = 0;
            if GetTokenInformation(
                token.as_raw_handle(),
                TOKEN_USER,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(&buffer) as u32,
                &mut needed,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            sid_text(*buffer.as_ptr().cast::<*const c_void>())
        }
    }

    pub(super) fn others_can_change(file: &File) -> io::Result<Option<&'static str>> {
        let me = me()?;
        // SAFETY: the pointers Windows gives point into `descriptor`, which lives until it is
        // freed; every entry is read within the list's count.
        unsafe {
            let (mut owner, mut dacl) = (std::ptr::null_mut(), std::ptr::null_mut::<Acl>());
            let mut descriptor = std::ptr::null_mut();
            let code = GetSecurityInfo(
                file.as_raw_handle(),
                FILE_OBJECT,
                OWNER_AND_DACL,
                &mut owner,
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut descriptor,
            );
            if code != 0 {
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            let read = || -> io::Result<Option<&'static str>> {
                let owner = sid_text(owner)?;
                if dacl.is_null() {
                    return Ok(verdict(&owner, None, &me));
                }
                let mut entries = Vec::new();
                for index in 0..u32::from((*dacl).count) {
                    let mut ace = std::ptr::null_mut::<Ace>();
                    if GetAce(dacl, index, &mut ace) == 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let kind = (*ace).kind;
                    // the other kinds lay their members out differently
                    let sid = if matches!(kind, 0 | 9) {
                        sid_text(std::ptr::addr_of!((*ace).sid).cast())?
                    } else {
                        String::new()
                    };
                    entries.push(Entry {
                        kind,
                        flags: (*ace).flags,
                        mask: (*ace).mask,
                        sid,
                    });
                }
                Ok(verdict(&owner, Some(&entries), &me))
            };
            let why = read();
            LocalFree(descriptor);
            why
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Gives the file what `icacls` is told to.
        fn icacls(file: &std::path::Path, arguments: &[&str]) {
            let status = std::process::Command::new("icacls")
                .arg(file)
                .args(arguments)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "{arguments:?}");
        }

        #[test]
        fn a_file_that_every_user_may_write_is_seen() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            std::fs::write(&path, "{}").unwrap();
            let why = || others_can_change(&File::open(&path).unwrap()).unwrap();
            assert_eq!(why(), None);
            // Everyone, Users, Authenticated Users
            for who in ["*S-1-1-0", "*S-1-5-32-545", "*S-1-5-11"] {
                icacls(&path, &["/grant", &format!("{who}:(M)")]);
                assert!(why().is_some(), "{who}");
                icacls(&path, &["/remove:g", who]);
                icacls(&path, &["/grant", &format!("{who}:(R)")]);
                assert_eq!(why(), None, "{who}");
            }
        }
    }
}
