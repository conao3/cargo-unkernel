use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn resolve_compiled_bin() -> PathBuf {
    // Prefer runtime `CARGO_BIN_EXE_*` (rewritten to guest paths on all OSes, and staged to
    // executable guest tmpfs on Windows hosts where 9P files have 0644 permissions).
    if let Ok(runtime_exe) = std::env::var("CARGO_BIN_EXE_linux-e2e")
        && runtime_exe.starts_with('/')
        && Path::new(&runtime_exe).is_file()
    {
        return PathBuf::from(runtime_exe);
    }
    // On Unix hosts, `env!("CARGO_BIN_EXE_linux-e2e")` is also mirrored verbatim in the Linux guest.
    let compile_exe = env!("CARGO_BIN_EXE_linux-e2e");
    if compile_exe.starts_with('/') && Path::new(compile_exe).is_file() {
        return PathBuf::from(compile_exe);
    }
    PathBuf::from("target/aarch64-unknown-linux-musl/debug/linux-e2e")
}

#[test]
fn integration_runs_compiled_bin_via_cargo_bin_exe() {
    let exe = resolve_compiled_bin();
    let out = Command::new(&exe)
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
    let exe = resolve_compiled_bin();
    let mut child = Command::new(&exe)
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
    let compile_tmp = env!("CARGO_TARGET_TMPDIR");
    let tmpdir = if compile_tmp.starts_with('/') {
        PathBuf::from(compile_tmp)
    } else {
        // Windows host fallback (workspace mounted at `/workspace`).
        std::env::temp_dir()
    };
    let path = tmpdir.join(format!("e2e-tmp-{}.txt", std::process::id()));
    std::fs::write(&path, b"target-tmpdir-ok").expect("write to CARGO_TARGET_TMPDIR");
    assert_eq!(std::fs::read(&path).unwrap(), b"target-tmpdir-ok");
    let _ = std::fs::remove_file(&path);
}
