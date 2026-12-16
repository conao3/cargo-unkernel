use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, bail};

use crate::paths::MountPlan;

/// Exact host environment variable names forwarded by default for Rust binaries and `cargo test`.
const DEFAULT_FORWARD_EXACT: &[&str] = &[
    "CI",
    "TZ",
    "RUST_BACKTRACE",
    "RUST_LIB_BACKTRACE",
    "RUST_LOG",
    "RUST_LOG_STYLE",
    "RUST_MIN_STACK",
    "RUST_TEST_THREADS",
    "RUST_TEST_NOCAPTURE",
    "RUST_TEST_SHUFFLE",
    "RUST_TEST_SHUFFLE_SEED",
    "RUST_TEST_TIME_UNIT",
    "RUST_TEST_TIME_INTEGRATION",
    "RUST_TEST_TIME_DOCTEST",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "FORCE_COLOR",
    "TERM",
    "COLORTERM",
    "CARGO_CRATE_NAME",
    "CARGO_BIN_NAME",
    "CARGO_PRIMARY_PACKAGE",
    "TRYBUILD",
    "QUICKCHECK_TESTS",
    "NEXTEST",
    "NEXTEST_RUN_ID",
];

/// Host environment variable prefixes forwarded verbatim by default.
const DEFAULT_FORWARD_PREFIXES: &[&str] = &["CARGO_PKG_", "PROPTEST_", "INSTA_", "NEXTEST_"];

/// Host environment variables containing a single host filesystem path that should be
/// rewritten to guest paths through `MountPlan`.
const PATH_REWRITE_EXACT: &[&str] = &[
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "CARGO_TARGET_TMPDIR",
    "OUT_DIR",
    "LLVM_PROFILE_FILE",
];

const PATH_REWRITE_PREFIXES: &[&str] = &["CARGO_BIN_EXE_", "NEXTEST_BIN_EXE_"];

/// Host variables skipped even when `--pass-all-env` is active (matched case-insensitively)
/// because they are host-OS specific and break guest Linux execution or TLS.
const PASS_ALL_BLOCKLIST_EXACT: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "USERNAME",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TEMP",
    "TMP",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "LD_LIBRARY_PATH",
    "LD_PRELOAD",
    "DYLD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NIX_SSL_CERT_FILE",
    "CURL_CA_BUNDLE",
    "SSH_AUTH_SOCK",
    "CARGO",
    "RUSTC",
    "RUSTDOC",
    "RUSTUP_HOME",
    "CARGO_HOME",
];

const PASS_ALL_BLOCKLIST_PREFIXES: &[&str] = &["XDG_"];

#[derive(Debug, Clone, Default)]
pub struct EnvPolicy {
    /// Explicit `-e KEY=VAL` or `-e KEY` (pass from host) specs.
    pub explicit: Vec<String>,
    /// Extra host env names or `PREFIX_*` globs to pass through.
    pub pass_patterns: Vec<String>,
    /// Forward all host env vars except OS-breaking ones.
    pub pass_all: bool,
}

fn is_valid_kwtty_kv(key: &str, val: &str) -> bool {
    !key.is_empty() && !key.contains('=') && !key.contains('\0') && !val.contains('\0')
}

fn is_path_rewrite_key(key: &str) -> bool {
    PATH_REWRITE_EXACT.contains(&key) || PATH_REWRITE_PREFIXES.iter().any(|p| key.starts_with(p))
}

fn matches_pattern(key: &str, pattern: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        key.starts_with(prefix)
    } else {
        key == pattern
    }
}

fn should_forward_default(key: &str) -> bool {
    DEFAULT_FORWARD_EXACT.contains(&key)
        || DEFAULT_FORWARD_PREFIXES.iter().any(|p| key.starts_with(p))
}

fn is_pass_all_blocked(key: &str) -> bool {
    PASS_ALL_BLOCKLIST_EXACT
        .iter()
        .any(|b| key.eq_ignore_ascii_case(b))
        || PASS_ALL_BLOCKLIST_PREFIXES.iter().any(|p| {
            key.get(..p.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(p))
        })
}

