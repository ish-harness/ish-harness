#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::os_sandbox::{SandboxIsolationLevel, SandboxProfile};
use ish_caps::wasm::{execute_wasm, WasmExecutionRequest};
use std::collections::BTreeMap;

/// A module that never ends is stopped by the instruction budget of the request.
#[test]
fn a_wasm_request_is_held_to_its_fuel_limit() {
    let request = WasmExecutionRequest {
        profile: SandboxProfile {
            required_isolation: SandboxIsolationLevel::Runtime,
            ..Default::default()
        },
        module: br#"(module (func (export "_start") (loop (br 0))))"#.to_vec(),
        stdin: vec![],
        args: vec![],
        env: BTreeMap::new(),
        fuel_limit: Some(10_000),
    };
    let error = execute_wasm(request).unwrap_err();
    assert!(error.contains("OutOfFuel"), "{error}");
}

/// A command whose output cannot be read afterwards is not answered as one that printed nothing.
#[cfg(unix)]
#[tokio::test]
async fn bash_says_that_its_output_could_not_be_read() {
    let workspace = tempfile::tempdir().unwrap();
    let outputs = tempfile::tempdir().unwrap();
    let sandbox = ish_caps::LocalSandbox::new(workspace.path().to_str().unwrap())
        .with_output_dir(outputs.path());
    let command = format!(
        "echo important; rm -f '{}'/bash-*.out; exit 3",
        outputs.path().display()
    );
    let (text, record) = sandbox
        .tool_bash_output(&command, None, None)
        .await
        .unwrap();
    assert!(text.contains("its output could not be read"), "{text}");
    assert!(text.contains("[exit code 3]"), "{text}");
    assert_eq!(record.raw_bytes, 0);
}

/// The pages of a line longer than one page hold all of it, also where its bytes are no UTF-8 and where a
/// character stands across the cap.
#[test]
fn the_pages_of_a_long_line_hold_every_byte_of_it() {
    let workspace = tempfile::tempdir().unwrap();
    // bytes that only continue a character, and two-, three- and four-byte characters at every alignment
    let cases: [(Vec<u8>, char, usize); 4] = [
        (vec![0x80; 120_000], '\u{FFFD}', 120_000),
        ("é".repeat(60_000).into_bytes(), 'é', 60_000),
        (format!("a{}", "€".repeat(40_000)).into_bytes(), '€', 40_000),
        (
            format!("ab{}", "𝄞".repeat(30_000)).into_bytes(),
            '𝄞',
            30_000,
        ),
    ];
    for (line, of, count) in cases {
        let mut content = line;
        content.extend_from_slice(b"\nend\n");
        std::fs::write(workspace.path().join("long"), content).unwrap();
        let sandbox = ish_caps::LocalSandbox::new(workspace.path().to_str().unwrap());
        let (mut offset, mut byte, mut seen, mut ended) = (1, 0, 0, false);
        for _ in 0..10 {
            let text = sandbox.tool_read("long", offset, 100, byte).unwrap();
            seen += text.matches(of).count();
            ended |= text.contains("2: end");
            let Some(rest) = text.split("[continue with offset=").nth(1) else {
                break;
            };
            let mut fields = rest.trim_end_matches(']').split(" byte_offset=");
            offset = fields.next().unwrap().parse().unwrap();
            byte = fields.next().map_or(0, |field| field.parse().unwrap());
        }
        assert_eq!((seen, ended), (count, true), "{of:?}");
    }
}

/// A `byte_offset` inside a character goes past the rest of that character, and no further.
#[test]
fn read_from_inside_a_character_starts_after_it() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("text"), "€xy\n").unwrap();
    let sandbox = ish_caps::LocalSandbox::new(workspace.path().to_str().unwrap());
    assert_eq!(sandbox.tool_read("text", 1, 100, 1).unwrap(), "1: xy");
}

/// A file that can be read and not written is not said to be unreadable.
#[cfg(unix)]
#[test]
fn edit_of_a_read_only_file_says_that_it_cannot_be_written() {
    use std::os::unix::fs::PermissionsExt;
    // The system lets root write it all the same.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("fixed.txt");
    std::fs::write(&file, "one").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
    let sandbox = ish_caps::LocalSandbox::new(workspace.path().to_str().unwrap());
    let edit = ish_caps::file_tools::EditSpec {
        old_string: "one".into(),
        new_string: "two".into(),
    };
    let error = sandbox.tool_edit("fixed.txt", &[edit]).unwrap_err();
    assert!(error.starts_with("could not write 'fixed.txt':"), "{error}");
}
