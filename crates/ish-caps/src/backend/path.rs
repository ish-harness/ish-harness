//! Paths inside a sandbox. They are POSIX paths whatever this machine is, so they are text here and never a
//! [`std::path::Path`], which could be opened on this machine by mistake.

/// `path`, from `base` when it is relative, with `.`, `..` and repeated slashes resolved by their text.
pub(super) fn absolute(base: &str, path: &str) -> Result<String, String> {
    if path.contains('\0') {
        return Err("a path holds no NUL character".into());
    }
    let joined = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{base}/{path}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

/// `path` relative to the folder `root`, when it lies there; `.` for the folder itself. Both are absolute.
pub(super) fn relative_to<'a>(root: &str, path: &'a str) -> Option<&'a str> {
    if path == root {
        return Some(".");
    }
    let rest = path.strip_prefix(root)?;
    if root == "/" {
        return Some(rest);
    }
    rest.strip_prefix('/')
}

/// Whether `path` is `folder` or lies in it.
pub(super) fn within(folder: &str, path: &str) -> bool {
    relative_to(folder, path).is_some()
}

/// The folder `path` lies in, and its name there.
pub(super) fn split(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some((folder, name)) => (folder, name),
        None => ("/", path),
    }
}

/// An absolute path with nothing left to resolve, or why `path` is not one (`what` names it).
pub(super) fn checked(what: &str, path: &str) -> Result<String, String> {
    if !path.starts_with('/') {
        return Err(format!(
            "{what} must be an absolute path inside the sandbox, not '{path}'"
        ));
    }
    absolute("/", path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_resolved_by_their_text() {
        let from = |path| absolute("/workspace", path).unwrap();
        assert_eq!(from("a/b.txt"), "/workspace/a/b.txt");
        assert_eq!(from("./a//b/../c"), "/workspace/a/c");
        assert_eq!(from("."), "/workspace");
        assert_eq!(from("/etc/hosts"), "/etc/hosts");
        assert_eq!(from("../../../x"), "/x");
        assert!(absolute("/", "a\0b").is_err());
    }

    #[test]
    fn a_path_is_told_from_a_neighbour_of_a_similar_name() {
        assert_eq!(relative_to("/work", "/work"), Some("."));
        assert_eq!(relative_to("/work", "/work/a/b"), Some("a/b"));
        assert_eq!(relative_to("/work", "/workshop"), None);
        assert_eq!(relative_to("/", "/etc"), Some("etc"));
        assert_eq!(split("/a"), ("/", "a"));
        assert_eq!(split("/a/b"), ("/a", "b"));
        assert!(checked("working_dir", "work").is_err());
        assert_eq!(checked("working_dir", "/work/").unwrap(), "/work");
    }
}
