use std::path::Path;
use std::process::{Command, Output};

fn unkernel(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-unkernel"))
        .env_remove("CARGO_UNKERNEL_OPTS")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run cargo-unkernel")
}

fn unkernel_help(args: &[&str]) -> String {
    let output = unkernel(Path::new("."), args);
    assert!(
        output.status.success(),
        "cargo-unkernel failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("help is UTF-8")
}

#[test]
fn wrapper_help_documents_the_cargo_argument_boundary() {
    let help = unkernel_help(&["unkernel", "test", "--help"]);
    assert!(help.contains("--mem"));
    assert!(help.contains("--cargo-args"));
}

#[test]
fn forwarded_cargo_help_does_not_require_an_installed_target() {
    let help = unkernel_help(&[
        "unkernel",
        "test",
        "--target=uninstalled-example-target",
        "--cargo-args",
        "--help",
    ]);
    assert!(help.contains("--no-run"));
    assert!(!help.contains("--mem"));
}

#[test]
fn runner_and_usage_errors_have_distinct_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let missing = unkernel(dir.path(), &["./missing-binary"]);
    assert_eq!(missing.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("missing-binary"));

    let usage = unkernel(dir.path(), &["--cow", "--ro", "./missing-binary"]);
    assert_eq!(usage.status.code(), Some(2));
}

#[test]
fn init_appends_once_and_preserves_existing_config() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join(".cargo/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "[build]\njobs = 2\n").unwrap();

    assert!(unkernel(dir.path(), &["init", "--write"]).status.success());
    let updated = std::fs::read_to_string(&config).unwrap();
    assert!(updated.starts_with("[build]\njobs = 2\n"));
    assert!(updated.contains("[target.aarch64-unknown-linux-musl]"));

    let quoted = "[target.\"aarch64-unknown-linux-musl\"]\nlinker = \"my-ld\"\n";
    std::fs::write(&config, quoted).unwrap();
    let refused = unkernel(dir.path(), &["init", "--write"]);
    assert_eq!(refused.status.code(), Some(125));
    assert_eq!(std::fs::read_to_string(&config).unwrap(), quoted);
}