/// Translate `LD_LIBRARY_PATH` by splitting host path entries, keeping only those that
/// map into a mounted guest directory (dropping host `/usr/lib`, `/nix/store`, sysroots).
fn translate_ld_library_path(raw: &str, mount_plan: &MountPlan) -> Option<String> {
    let mut mapped = Vec::new();
    for entry in std::env::split_paths(raw) {
        if entry.as_os_str().is_empty() {
            continue;
        }
        if let Some(guest_dir) = mount_plan.translate_host_path(&entry)
            && !mapped.contains(&guest_dir)
        {
            mapped.push(guest_dir);
        }
    }
    if mapped.is_empty() {
        None
    } else {
        Some(mapped.join(":"))
    }
}

/// Collect valid UTF-8 host environment variables without panicking on non-UTF-8 entries.
pub fn collect_host_env_lossless(verbose: bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k_os, v_os) in std::env::vars_os() {
        match (k_os.into_string(), v_os.into_string()) {
            (Ok(k), Ok(v)) => out.push((k, v)),
            (Ok(k), Err(_)) => {
                if verbose {
                    eprintln!("[cargo-unkernel] skipping non-UTF-8 host env var {k:?}");
                }
            }
            (Err(k_bad), _) => {
                if verbose {
                    eprintln!(
                        "[cargo-unkernel] skipping non-UTF-8 host env key {:?}",
                        k_bad.to_string_lossy()
                    );
                }
            }
        }
    }
    out
}

