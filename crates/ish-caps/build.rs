//! Compiles the per-call job supervisor (`supervisor/main.rs`) with `$RUSTC` and writes it to
//! `OUT_DIR/ish-job-supervisor.bin`; `src/jobs/embedded.rs` embeds the bytes.
//!
//! Only flags set here are used (no forwarded `RUSTFLAGS`). On Linux the supervisor is built for the musl
//! target of the same architecture, statically linked with the target's self-contained objects and
//! `rust-lld`, when the build target is itself musl or `ISH_PORTABLE_SUPERVISOR=1` is set, so shipped
//! binaries need no glibc. Otherwise it is built for `TARGET`, linked like the library itself.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=supervisor/main.rs");
    // Modules of the supervisor on Windows.
    println!("cargo:rerun-if-changed=src/jobs/job_object.rs");
    println!("cargo:rerun-if-changed=src/jobs/live_thread.rs"); // on Linux
    println!("cargo:rerun-if-changed=src/jobs/runtime_hold.rs");
    println!("cargo:rerun-if-changed=src/jobs/end_limits.rs");
    println!("cargo:rerun-if-changed=supervisor/cmdline.rs");
    println!("cargo:rerun-if-changed=supervisor/lineage.rs");
    println!("cargo:rerun-if-changed=supervisor/wait.rs");
    println!("cargo:rerun-if-changed=src/confine/apply.rs"); // a module of the supervisor too
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=ISH_PORTABLE_SUPERVISOR");
    println!("cargo:rerun-if-env-changed=ISH_SUPERVISOR_CHECK_ONLY");

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let out = out_dir.join("ish-job-supervisor.bin");
    let target = env::var("TARGET").expect("TARGET");
    let host = env::var("HOST").unwrap_or_default();
    // `cargo check --target <other OS>` on a machine with no linker for it: type-check the supervisor,
    // embed nothing (the built library then reports the supervisor as unavailable).
    let check_only = env::var("ISH_SUPERVISOR_CHECK_ONLY")
        .map(|v| v == "1")
        .unwrap_or(false);
    let supported =
        target.contains("linux") || target.contains("apple-darwin") || target.contains("windows");
    if !supported {
        // Other targets (wasm, mobile): no supervisor; callers fall back to process-group control.
        std::fs::write(&out, b"").expect("write placeholder");
        return;
    }

    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let mut sup_target = target.clone();
    let mut cmd = Command::new(&rustc);
    cmd.args([
        "--edition",
        "2021",
        "--crate-name",
        "ish_job_supervisor",
        "-C",
        "opt-level=s",
        "-C",
        "panic=abort",
    ]);
    // The supervisor reads its tests-only switches only in a build for tests, never in a released library.
    println!("cargo:rustc-check-cfg=cfg(ish_test_hooks)");
    if env::var_os("CARGO_FEATURE_TEST_HOOKS").is_some() {
        println!("cargo:rustc-cfg=ish_test_hooks"); // tests/supervisor_unit.rs compiles the same source
        cmd.args(["--cfg", "ish_test_hooks"]);
    }

    let portable = env::var("ISH_PORTABLE_SUPERVISOR")
        .map(|v| v == "1")
        .unwrap_or(false);
    if target.contains("linux") && (target.contains("musl") || portable) {
        if !target.contains("musl") {
            let arch = target.split('-').next().unwrap_or("x86_64");
            sup_target = format!("{arch}-unknown-linux-musl");
        }
        // musl's self-contained objects and rust-lld: no musl C toolchain needed.
        let sysroot = Command::new(&rustc)
            .args(["--print", "sysroot"])
            .output()
            .expect("rustc --print sysroot");
        let sysroot = String::from_utf8_lossy(&sysroot.stdout).trim().to_string();
        let host_triple = if host.is_empty() {
            target.clone()
        } else {
            host.clone()
        };
        let lld = PathBuf::from(sysroot)
            .join("lib")
            .join("rustlib")
            .join(&host_triple)
            .join("bin")
            .join("rust-lld");
        cmd.args([
            "-C",
            &format!("linker={}", lld.display()),
            "-C",
            "linker-flavor=ld.lld",
            "-C",
            "link-self-contained=yes",
        ]);
        cmd.args(["-C", "target-feature=+crt-static"]);
    } else if target.contains("windows-msvc") {
        cmd.args(["-C", "target-feature=+crt-static"]);
    }
    if sup_target != host {
        cmd.args(["--target", &sup_target]);
        if !target.contains("musl") && !portable {
            if let Ok(linker) = env::var("RUSTC_LINKER") {
                cmd.args(["-C", &format!("linker={linker}")]);
            }
        }
    }
    if check_only {
        cmd.args(["--emit=metadata", "-o"])
            .arg(out_dir.join("supervisor-check.rmeta"))
            .arg("supervisor/main.rs");
        let status = cmd
            .status()
            .unwrap_or_else(|e| panic!("could not run {rustc}: {e}"));
        assert!(
            status.success(),
            "the job supervisor does not type-check for {sup_target}"
        );
        std::fs::write(&out, b"").expect("write placeholder");
        return;
    }
    cmd.arg("-o").arg(&out).arg("supervisor/main.rs");

    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("could not run {rustc}: {e}"));
    if !status.success() {
        panic!(
            "building the job supervisor for {sup_target} failed ({status}); on Linux with ISH_PORTABLE_SUPERVISOR=1 \
             or a musl target, `rustup target add {sup_target}` is required"
        );
    }
}
