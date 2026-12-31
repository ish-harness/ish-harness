use super::*;

#[test]
fn a_long_path_gets_the_prefix_that_windows_needs_for_it() {
    let given = |text: &str| {
        let path = verbatim(text.encode_utf16().collect());
        String::from_utf16(&path).unwrap()
    };
    let rest = "a\\".repeat(130);
    assert_eq!(given(r"C:\short"), r"C:\short");
    assert_eq!(given(&format!(r"C:\{rest}")), format!(r"\\?\C:\{rest}"));
    let share = format!(r"\\server\share\{rest}");
    assert_eq!(given(&share), format!(r"\\?\UNC\server\share\{rest}"));
    for prefixed in [r"\\?\C:\", r"\\.\C:\"].map(|prefix| format!("{prefix}{rest}")) {
        assert_eq!(given(&prefixed), prefixed);
    }
}

#[cfg(windows)]
mod windows {
    use super::super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "advapi32")]
    extern "system" {
        fn GetNamedSecurityInfoW(
            name: *const u16,
            kind: i32,
            information: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            descriptor: *mut *mut c_void,
        ) -> u32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            length: *mut u32,
        ) -> i32;
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor: *const c_void,
            revision: u32,
            information: u32,
            text: *mut *mut u16,
            length: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    /// The access list of `path`, as Windows writes one: `D:<flags>(<entry>)...`, an entry being
    /// `type;flags;rights;;;who`.
    fn access_list(path: &Path) -> String {
        const FILE: i32 = 1;
        const DACL: u32 = 4;
        let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let none = std::ptr::null_mut;
        // SAFETY: every pointer names memory of this function for the time of the call; what
        // Windows allocated is freed.
        unsafe {
            let mut descriptor: *mut c_void = std::ptr::null_mut();
            let (owner, group, dacl, sacl) = (none(), none(), none(), none());
            let code = GetNamedSecurityInfoW(
                name.as_ptr(),
                FILE,
                DACL,
                owner,
                group,
                dacl,
                sacl,
                &mut descriptor,
            );
            assert_eq!(code, 0, "{}", path.display());
            let list = as_text(descriptor);
            LocalFree(descriptor);
            list
        }
    }

    /// How Windows writes this user in an access list: some have a name of two letters there.
    fn this_user() -> String {
        let list = format!("D:(A;;FA;;;{})", super::super::windows::user_sid().unwrap());
        let list: Vec<u16> = list.encode_utf16().chain([0]).collect();
        let mut descriptor: *mut c_void = std::ptr::null_mut();
        // SAFETY: as above.
        let list = unsafe {
            let done = ConvertStringSecurityDescriptorToSecurityDescriptorW(
                list.as_ptr(),
                1,
                &mut descriptor,
                std::ptr::null_mut(),
            );
            assert_ne!(done, 0);
            let list = as_text(descriptor);
            LocalFree(descriptor);
            list
        };
        list.rsplit(';').next().unwrap().to_string()
    }

    unsafe fn as_text(descriptor: *const c_void) -> String {
        const DACL: u32 = 4;
        // SAFETY: as above.
        unsafe {
            let (mut text, mut length) = (std::ptr::null_mut(), 0);
            let done = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                1,
                DACL,
                &mut text,
                &mut length,
            );
            assert_ne!(done, 0);
            let units = (0..).take_while(|at| *text.add(*at) != 0).count();
            let list = String::from_utf16_lossy(std::slice::from_raw_parts(text, units));
            LocalFree(text.cast());
            list
        }
    }

    #[test]
    fn a_folder_and_what_is_made_in_it_are_this_users_alone() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("above").join("output");
        create_dir_all(&folder).unwrap();
        create_dir_all(&folder.join("jobs")).unwrap();
        write(&folder.join("a.out"), b"text").unwrap();
        write(&folder.join("jobs").join("a.log"), b"text").unwrap();
        let user = this_user();
        for name in ["", "a.out", "jobs", "jobs\\a.log"] {
            let list = access_list(&folder.join(name));
            let entries: Vec<_> = list.split('(').skip(1).collect();
            assert!(!entries.is_empty(), "{name}: {list}");
            for entry in entries {
                assert!(entry.starts_with("A;"), "{name}: {list}");
                assert!(entry.ends_with(&format!(";FA;;;{user}")), "{name}: {list}");
            }
        }
        assert_eq!(std::fs::read(folder.join("a.out")).unwrap(), b"text");
    }

    #[test]
    fn a_folder_with_a_long_path_is_made() {
        let temp = tempfile::tempdir().unwrap();
        let mut folder = temp.path().to_path_buf();
        while folder.as_os_str().len() < 300 {
            folder.push("a-name-of-some-length");
            create_dir_all(&folder).unwrap();
        }
        write(&folder.join("a.out"), b"text").unwrap();
        assert_eq!(std::fs::read(folder.join("a.out")).unwrap(), b"text");
    }
}
