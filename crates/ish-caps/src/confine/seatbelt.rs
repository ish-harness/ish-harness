//! The Seatbelt profile of a policy (macOS). Pure text, so it is tested on every system.

use super::apply::Policy;
use std::fmt::Write;
use std::path::{Path, PathBuf};

/// What every confined command gets. Everything not named is refused, among it: other processes, Mach
/// services (the keychain, `launchd`, Apple events, preferences), setuid programs (`ps` and `top` are ones) and
/// Unix sockets. A pseudo-terminal the command opens is its own; the user's terminals carry no such extension.
const BASE: &str = r#"(version 1)
(deny default)
(allow process-exec)
(allow process-fork)
(allow signal (target same-sandbox))
(allow process-info* (target same-sandbox))
(allow process-info-codesignature)
(allow sysctl-read
  (sysctl-name-prefix "hw.")
  (sysctl-name-prefix "machdep.cpu.")
  (sysctl-name-prefix "net.routetable.")
  (sysctl-name-prefix "vm.")
  (sysctl-name "kern.argmax")
  (sysctl-name "kern.bootargs")
  (sysctl-name "kern.boottime")
  (sysctl-name "kern.hostname")
  (sysctl-name "kern.hv_vmm_present")
  (sysctl-name "kern.iossupportversion")
  (sysctl-name "kern.maxfiles")
  (sysctl-name "kern.maxfilesperproc")
  (sysctl-name "kern.maxproc")
  (sysctl-name "kern.maxprocperuid")
  (sysctl-name "kern.ngroups")
  (sysctl-name "kern.osproductversion")
  (sysctl-name "kern.osproductversioncompat")
  (sysctl-name "kern.osrelease")
  (sysctl-name "kern.ostype")
  (sysctl-name "kern.osvariant_status")
  (sysctl-name "kern.osversion")
  (sysctl-name "kern.secure_kernel")
  (sysctl-name "kern.tcsm_available")
  (sysctl-name "kern.tcsm_enable")
  (sysctl-name "kern.usrstack64")
  (sysctl-name "kern.version")
  (sysctl-name "kern.willshutdown")
  (sysctl-name "sysctl.proc_cputype")
  (sysctl-name "sysctl.proc_native")
  (sysctl-name "sysctl.proc_translated"))
(allow mach-lookup
  (global-name "com.apple.bsd.dirhelper")
  (global-name "com.apple.system.opendirectoryd.libinfo")
  (global-name "com.apple.system.opendirectoryd.membership"))
(allow ipc-posix-sem)
(allow file-read*)
(deny file-read* (regex #"^/dev/r?disk"))
(allow file-write* file-ioctl
  (literal "/dev/null")
  (literal "/dev/zero")
  (literal "/dev/tty")
  (literal "/dev/ptmx"))
(allow file-write* (subpath "/dev/fd"))
(allow pseudo-tty)
(allow file-read* file-write* file-ioctl
  (require-all (regex #"^/dev/ttys[0-9]+$") (extension "com.apple.sandbox.pty")))
"#;

/// Internet addresses, `localhost` among them, and name lookup; no other Unix socket.
const NETWORK: &str = r#"(allow network-outbound (remote ip))
(allow network-inbound (local ip))
(allow network-bind (local ip))
(allow network-outbound (literal "/private/var/run/mDNSResponder"))
(allow mach-lookup
  (global-name "com.apple.SystemConfiguration.DNSConfiguration")
  (global-name "com.apple.SystemConfiguration.configd")
  (global-name "com.apple.networkd")
  (global-name "com.apple.trustd")
  (global-name "com.apple.trustd.agent"))
"#;

/// The profile. The last rule that matches decides, so the rules for a folder come before those for what lies in
/// it, and of two rules for one path the refusing one comes last.
pub(super) fn profile(policy: &Policy) -> Result<String, String> {
    let mut text = BASE.to_owned();
    if policy.network {
        text.push_str(NETWORK);
    }
    let mut rules: Vec<(usize, u8, String)> = Vec::new();
    let mut add = |order: u8, rule: &str, path: &Path| -> Result<(), String> {
        let name = path
            .to_str()
            .ok_or_else(|| format!("{}: a path that is not text", path.display()))?;
        let name = crate::os_sandbox::sandbox_profile_escape(name)?;
        let depth = path.components().count();
        rules.push((depth, order, format!("({rule} \"{name}\"))")));
        Ok(())
    };
    for path in &policy.write {
        // A writable folder in a hidden one is readable too.
        add(0, "allow file-read* file-write* (subpath", path)?;
    }
    // The folder itself stays where it is: a link put in its place would make another folder writable next time.
    for path in &policy.write {
        add(1, "deny file-write-unlink (literal", path)?;
        add(1, "deny file-write-create (literal", path)?;
    }
    for path in &policy.show {
        add(0, "allow file-read* (subpath", path)?;
    }
    for path in &policy.protect {
        add(1, "deny file-write* (subpath", path)?;
    }
    for path in &policy.hide {
        add(2, "deny file-read* file-write* (subpath", path)?;
    }
    // Nor are the folders above such a path renamed or removed, for others to be put in their place.
    for path in policy.protect.iter().chain(&policy.hide) {
        let in_writable = |above: &&Path| {
            let inside = |root: &PathBuf| above.starts_with(root) && *above != root.as_path();
            policy.write.iter().any(inside)
        };
        for above in path.ancestors().skip(1).filter(in_writable) {
            add(1, "deny file-write-unlink (literal", above)?;
        }
    }
    // Most Macs' file systems take a name in any case, also that of a file that is not there yet.
    for path in &policy.protect {
        let rule = format!("(deny file-write* (regex #\"{}\"))", any_case(path));
        rules.push((path.components().count(), 1, rule));
    }
    rules.sort();
    rules.dedup();
    for (_, _, rule) in rules {
        text.push_str(&rule);
        text.push('\n');
    }
    Ok(text)
}

/// A regular expression for `path` and all in it, in any case, and for nothing else. What cannot be written there (a
/// letter whose other case is another character's, a quote, which would end the expression) stands for any one
/// character or a few of the same name: a byte that is no `/`.
pub(super) fn any_case(path: &Path) -> String {
    let mut out = String::from("^");
    for c in path.to_string_lossy().chars() {
        if c.is_ascii_alphabetic() {
            let _ = write!(
                out,
                "[{}{}]",
                c.to_ascii_lowercase(),
                c.to_ascii_uppercase()
            );
        } else if c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | ' ') {
            out.push(c);
        } else if ".()[]{}*+?^$|\\".contains(c) {
            let _ = write!(out, "\\{c}");
        } else if c.is_ascii_punctuation() && c != '"' {
            // Nothing special anywhere, but a backslash before some of them is.
            let _ = write!(out, "[{c}]");
        } else {
            // One character is several bytes there, and its other case may be of another length.
            out.push_str(if c.is_ascii() { "[^/]" } else { "[^/]+" });
        }
    }
    out + "(/|$)"
}
