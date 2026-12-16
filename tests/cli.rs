use std::process::Command;

fn unkernel_help(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-unkernel"))
        .env_remove("CARGO_UNKERNEL_OPTS")
        .args(args)
        .output()
        .expect("run cargo-unkernel");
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