/// Build the guest environment map from host env pairs, path rewrite rules, and user policy.
pub fn build_guest_env<I>(
    host_env: I,
    mount_plan: &MountPlan,
    policy: &EnvPolicy,
) -> Result<BTreeMap<String, String>>
where
    I: IntoIterator<Item = (String, String)>,
{
    let host_map: BTreeMap<String, String> = host_env.into_iter().collect();
    let mut out = BTreeMap::new();

    for (key, val) in &host_map {
        if !is_valid_kwtty_kv(key, val) {
            continue;
        }
        if key.starts_with("CARGO_UNKERNEL_") {
            continue;
        }

        // Translate `LD_LIBRARY_PATH` so dynamic `gnu` / `dylib` tests can locate
        // compiled shared objects under `target/`, while discarding host OS library dirs.
        if key == "LD_LIBRARY_PATH" {
            if let Some(translated) = translate_ld_library_path(val, mount_plan) {
                out.insert(key.clone(), translated);
            }
            continue;
        }

        if is_path_rewrite_key(key) {
            if let Some(guest_path) = mount_plan.translate_host_path(Path::new(val)) {
                out.insert(key.clone(), guest_path);
            }
            continue;
        }

        let matched_default = should_forward_default(key);
        let matched_pattern = policy
            .pass_patterns
            .iter()
            .any(|pat| !pat.is_empty() && matches_pattern(key, pat));
        let matched_all = policy.pass_all && !is_pass_all_blocked(key);

        if matched_default || matched_pattern || matched_all {
            out.insert(key.clone(), val.clone());
        }
    }

    // Apply explicit `-e KEY=VAL` or `-e KEY` overrides (highest precedence).
    for spec in &policy.explicit {
        if let Some((k, v)) = spec.split_once('=') {
            if !is_valid_kwtty_kv(k, v) {
                bail!("invalid --env specification {spec:?}");
            }
            out.insert(k.to_string(), v.to_string());
        } else {
            if spec.is_empty() || spec.contains('\0') {
                bail!("invalid --env variable name {spec:?}");
            }
            if let Some(val) = host_map.get(spec)
                && is_valid_kwtty_kv(spec, val)
            {
                out.insert(spec.clone(), val.clone());
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::MountMode;
    use crate::paths::{PathHints, plan_mounts};

    #[test]
    fn forwards_rust_and_cargo_vars_and_rewrites_paths() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("demo");
        let bin_dir = ws.join("target/aarch64-unknown-linux-musl/debug");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        let bin = bin_dir.join("demo");
        std::fs::write(&bin, b"dummy").unwrap();

        let hints = PathHints {
            manifest_dir: Some(ws.clone()),
            ..Default::default()
        };
        let plan = plan_mounts(&bin, &ws, &hints, MountMode::Rw, &[], false).unwrap();

        let ld_val = std::env::join_paths([
            bin_dir.as_path(),
            Path::new("/usr/lib"),
            Path::new("/nix/store/fake-lib"),
        ])
        .unwrap()
        .into_string()
        .unwrap();

        let host_env = vec![
            ("PATH".into(), "/usr/local/bin:/opt/homebrew/bin".into()),
            ("AWS_SECRET_ACCESS_KEY".into(), "super-secret".into()),
            ("RUST_BACKTRACE".into(), "1".into()),
            ("RUST_LOG".into(), "debug".into()),
            ("CARGO_PKG_NAME".into(), "demo".into()),
            ("CARGO_MANIFEST_DIR".into(), ws.display().to_string()),
            ("CARGO_BIN_EXE_demo".into(), bin.display().to_string()),
            ("NEXTEST_BIN_EXE_demo".into(), bin.display().to_string()),
            ("LD_LIBRARY_PATH".into(), ld_val),
            ("MYAPP_FOO".into(), "hello".into()),
            ("MYAPP_BAR".into(), "world".into()),
            ("OTHER".into(), "ignored".into()),
        ];

        let policy = EnvPolicy {
            explicit: vec!["EXPLICIT=42".into(), "OTHER".into()],
            pass_patterns: vec!["MYAPP_*".into()],
            pass_all: false,
        };

        let guest = build_guest_env(host_env, &plan, &policy).unwrap();

        assert!(!guest.contains_key("PATH"));
        assert!(!guest.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert_eq!(guest.get("RUST_BACKTRACE").map(String::as_str), Some("1"));
        assert_eq!(guest.get("RUST_LOG").map(String::as_str), Some("debug"));
        assert_eq!(
            guest.get("CARGO_PKG_NAME").map(String::as_str),
            Some("demo")
        );
        assert_eq!(
            guest.get("CARGO_MANIFEST_DIR").map(String::as_str),
            Some("/workspace")
        );
        assert_eq!(
            guest.get("CARGO_BIN_EXE_demo").map(String::as_str),
            Some("/workspace/target/aarch64-unknown-linux-musl/debug/demo")
        );
        assert_eq!(
            guest.get("NEXTEST_BIN_EXE_demo").map(String::as_str),
            Some("/workspace/target/aarch64-unknown-linux-musl/debug/demo")
        );
        assert_eq!(
            guest.get("LD_LIBRARY_PATH").map(String::as_str),
            Some("/workspace/target/aarch64-unknown-linux-musl/debug")
        );
        assert_eq!(guest.get("MYAPP_FOO").map(String::as_str), Some("hello"));
        assert_eq!(guest.get("MYAPP_BAR").map(String::as_str), Some("world"));
        assert_eq!(guest.get("OTHER").map(String::as_str), Some("ignored"));
        assert_eq!(guest.get("EXPLICIT").map(String::as_str), Some("42"));
    }

    #[test]
    fn pass_all_blocklist_is_case_insensitive_and_blocks_tls_and_xdg() {
        assert!(is_pass_all_blocked("Path"));
        assert!(is_pass_all_blocked("PATH"));
        assert!(is_pass_all_blocked("SSL_CERT_FILE"));
        assert!(is_pass_all_blocked("NIX_SSL_CERT_FILE"));
        assert!(is_pass_all_blocked("XDG_RUNTIME_DIR"));
        assert!(is_pass_all_blocked("xdg_config_home"));
        assert!(!is_pass_all_blocked("MY_CUSTOM_VAR"));
        assert!(!is_pass_all_blocked("APP設定"));
    }
}
