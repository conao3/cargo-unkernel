use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn integration_runs_compiled_bin_via_cargo_bin_exe() {
    let exe = env!("CARGO_BIN_EXE_linux-e2e");
    let out = Command::new(exe)
        .args(["--uname", "--stderr", "hello-stderr", "--exit", "42"])
        .output()
        .expect("spawn compiled binary inside guest");

    assert_eq!(out.status.code(), Some(42));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("Linux"), "stdout={stdout:?}");
    assert!(stdout.contains("aarch64"), "stdout={stdout:?}");
    assert_eq!(stderr.trim(), "hello-stderr");
}

#[test]
fn integration_pipes_stdin_to_compiled_bin() {
    let exe = env!("CARGO_BIN_EXE_linux-e2e");
    let mut child = Command::new(exe)
        .arg("--echo-stdin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn child");

    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"stdin-roundtrip-123\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "stdin-roundtrip-123\n"
    );
}

#[test]
fn integration_writes_to_cargo_target_tmpdir() {
    let tmpdir = env!("CARGO_TARGET_TMPDIR");
    let path = std::path::Path::new(tmpdir).join(format!("e2e-tmp-{}.txt", std::process::id()));
    std::fs::write(&path, b"target-tmpdir-ok").expect("write to CARGO_TARGET_TMPDIR");
    assert_eq!(std::fs::read(&path).unwrap(), b"target-tmpdir-ok");
    let _ = std::fs::remove_file(&path);
}
